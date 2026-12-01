//! Wire format for the fleetd iroh ALPN channels (IROH-001).
//!
//! Channel plan (docs/design/iroh-transport.md §3): `fleetd/hb/1` carries
//! heartbeat envelopes, `fleetd/exec/1` carries [`ExecRequest`] /
//! [`ExecResult`] (IROH-002). Frames are length-prefixed so each side reads
//! exactly one frame per bidirectional stream without guessing boundaries:
//!
//! ```text
//! +-------------+-------------------+
//! | len: u32 BE | payload (len B)   |
//! +-------------+-------------------+
//! ```
//!
//! Pure module: encoding/decoding only, no sockets. The IO face (endpoint
//! build, accept loop, dial) lives in `scheduler::iroh_face`.

use serde::{Deserialize, Serialize};

/// Heartbeat channel ALPN (this ticket: echo PoC + heartbeat migration).
pub const ALPN_HB: &[u8] = b"fleetd/hb/1";
/// Exec channel ALPN: one [`ExecRequest`] frame in, one [`ExecResult`] frame
/// back on the same stream.
pub const ALPN_EXEC: &[u8] = b"fleetd/exec/1";

/// Frame cap: heartbeats are small JSON documents and exec streams are cut
/// to fit ([`ExecResult::to_frame`]); anything larger is a bug or an attack
/// — refuse before allocating.
pub const MAX_FRAME_LEN: u32 = 256 * 1024;

/// Frame validation failures. Cheap `Copy` errors: the accept loop logs and
/// keeps serving, a bad frame must not take the channel down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Header announces more bytes than [`MAX_FRAME_LEN`].
    TooLarge(u32),
    /// Header announces more bytes than the buffer holds.
    Truncated {
        /// Bytes the 4-byte header promises.
        declared: u32,
        /// Bytes actually present after the header.
        have: usize,
    },
    /// Buffer holds trailing bytes beyond the declared frame.
    Trailing {
        /// Bytes the 4-byte header promises.
        declared: u32,
        /// Bytes actually present after the header.
        have: usize,
    },
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            FrameError::TooLarge(n) => write!(f, "frame length {n} exceeds cap"),
            FrameError::Truncated { declared, have } => {
                write!(f, "frame truncated: {have} of {declared} bytes present")
            }
            FrameError::Trailing { declared, have } => {
                write!(f, "frame has {have} bytes but header declares {declared}")
            }
        }
    }
}

impl std::error::Error for FrameError {}

/// Wrap `payload` in a length-prefixed frame.
pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Strip the length prefix and return the payload slice. The whole frame
/// (header + payload, nothing else) must already be in `buf` — streams here
/// carry one frame per bidirectional stream, so there is no partial state.
pub fn decode_frame(buf: &[u8]) -> Result<&[u8], FrameError> {
    if buf.len() < 4 {
        return Err(FrameError::Truncated {
            declared: 0,
            have: buf.len().saturating_sub(4),
        });
    }
    let declared = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if declared > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(declared));
    }
    let have = buf.len() - 4;
    let declared_usize = declared as usize;
    if have < declared_usize {
        return Err(FrameError::Truncated {
            declared,
            have,
        });
    }
    if have > declared_usize {
        return Err(FrameError::Trailing {
            declared,
            have,
        });
    }
    Ok(&buf[4..])
}

