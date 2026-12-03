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
/// Exec channel ALPN: one [`ExecRequest`] frame in, one result — a header
/// frame plus, for large streams, chunk frames — back on the same stream.
pub const ALPN_EXEC: &[u8] = b"fleetd/exec/1";
/// Gateway channel ALPN (GATEWAY-FORWARD-001): raw byte pipes, no frames —
/// one bidirectional stream per forwarded TCP connection, pumped to EOF
/// both ways. LLM traffic is SSE, so nothing on this channel may parse,
/// buffer or reshape the bytes (scheduler::gateway).
pub const ALPN_GATEWAY: &[u8] = b"fleetd/gateway/1";

/// Frame cap: heartbeats are small JSON documents and exec results that do
/// not fit one frame travel as a header plus chunk frames
/// ([`ExecResult::to_frames`]); anything larger is a bug or an attack —
/// refuse before allocating.
pub const MAX_FRAME_LEN: u32 = 256 * 1024;

/// The wire protocol version this build speaks (VERSION-NEGOT-001). Every
/// envelope carries it; a receiver compares it against its own
/// [`MIN_PROTOCOL`]. Bump when a wire change would silently corrupt an
/// older peer — the heartbeat channel stays compatible by serde default,
/// so this starts at 1 and only moves when the answer is no.
pub const PROTOCOL: u32 = 1;
/// The lowest wire protocol this build accepts from a peer. A peer below
/// it is not kicked — its heartbeats still ingest — but the receiver marks
/// the host `incompatible` on the health faces so an operator upgrades it
/// (VERSION-NEGOT-001: explicit marking, never a silent drop).
pub const MIN_PROTOCOL: u32 = 1;

/// What a version check concluded. `PeerBehind` is the actionable case:
/// the peer speaks an older protocol than this side accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Negotiation {
    /// Both directions within bounds.
    Compatible,
    /// The peer's protocol is below this side's minimum — mark it
    /// incompatible, keep ingesting.
    PeerBehind {
        /// The peer's reported protocol.
        peer: u32,
        /// This side's [`MIN_PROTOCOL`].
        min: u32,
    },
    /// This side is the one behind: the peer's minimum refuses us. Nothing
    /// to mark on a peer that outranks us; the sender-side face logs it.
    WeBehind {
        /// This side's [`PROTOCOL`].
        ours: u32,
        /// The peer's reported minimum.
        peer_min: u32,
    },
}

/// Compare one side's `(protocol, min_protocol)` against the peer's. A
/// peer that reports `protocol = 0` predates negotiation entirely — the
/// serde default — and reads as `PeerBehind` from a v1 receiver: the
/// honest state is "upgrade this ship so it speaks versioning".
pub fn negotiate(mine: (u32, u32), theirs: (u32, u32)) -> Negotiation {
    let (my_proto, my_min) = mine;
    let (their_proto, their_min) = theirs;
    if their_proto < my_min {
        Negotiation::PeerBehind {
            peer: their_proto,
            min: my_min,
        }
    } else if my_proto < their_min {
        Negotiation::WeBehind {
            ours: my_proto,
            peer_min: their_min,
        }
    } else {
        Negotiation::Compatible
    }
}

/// The flagship's version reply (VERSION-NEGOT-001): one extra frame after
/// the byte-exact echo on the same hb stream. New ships read it (best
/// effort — a pre-negotiation flagship sends nothing more) and learn where
/// the flagship stands; old ships never read a second frame and are
/// untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HbHello {
    /// The flagship's [`PROTOCOL`].
    pub protocol: u32,
    /// The flagship's [`MIN_PROTOCOL`] — what it demands of ships.
    pub min_protocol: u32,
}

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
    /// The sender's wire protocol (VERSION-NEGOT-001). `0` (omitted on the
    /// wire) means the sender predates negotiation; a v1 receiver reads
    /// that as `PeerBehind` — the upgrade marker, not a kick.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub protocol: u32,
    /// The lowest protocol the sender accepts from its peer.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub min_protocol: u32,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// The periodic liveness beat a ship's serve sends to the flagship: the
