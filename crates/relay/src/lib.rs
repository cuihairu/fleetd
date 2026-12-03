//! fleetd-relay: heartbeat pull protocol.
//!
//! Relay protocol layer (split out 2026-11-27): the flagship's heartbeat
//! endpoint handling and the ship-side heartbeat pull loop share one
//! contract (Heartbeat/HeartbeatReply/PullDispatch). Its own crate so the
//! server (endpoint) and the agent (loop) each depend on it, with the
//! protocol shape defined in exactly one place.

pub mod forward;
pub mod relay;

pub use forward::{queue_exec, queue_pull, queue_secret};
pub use forward::{ExecRequest, ExecResult, PullDispatch};
pub use forward::{SecretDeliver, SecretItem, SecretResult};
pub use relay::{heartbeat, Heartbeat, HeartbeatReply, LaunchFailure};