/// Who is speaking on the hb channel. `host` names the fleet host behind the
/// EndpointId — the accept side reads the id off the TLS handshake, so the
/// envelope does not repeat it. `event` is the same SeatEvent body the HTTP
/// fallback posts: one schema, two transports (this ticket keeps `/v1/agent/
/// heartbeat` working untouched as the fallback path).
///
/// `liveness` marks the periodic serve-side heartbeat (IROH-HB-PERIODIC):
/// the receiver only refreshes the pinned row's `last_seen_at` and does not
/// ingest `event` — one events-table row per beat per ship would drown the
/// ledger. False is omitted on the wire, so a full heartbeat keeps its old
/// shape; an old receiver ignores the unknown field and ingests `event`
/// (whose seat is the host name), which is the pre-ticket agent_seen path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HbEnvelope {
    /// Fleet host name of the sender (ledger identity, e.g. `work-runner`).
    pub host: String,
    /// The heartbeat body, verbatim `SeatEvent` semantics.
    pub event: crate::verdict::SeatEvent,
    /// Liveness-only beat: proof of life, never ingested as an event.
    #[serde(default, skip_serializing_if = "is_false")]
    pub liveness: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// The periodic liveness beat a ship's serve sends to the flagship: the
/// claimed host name plus a minimal heartbeat body. `event.seat` is the host
/// name on purpose — an old flagship that does not know `liveness` ingests
/// the body, and a `seat = host` row is exactly what its agent_seen reads.
pub fn liveness_envelope(host: &str) -> HbEnvelope {
    HbEnvelope {
        host: host.to_string(),
        event: crate::verdict::SeatEvent {
            seat: host.to_string(),
            head: None,
            open: Some(0),
            blocked: None,
            dirty: None,
            kind: "heartbeat".into(),
        },
        liveness: true,
    }
}

/// Deadline applied when an exec request names none (IROH-002).
pub const EXEC_DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Exit code reported for a timed-out exec — same convention as the
/// `fleetd host run` CLI (124 = coreutils timeout).
pub const EXEC_EXIT_TIMEOUT: i32 = 124;
/// Exit code for a request refused before execution (unknown peer, bad
/// frame) — 126 = shell "found but cannot execute".
pub const EXEC_EXIT_REFUSED: i32 = 126;

/// One remote execution request on the exec channel (IROH-002). Plain
/// strings inside the length-prefixed JSON frame: the frame is already
/// binary-safe, so base64 would only inflate output by a third.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Shell command line, run via `sh -c` / `cmd /c` on the target.
    pub cmd: String,
    /// Deadline in milliseconds; `None` = [`EXEC_DEFAULT_TIMEOUT_MS`].
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Optional working directory on the target.
    #[serde(default)]
    pub workdir: Option<String>,
}

impl ExecRequest {
    /// Effective deadline.
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(EXEC_DEFAULT_TIMEOUT_MS))
    }
}

/// Execution result sent back on the same stream. The streams travel
/// base64-encoded (`stdout_b64` / `stderr_b64`, the wire contract of
/// `fleetd/exec/1`): a JSON string has to be valid UTF-8 and a command's
/// bytes need not be. Decode with [`ExecResult::stdout`] /
/// [`ExecResult::stderr`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit: i32,
    pub stdout_b64: String,
    pub stderr_b64: String,
    pub elapsed_ms: u64,
    /// True when the streams were cut so the frame fits [`MAX_FRAME_LEN`].
    pub truncated: bool,
    /// Set when the request did not run to a normal exit: refused before
    /// execution, or killed by the deadline.
    #[serde(default)]
    pub error: Option<String>,
}

impl ExecResult {
    /// A request that was refused before anything ran.
    pub fn refused(msg: impl Into<String>) -> Self {
        Self {
            exit: EXEC_EXIT_REFUSED,
            stdout_b64: String::new(),
            stderr_b64: String::new(),
            elapsed_ms: 0,
            truncated: false,
            error: Some(msg.into()),
        }
    }

    /// Map a finished [`crate::hostexec::RunOutcome`] onto the wire shape.
    pub fn from_outcome(out: &crate::hostexec::RunOutcome) -> Self {
        if out.timed_out {
            return Self {
                exit: EXEC_EXIT_TIMEOUT,
                stdout_b64: String::new(),
                stderr_b64: b64(out.stderr.as_bytes()),
                elapsed_ms: out.duration_ms as u64,
                truncated: false,
                error: Some("timeout".into()),
            };
        }
        Self {
            exit: out.exit_code.unwrap_or(1),
            stdout_b64: b64(out.stdout.as_bytes()),
            stderr_b64: b64(out.stderr.as_bytes()),
            elapsed_ms: out.duration_ms as u64,
            truncated: false,
            error: None,
        }
    }