/// claimed host name plus a minimal heartbeat body. `event.seat` is the host
/// name on purpose — an old flagship that does not know `liveness` ingests
/// the body, and a `seat = host` row is exactly what its agent_seen reads.
///
/// DEPRECATED face (SEAT-HOST-SPLIT-001, 2026-12-03): `seat = host` is a
/// wire-compat shim only. Since migration v17 the flagship's seats table
/// holds real seats (tmux/container/native/vm executors) and machines live in
/// the loadgate/resources planes (`/v1/load`, `/v1/machines`, board `hosts`).
/// New flagships must not ingest this envelope into `seats`; new senders
/// should keep sending it (old flagships still rely on it) but treat the
/// `seat` field as a machine identifier, never a seat.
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
            attempt: None,
        },
        liveness: true,
        protocol: PROTOCOL,
        min_protocol: MIN_PROTOCOL,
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
/// bytes need not be. They are the command's **exact** bytes (IROH-006):
/// [`ExecResult::stdout_bytes`] gives them back, [`ExecResult::stdout`]
/// the cleaned text an operator reads.
///
/// Large results arrive as this header plus chunk frames (see
/// [`StreamFrag`]); a result that fits one frame is byte for byte the
/// pre-fragmentation shape, so `frag` is omitted unless it is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit: i32,
    pub stdout_b64: String,
    pub stderr_b64: String,
    pub elapsed_ms: u64,
    /// True when the streams are **not** complete in this frame: cut on
    /// the target at the output cap, or — on a header that carries
    /// [`Self::frag`] — not carried at all (a reader that reassembles
    /// clears it; one too old to reassemble sees an honest cut).
    pub truncated: bool,
    /// Set when the request did not run to a normal exit: refused before
    /// execution, or killed by the deadline.
    #[serde(default)]
    pub error: Option<String>,
    /// Present only on a header whose streams follow as chunk frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frag: Option<StreamFrag>,
}

/// How a fragmented result's payload is encoded on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PayloadEnc {
    /// `stdout || stderr`, verbatim.
    Identity,
    /// gzip of `stdout || stderr`, used only when smaller than verbatim.
    Gzip,
}

