//! fleetd-register: node registry (registration center face).
//!
//! Registry (split out 2026-11-27): registration, liveness and counts on
//! the agent_seen table — a pure API layer with no protocol shapes (the
//! Heartbeat types live in fleetd-relay) and no forwarding queue (the tasks
//! table lives in fleetd-relay::forward; forwarding only bumps a counter
//! via bump_pulls, neither side knows the other's schema).

pub mod registry;

pub use registry::{alive_since, bump_pulls, record_heartbeat};