    /// Decoded stdout (lossy UTF-8, like every other run face).
    pub fn stdout(&self) -> String {
        unb64(&self.stdout_b64)
    }

    /// Decoded stderr (lossy UTF-8).
    pub fn stderr(&self) -> String {
        unb64(&self.stderr_b64)
    }

    /// Serialize into a frame no larger than [`MAX_FRAME_LEN`]. Oversized
    /// streams are halved (on char boundaries of the decoded text) until
    /// the JSON fits; the result is marked `truncated`. Fragmentation is a
    /// later ticket — a cut with an honest flag beats a frame the peer
    /// must drop.
    pub fn to_frame(&self) -> Vec<u8> {
        let mut r = self.clone();
        for _ in 0..32 {
            let json = serde_json::to_vec(&r).expect("ExecResult serializes");
            if json.len() <= MAX_FRAME_LEN as usize {
                return encode_frame(&json);
            }
            r.truncated = true;
            let stdout = halve(&r.stdout());
            let stderr = halve(&r.stderr());
            r.stdout_b64 = b64(stdout.as_bytes());
            r.stderr_b64 = b64(stderr.as_bytes());
        }
        // Unreachable in practice (error text alone is tiny); keep the
        // contract anyway: empty streams always fit.
        r.stdout_b64.clear();
        r.stderr_b64.clear();
        r.truncated = true;
        encode_frame(&serde_json::to_vec(&r).expect("ExecResult serializes"))
    }
}