/// Header fields of a fragmented result (IROH-006). The header carries no
/// streams; the payload follows in `chunks` consecutive frames, each at
/// most [`MAX_FRAME_LEN`], and must decode to exactly the declared sizes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamFrag {
    pub enc: PayloadEnc,
    /// Decoded stdout length in bytes.
    pub stdout_len: u64,
    /// Decoded stderr length in bytes.
    pub stderr_len: u64,
    /// Number of chunk frames that follow the header.
    pub chunks: u32,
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
            frag: None,
        }
    }

    /// Map a finished [`crate::hostexec::RunOutcome`] onto the wire shape:
    /// the exact bytes, flagged when the target cut them at its cap.
    pub fn from_outcome(out: &crate::hostexec::RunOutcome) -> Self {
        if out.timed_out {
            return Self {
                exit: EXEC_EXIT_TIMEOUT,
                stdout_b64: String::new(),
                stderr_b64: b64(out.stderr.as_bytes()),
                elapsed_ms: out.duration_ms as u64,
                truncated: false,
                error: Some("timeout".into()),
                frag: None,
            };
        }
        Self {
            exit: out.exit_code.unwrap_or(1),
            stdout_b64: b64(&out.stdout_raw),
            stderr_b64: b64(&out.stderr_raw),
            elapsed_ms: out.duration_ms as u64,
            truncated: out.stdout_cut || out.stderr_cut,
            error: None,
            frag: None,
        }
    }

    /// The command's exact stdout bytes.
    pub fn stdout_bytes(&self) -> Vec<u8> {
        unb64(&self.stdout_b64)
    }

    /// The command's exact stderr bytes.
    pub fn stderr_bytes(&self) -> Vec<u8> {
        unb64(&self.stderr_b64)
    }

    /// Stdout as an operator reads it: the same lossy decode + cleaning
    /// every run face applies (ANSI stripped, CR collapsed, undecodable
    /// bytes as U+FFFD). Derived from the exact bytes, never carried.
    pub fn stdout(&self) -> String {
        crate::hostexec::clean_text(&crate::hostexec::decode_output(&self.stdout_bytes()))
    }

    /// Stderr as an operator reads it (see [`Self::stdout`]).
    pub fn stderr(&self) -> String {
        crate::hostexec::clean_text(&crate::hostexec::decode_output(&self.stderr_bytes()))
    }

    /// The frames of one result on the wire. A result that fits
    /// [`MAX_FRAME_LEN`] is one frame, exactly the pre-fragmentation
    /// shape. A larger one is a header without streams (`truncated` set,
    /// [`StreamFrag`] describing the rest) followed by chunk frames
    /// carrying `stdout || stderr`, gzip'd when that is smaller. An old
    /// dialer reading only the header reports a cut, not a dropped frame.
    pub fn to_frames(&self) -> Vec<Vec<u8>> {
        let json = serde_json::to_vec(self).expect("ExecResult serializes");
        if json.len() <= MAX_FRAME_LEN as usize {
            return vec![encode_frame(&json)];
        }
        let stdout = self.stdout_bytes();
        let stderr = self.stderr_bytes();
        let mut payload = stdout.clone();
        payload.extend_from_slice(&stderr);
        let (enc, body) = encode_payload(&payload);
        let chunk_len = MAX_FRAME_LEN as usize;
        let header = ExecResult {
            stdout_b64: String::new(),
            stderr_b64: String::new(),
            truncated: true,
            frag: Some(StreamFrag {
                enc,
                stdout_len: stdout.len() as u64,
                stderr_len: stderr.len() as u64,
                chunks: body.len().div_ceil(chunk_len) as u32,
            }),
            ..self.clone()
        };
        let mut frames = Vec::with_capacity(1 + body.len().div_ceil(chunk_len));
        frames.push(encode_frame(
            &serde_json::to_vec(&header).expect("ExecResult serializes"),
        ));
        frames.extend(body.chunks(chunk_len).map(encode_frame));
        frames
    }

    /// Dialer side of fragmentation: the parsed header plus the payloads
    /// of the chunk frames read after it, back to one complete result.
    /// Errors name what was wrong — a transfer that stopped short, a body
    /// that decodes to anything but the declared sizes — so a partial
    /// result is never mistaken for a whole one.
    pub fn reassemble(mut self, chunks: &[Vec<u8>]) -> Result<Self, String> {
        let Some(frag) = self.frag.clone() else {
            return Ok(self);
        };
        if chunks.len() != frag.chunks as usize {
            return Err(format!(
                "result stream carried {} of {} chunks",
                chunks.len(),
                frag.chunks
            ));
        }
        let mut body = Vec::new();
        for chunk in chunks {
            body.extend_from_slice(chunk);
        }
        let total = frag.stdout_len.saturating_add(frag.stderr_len);
        let payload = decode_payload(frag.enc, &body, total)?;
        if payload.len() as u64 != total {
            return Err(format!(
                "result payload is {} bytes, header declares {total}",
                payload.len()
            ));
        }
        let split = frag.stdout_len as usize;
        self.stdout_b64 = b64(&payload[..split]);
        self.stderr_b64 = b64(&payload[split..]);
        self.truncated = false;
        self.frag = None;
        Ok(self)
    }
}

/// Below this a gzip header costs more than the compression saves on a
/// QUIC stream that already has no MTU to respect.
const GZIP_MIN_BYTES: usize = 16 * 1024;

