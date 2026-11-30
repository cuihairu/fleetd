//! Wire format for the fleetd iroh ALPN channels (IROH-001).
//!
//! Channel plan (docs/design/iroh-transport.md §3): `fleetd/hb/1` carries
//! heartbeat envelopes, `fleetd/exec/1` is reserved for the exec face
//! (IROH-002). Frames are length-prefixed so each side reads exactly one
//! frame per bidirectional stream without guessing boundaries:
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
/// Exec channel ALPN (reserved; IROH-002 wires the request/response face).
pub const ALPN_EXEC: &[u8] = b"fleetd/exec/1";

/// Frame cap: heartbeats are small JSON documents; anything larger is a bug
/// or an attack — refuse before allocating.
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HbEnvelope {
    /// Fleet host name of the sender (ledger identity, e.g. `work-runner`).
    pub host: String,
    /// The heartbeat body, verbatim `SeatEvent` semantics.
    pub event: crate::verdict::SeatEvent,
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
        };
        let json = serde_json::to_vec(&env).unwrap();
        let back: HbEnvelope = serde_json::from_slice(&json).unwrap();
        // SeatEvent carries no PartialEq (verdict.rs is shared with other
        // faces); compare the serde view instead.
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&env).unwrap());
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
        };
        let frame = encode_frame(&serde_json::to_vec(&env).unwrap());
        let payload = decode_frame(&frame).unwrap();
        let back: HbEnvelope = serde_json::from_slice(payload).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&env).unwrap());
    }
}