fn halve(s: &str) -> String {
    let n = s.chars().count();
    s.chars().take(n / 2).collect()
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(s: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let payload = b"{\"host\":\"work-runner\"}";
        let frame = encode_frame(payload);
        assert_eq!(&frame[..4], &(payload.len() as u32).to_be_bytes());
        assert_eq!(decode_frame(&frame).unwrap(), payload);
    }

    #[test]
    fn empty_frame_roundtrip() {
        let frame = encode_frame(b"");
        assert_eq!(frame.len(), 4);
        assert_eq!(decode_frame(&frame).unwrap(), b"");
    }

    #[test]
    fn short_buffer_is_truncated() {
        assert_eq!(decode_frame(&[0, 0]), Err(FrameError::Truncated { declared: 0, have: 0 }));
        assert_eq!(
            decode_frame(&[0, 0, 0, 9, b'{']),
            Err(FrameError::Truncated {
                declared: 9,
                have: 1
            })
        );
    }

    #[test]
    fn oversized_length_is_rejected_before_alloc() {
        let mut buf = vec![0xffu8; 8];
        buf[4..8].copy_from_slice(b"body");
        assert_eq!(decode_frame(&buf), Err(FrameError::TooLarge(u32::MAX)));
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut frame = encode_frame(b"hi");
        frame.push(b'x');
        assert_eq!(
            decode_frame(&frame),
            Err(FrameError::Trailing {
                declared: 2,
                have: 3
            })
        );
    }

    #[test]
    fn alpn_strings_match_the_design() {
        assert_eq!(ALPN_HB, b"fleetd/hb/1");
        assert_eq!(ALPN_EXEC, b"fleetd/exec/1");
    }

    #[test]
    fn hb_envelope_serde_roundtrip() {
        let env = HbEnvelope {
            host: "work-runner".into(),
            event: crate::verdict::SeatEvent {
                seat: "fleetd".into(),
                head: Some("abc".into()),
                open: Some(3),
                blocked: None,
                dirty: None,
                kind: "heartbeat".into(),
            },
            liveness: false,
        };
        let json = serde_json::to_vec(&env).unwrap();
        // A full heartbeat keeps its pre-liveness wire shape: no new key.
        assert!(!String::from_utf8_lossy(&json).contains("liveness"));
        let back: HbEnvelope = serde_json::from_slice(&json).unwrap();
        // SeatEvent carries no PartialEq (verdict.rs is shared with other
        // faces); compare the serde view instead.
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&env).unwrap());
    }

    #[test]
    fn liveness_envelope_roundtrips_and_old_shape_decodes() {
        let env = liveness_envelope("work-runner");
        assert!(env.liveness);
        assert_eq!(env.event.seat, "work-runner", "old receivers read seat=host as agent_seen");
        let json = serde_json::to_vec(&env).unwrap();
        let back: HbEnvelope = serde_json::from_slice(&json).unwrap();
        assert!(back.liveness);
        assert_eq!(back.host, "work-runner");
        // A frame from before the field existed decodes as a full heartbeat.
        let old: HbEnvelope = serde_json::from_str(
            r#"{"host":"work-runner","event":{"seat":"fleetd","kind":"heartbeat"}}"#,
        )
        .unwrap();
        assert!(!old.liveness);
    }

    #[test]
    fn envelope_frame_end_to_end() {
        let env = HbEnvelope {
            host: "flagship".into(),
            event: crate::verdict::SeatEvent {
                seat: "fleetd".into(),
                head: None,
                open: Some(1),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
            },
            liveness: false,
        };
        let frame = encode_frame(&serde_json::to_vec(&env).unwrap());
        let payload = decode_frame(&frame).unwrap();
        let back: HbEnvelope = serde_json::from_slice(payload).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&env).unwrap());
    }

    #[test]
    fn exec_request_defaults_timeout_and_workdir() {
        let req: ExecRequest = serde_json::from_str(r#"{"cmd":"hostname"}"#).unwrap();
        assert_eq!(req.cmd, "hostname");
        assert_eq!(req.timeout_ms, None);
        assert_eq!(req.workdir, None);
        assert_eq!(
            req.timeout(),
            std::time::Duration::from_millis(EXEC_DEFAULT_TIMEOUT_MS)
        );

        let req: ExecRequest =
            serde_json::from_str(r#"{"cmd":"ls","timeout_ms":500,"workdir":"/tmp"}"#).unwrap();
        assert_eq!(req.timeout(), std::time::Duration::from_millis(500));
        assert_eq!(req.workdir.as_deref(), Some("/tmp"));
    }

    #[test]
    fn exec_result_from_outcome_maps_exit_and_timeout() {
        use crate::hostexec::RunOutcome;
        let ok = ExecResult::from_outcome(&RunOutcome {
            exit_code: Some(0),
            timed_out: false,
            stdout: "flagship\n".into(),
            stderr: String::new(),
            duration_ms: 12,
        });
        assert_eq!(ok.exit, 0);
        assert_eq!(ok.stdout(), "flagship\n");
        // Wire shape: base64 fields, never raw text.
        assert!(ok.stdout_b64.starts_with("ZmxhZ3NoaXA") && !ok.stdout_b64.contains('\n'));
        assert_eq!(ok.elapsed_ms, 12);
        assert!(!ok.truncated);
        assert_eq!(ok.error, None);

        let killed = ExecResult::from_outcome(&RunOutcome {
            exit_code: None,
            timed_out: true,
            stdout: String::new(),
            stderr: "TIMEOUT after 500ms: sleep 5".into(),
            duration_ms: 517,
        });
        assert_eq!(killed.exit, EXEC_EXIT_TIMEOUT);
        assert_eq!(killed.elapsed_ms, 517);
        assert_eq!(killed.error.as_deref(), Some("timeout"));

        // No exit code without a timeout is a spawn failure: report 1, not 0.
        let failed = ExecResult::from_outcome(&RunOutcome {
            exit_code: None,
            timed_out: false,
            stdout: String::new(),
            stderr: "No such file".into(),
            duration_ms: 1,
        });
        assert_eq!(failed.exit, 1);
        assert_eq!(failed.error, None);
    }

    #[test]
    fn exec_frame_roundtrip_keeps_small_streams_intact() {
        let res = ExecResult::from_outcome(&crate::hostexec::RunOutcome {
            exit_code: Some(3),
            timed_out: false,
            stdout: "x".repeat(1000),
            stderr: "boom".into(),
            duration_ms: 7,
        });
        let frame = res.to_frame();
        assert!(frame.len() <= 4 + MAX_FRAME_LEN as usize);
        let back: ExecResult = serde_json::from_slice(decode_frame(&frame).unwrap()).unwrap();
        assert_eq!(back, res);
    }

    #[test]
    fn exec_frame_truncates_huge_streams_to_fit() {
        let res = ExecResult::from_outcome(&crate::hostexec::RunOutcome {
            exit_code: Some(0),
            timed_out: false,
            stdout: "y".repeat(4 * 1024 * 1024),
            stderr: "z".repeat(1024 * 1024),
            duration_ms: 30,
        });
        let frame = res.to_frame();
        assert!(
            frame.len() <= 4 + MAX_FRAME_LEN as usize,
            "frame is {} bytes",
            frame.len()
        );
        let back: ExecResult = serde_json::from_slice(decode_frame(&frame).unwrap()).unwrap();
        assert!(back.truncated);
        assert_eq!(back.exit, 0);
        assert!(back.stdout().starts_with("yyyy"));
        assert!(back.stderr().starts_with("zzzz"));
    }

    #[test]
    fn exec_frame_truncation_stays_on_char_boundaries() {
        let res = ExecResult::from_outcome(&crate::hostexec::RunOutcome {
            exit_code: Some(0),
            timed_out: false,
            stdout: "汉字".repeat(300_000),
            stderr: String::new(),
            duration_ms: 1,
        });
        let frame = res.to_frame();
        assert!(frame.len() <= 4 + MAX_FRAME_LEN as usize);
        let back: ExecResult = serde_json::from_slice(decode_frame(&frame).unwrap()).unwrap();
        assert!(back.truncated);
        // Every char survived whole: no replacement chars from a mid-code-point cut.
        assert!(back.stdout().chars().all(|c| c == '汉' || c == '字'));
    }

    #[test]
    fn refused_result_is_explicit() {
        let res = ExecResult::refused("unknown peer");
        assert_eq!(res.exit, EXEC_EXIT_REFUSED);
        assert_eq!(res.error.as_deref(), Some("unknown peer"));
        assert!(res.stdout().is_empty() && res.stderr().is_empty());
        let back: ExecResult =
            serde_json::from_slice(decode_frame(&res.to_frame()).unwrap()).unwrap();
        assert_eq!(back, res);
    }

    #[test]
    fn exec_result_wire_carries_bytes_that_are_not_utf8() {
        // The frame is JSON, so raw bytes ride base64: stdout of ff fe 0a
        // survives the round trip byte for byte.
        let raw = [0xff, 0xfe, b'\n'];
        let res = ExecResult {
            exit: 0,
            stdout_b64: b64(&raw),
            stderr_b64: String::new(),
            elapsed_ms: 1,
            truncated: false,
            error: None,
        };
        let frame = res.to_frame();
        let json = decode_frame(&frame).unwrap();
        let text = String::from_utf8(json.to_vec()).unwrap();
        assert!(text.contains("\"stdout_b64\"") && !text.contains('\u{fffd}'));
        let back: ExecResult = serde_json::from_slice(json).unwrap();
        assert_eq!(back, res);
        assert_eq!(unb64_bytes(&back.stdout_b64), raw.to_vec());
        // Text readers see lossy UTF-8, never a failure.
        assert_eq!(res.stdout(), "\u{fffd}\u{fffd}\n");
    }

    fn unb64_bytes(s: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(s)
            .expect("test input is valid base64")
    }
}