/// Compress `raw` when it is big enough and the result is actually
/// smaller (random bytes do not compress); verbatim otherwise.
fn encode_payload(raw: &[u8]) -> (PayloadEnc, Vec<u8>) {
    use std::io::Write;
    if raw.len() >= GZIP_MIN_BYTES {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        if encoder.write_all(raw).is_ok() {
            if let Ok(packed) = encoder.finish() {
                if packed.len() < raw.len() {
                    return (PayloadEnc::Gzip, packed);
                }
            }
        }
    }
    (PayloadEnc::Identity, raw.to_vec())
}

/// Undo [`encode_payload`] with `limit` as the most bytes the body may
/// inflate to: one byte more and the transfer is refused instead of
/// buffered — the header is the peer's promise, not a budget to exceed.
fn decode_payload(enc: PayloadEnc, body: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    match enc {
        PayloadEnc::Identity => Ok(body.to_vec()),
        PayloadEnc::Gzip => {
            use std::io::Read;
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(body)
                .take(limit.saturating_add(1))
                .read_to_end(&mut out)
                .map_err(|e| format!("result payload is not valid gzip: {e}"))?;
            Ok(out)
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(s: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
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
        assert_eq!(ALPN_GATEWAY, b"fleetd/gateway/1");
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
                attempt: None,
            },
            liveness: false,
            protocol: PROTOCOL,
            min_protocol: MIN_PROTOCOL,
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
        // VERSION-NEGOT-001: the beat reports this build's protocol window.
        assert_eq!(
            (env.protocol, env.min_protocol),
            (PROTOCOL, MIN_PROTOCOL),
            "the ship tells the flagship what it speaks"
        );
        let json = serde_json::to_vec(&env).unwrap();
        let back: HbEnvelope = serde_json::from_slice(&json).unwrap();
        assert!(back.liveness);
        assert_eq!(back.host, "work-runner");
        assert_eq!((back.protocol, back.min_protocol), (PROTOCOL, MIN_PROTOCOL));
        // A frame from before the field existed decodes as a full heartbeat.
        let old: HbEnvelope = serde_json::from_str(
            r#"{"host":"work-runner","event":{"seat":"fleetd","kind":"heartbeat"}}"#,
        )
        .unwrap();
        assert!(!old.liveness);
        // Serde defaults keep the pre-negotiation wire shape valid: 0s, and
        // the keys stay OFF the wire when they are 0 (an old receiver must
        // not trip on unknown fields — serde skips them either way, the
        // byte-exact echo must not grow for default envelopes).
        assert_eq!((old.protocol, old.min_protocol), (0, 0));
        let bare = serde_json::to_string(&old).unwrap();
        assert!(
            !bare.contains("protocol"),
            "zero versions stay off the wire: {bare}"
        );
    }

    #[test]
    fn negotiate_table_covers_both_directions_and_pre_negotiation_peers() {
        // In step: both speak 1, both accept 1.
        assert_eq!(negotiate((1, 1), (1, 1)), Negotiation::Compatible);
        // Peer ahead of us but still accepting us: compatible.
        assert_eq!(negotiate((1, 1), (2, 1)), Negotiation::Compatible);
        // Peer's protocol below our floor: mark, don't kick.
        assert_eq!(
            negotiate((1, 1), (0, 0)),
            Negotiation::PeerBehind { peer: 0, min: 1 },
            "a pre-negotiation peer is PeerBehind from a v1 receiver"
        );
        assert_eq!(
            negotiate((2, 2), (1, 1)),
            Negotiation::PeerBehind {
                peer: 1,
                min: 2
            }
        );
        // We are the outdated side: the peer's floor refuses us.
        assert_eq!(
            negotiate((1, 1), (2, 2)),
            Negotiation::WeBehind {
                ours: 1,
                peer_min: 2
            }
        );
        // A peer with no floor accepts anything we speak.
        assert_eq!(negotiate((3, 1), (1, 0)), Negotiation::Compatible);
    }

    #[test]
    fn hb_hello_roundtrips_and_defaults_are_explicit() {
        let hello = HbHello {
            protocol: PROTOCOL,
            min_protocol: MIN_PROTOCOL,
        };
        let json = serde_json::to_vec(&hello).unwrap();
        let back: HbHello = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, hello);
        // HbHello always carries explicit numbers — no serde-defaulted
        // zeros on this frame, a missing field is a decode error.
        assert!(serde_json::from_str::<HbHello>(r#"{"protocol":1}"#).is_err());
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
                attempt: None,
            },
            liveness: false,
            protocol: 0,
            min_protocol: 0,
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
        let mut ok = RunOutcome::from_raw(Some(0), b"flagship\n".to_vec(), Vec::new());
        ok.duration_ms = 12;
        let ok = ExecResult::from_outcome(&ok);
        assert_eq!(ok.exit, 0);
        // Wire shape: base64 of the exact bytes, never raw text.
        assert!(ok.stdout_b64.starts_with("ZmxhZ3NoaXA") && !ok.stdout_b64.contains('\n'));
        assert_eq!(ok.stdout_bytes(), b"flagship\n");
        // Text view: cleaned like `host run` shows it.
        assert_eq!(ok.stdout(), "flagship");
        assert_eq!(ok.elapsed_ms, 12);
        assert!(!ok.truncated);
        assert_eq!(ok.error, None);
        assert_eq!(ok.frag, None);

        let mut timed_out =
            RunOutcome::from_raw(None, Vec::new(), b"TIMEOUT after 500ms: sleep 5".to_vec());
        timed_out.timed_out = true;
        timed_out.duration_ms = 517;
        let killed = ExecResult::from_outcome(&timed_out);
        assert_eq!(killed.exit, EXEC_EXIT_TIMEOUT);
        assert_eq!(killed.elapsed_ms, 517);
        assert_eq!(killed.error.as_deref(), Some("timeout"));
        assert_eq!(killed.stderr(), "TIMEOUT after 500ms: sleep 5");

        // No exit code without a timeout is a spawn failure: report 1, not 0.
        let failed = ExecResult::from_outcome(&RunOutcome::from_raw(
            None,
            Vec::new(),
            b"No such file".to_vec(),
        ));
        assert_eq!(failed.exit, 1);
        assert_eq!(failed.error, None);

        // A stream cut at the target's cap is flagged, not hidden.
        let mut cut = RunOutcome::from_raw(Some(0), b"abc".to_vec(), Vec::new());
        cut.stdout_cut = true;
        assert!(ExecResult::from_outcome(&cut).truncated);
    }

    fn text_outcome(stdout: &[u8], stderr: &[u8]) -> crate::hostexec::RunOutcome {
        crate::hostexec::RunOutcome::from_raw(Some(3), stdout.to_vec(), stderr.to_vec())
    }

    /// Parse every frame; the caller asserts the shape.
    fn payloads(frames: &[Vec<u8>]) -> Vec<Vec<u8>> {
        frames
            .iter()
            .map(|f| decode_frame(f).expect("frame within cap").to_vec())
            .collect()
    }

    /// Deterministic bytes that do not compress and are not UTF-8.
    fn noisy(len: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn exec_frame_roundtrip_keeps_small_streams_intact() {
        let res = ExecResult::from_outcome(&text_outcome(&noisy(1000), b"boom"));
        let frames = res.to_frames();
        assert_eq!(frames.len(), 1);
        let parts = payloads(&frames);
        let text = String::from_utf8(parts[0].clone()).unwrap();
        // Pre-fragmentation shape: no frag key on the wire for a small result.
        assert!(!text.contains("\"frag\"") && text.contains("\"stdout_b64\""));
        let back: ExecResult = serde_json::from_slice(&parts[0]).unwrap();
        assert_eq!(back, res);
        assert_eq!(back.stdout_bytes(), noisy(1000));
        assert_eq!(back.stderr(), "boom");
    }

    #[test]
    fn exec_frames_carry_huge_streams_whole() {
        // 4 MiB + 1 MiB: three times the old cap, which used to come back halved to fit.
        let stdout = "y".repeat(4 * 1024 * 1024);
        let stderr = "z".repeat(1024 * 1024);
        let res = ExecResult::from_outcome(&text_outcome(stdout.as_bytes(), stderr.as_bytes()));
        let frames = res.to_frames();
        let cap = 4 + MAX_FRAME_LEN as usize;
        assert!(frames.len() >= 2, "header plus chunk frames");
        // 5 MiB of one letter gzip to a few KB: a single chunk is the point.
        assert!(
            frames.iter().all(|f| f.len() <= cap),
            "every frame within cap"
        );
        let parts = payloads(&frames);
        let header: ExecResult = serde_json::from_slice(&parts[0]).unwrap();
        assert!(header.truncated && header.stdout_b64.is_empty() && header.stderr_b64.is_empty());
        let frag = header.frag.clone().expect("header describes the chunks");
        assert_eq!(frag.enc, PayloadEnc::Gzip);
        assert_eq!(frag.stdout_len, stdout.len() as u64);
        assert_eq!(frag.stderr_len, stderr.len() as u64);
        assert_eq!(frag.chunks as usize, parts.len() - 1);
        let back = header.reassemble(&parts[1..]).unwrap();
        assert_eq!(back.exit, 3);
        assert!(!back.truncated);
        assert_eq!(back.frag, None);
        assert_eq!(back.stdout_bytes(), stdout.as_bytes());
        assert_eq!(back.stderr_bytes(), stderr.as_bytes());
    }

    #[test]
    fn exec_frames_keep_bytes_that_are_not_utf8_whole() {
        // Every byte value, NULs and lone continuation bytes included, past
        // the cap: incompressible, so verbatim; byte for byte either way.
        let stdout = noisy(1024 * 1024);
        let stderr = noisy(256 * 1024);
        let res = ExecResult::from_outcome(&text_outcome(&stdout, &stderr));
        let parts = payloads(&res.to_frames());
        let header: ExecResult = serde_json::from_slice(&parts[0]).unwrap();
        let frag = header.frag.clone().expect("fragmented");
        assert_eq!(frag.enc, PayloadEnc::Identity);
        let back = header.reassemble(&parts[1..]).unwrap();
        assert_eq!(back.stdout_bytes(), stdout);
        assert_eq!(back.stderr_bytes(), stderr);
        assert!(!back.truncated);
        // Small enough to fit: the same bytes inline, no frag at all.
        let small: Vec<u8> = (0..=255u8).cycle().take(100 * 1024).collect();
        let res = ExecResult::from_outcome(&text_outcome(&small, &[]));
        let frames = res.to_frames();
        assert_eq!(frames.len(), 1);
        let back: ExecResult = serde_json::from_slice(&payloads(&frames)[0]).unwrap();
        assert_eq!(back.stdout_bytes(), small);
        assert!(!back.truncated);
    }

    #[test]
    fn encode_payload_picks_gzip_only_when_it_is_smaller() {
        let text = "y".repeat(100 * 1024);
        let (enc, packed) = encode_payload(text.as_bytes());
        assert_eq!(enc, PayloadEnc::Gzip);
        assert!(packed.len() < text.len() / 10);
        let (enc, verbatim) = encode_payload(&noisy(100 * 1024));
        assert_eq!(enc, PayloadEnc::Identity);
        assert_eq!(verbatim, noisy(100 * 1024));
        // Too small to be worth a gzip header.
        let (enc, _) = encode_payload(&text.as_bytes()[..GZIP_MIN_BYTES - 1]);
        assert_eq!(enc, PayloadEnc::Identity);
    }

    #[test]
    fn reassemble_refuses_short_transfers_and_lying_headers() {
        let stdout = "y".repeat(1024 * 1024);
        let res = ExecResult::from_outcome(&text_outcome(stdout.as_bytes(), &[]));
        let parts = payloads(&res.to_frames());
        let header: ExecResult = serde_json::from_slice(&parts[0]).unwrap();

        // Stream ended before the last chunk.
        let short = header
            .clone()
            .reassemble(&parts[1..parts.len() - 1])
            .unwrap_err();
        assert!(short.contains("chunks"), "{short}");
        // More chunks than the header promised.
        let mut extra = parts[1..].to_vec();
        extra.push(vec![]);
        let long = header.clone().reassemble(&extra).unwrap_err();
        assert!(long.contains("chunks"), "{long}");

        // A header understating the payload: identity refuses the size mismatch...
        let lying = ExecResult {
            frag: Some(StreamFrag {
                enc: PayloadEnc::Identity,
                stdout_len: 10,
                stderr_len: 0,
                chunks: 1,
            }),
            ..header.clone()
        };
        let err = lying.reassemble(&[stdout.as_bytes().to_vec()]).unwrap_err();
        assert!(err.contains("header declares 10"), "{err}");

        // ...and gzip inflating past its promise is cut off, not buffered.
        let bomb = ExecResult {
            frag: Some(StreamFrag {
                enc: PayloadEnc::Gzip,
                stdout_len: 16,
                stderr_len: 0,
                chunks: 1,
            }),
            ..header.clone()
        };
        let err = bomb.reassemble(&parts[1..]).unwrap_err();
        assert!(err.contains("header declares 16"), "{err}");

        // Garbage as gzip is an error, not a panic.
        let junk = ExecResult {
            frag: Some(StreamFrag {
                enc: PayloadEnc::Gzip,
                stdout_len: 4,
                stderr_len: 0,
                chunks: 1,
            }),
            ..header.clone()
        };
        assert!(
            junk.reassemble(&[vec![1, 2, 3, 4]])
                .unwrap_err()
                .contains("gzip")
        );
    }

    #[test]
    fn old_dialer_reads_a_fragmented_header_as_a_cut() {
        // A dialer from before fragmentation parses one frame and stops:
        // it must see exit + a flagged cut with empty streams, never a
        // dropped frame and never a silently whole-looking result.
        let stdout = "y".repeat(1024 * 1024);
        let res = ExecResult::from_outcome(&text_outcome(stdout.as_bytes(), &[]));
        let parts = payloads(&res.to_frames());
        let seen: ExecResult = serde_json::from_slice(&parts[0]).unwrap();
        assert_eq!(seen.exit, 3);
        assert!(seen.truncated);
        assert!(seen.stdout().is_empty());
    }

    #[test]
    fn refused_result_is_explicit() {
        let res = ExecResult::refused("unknown peer");
        assert_eq!(res.exit, EXEC_EXIT_REFUSED);
        assert_eq!(res.error.as_deref(), Some("unknown peer"));
        assert!(res.stdout().is_empty() && res.stderr().is_empty());
        let frames = res.to_frames();
        assert_eq!(frames.len(), 1);
        let back: ExecResult = serde_json::from_slice(decode_frame(&frames[0]).unwrap()).unwrap();
        assert_eq!(back, res);
    }

    #[test]
    fn exec_result_wire_carries_bytes_that_are_not_utf8() {
        // The frame is JSON, so raw bytes ride base64: stdout of ff 80 0a
        // survives the round trip byte for byte; the text view is lossy.
        let raw = [0xff, 0x80, b'\n'];
        let res = ExecResult {
            exit: 0,
            stdout_b64: b64(&raw),
            stderr_b64: String::new(),
            elapsed_ms: 1,
            truncated: false,
            error: None,
            frag: None,
        };
        let frames = res.to_frames();
        let json = decode_frame(&frames[0]).unwrap();
        let text = String::from_utf8(json.to_vec()).unwrap();
        assert!(text.contains("\"stdout_b64\"") && !text.contains('\u{fffd}'));
        let back: ExecResult = serde_json::from_slice(json).unwrap();
        assert_eq!(back, res);
        assert_eq!(back.stdout_bytes(), raw.to_vec());
        assert_eq!(back.stdout(), "\u{fffd}\u{fffd}");
    }
}
