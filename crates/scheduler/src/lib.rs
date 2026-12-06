//! fleetd-scheduler: events HTTP face, scheduler, headless runs, MCP, pyhost, SCM.
//! Server layer — depends on the ledger/dispatch primitives in fleetd-core.

#[cfg(target_os = "windows")]
pub mod afunix_win;
pub mod attach;
pub mod attach_remote;
pub mod callback;
pub mod events;
pub mod fleet_health;
pub mod gateway;
pub mod headless;
pub mod health;
pub mod infra;
pub mod iroh_face;
pub mod iroh_liveness;
pub mod jobs;
pub mod loadwatch;
pub mod presence;
pub mod pwa;
pub mod pyhost;
pub mod reap;
pub mod review_check;
pub mod route_state;
pub mod scheduler;
pub mod seatfeed;
pub mod seatstream;
pub mod selfupdate;
pub mod sources;
pub mod svcwatch;
mod transcript;
pub mod watch;
pub mod webhook;
// The Windows SCM face moved to the `service` crate with the 2026-11-27
// split; it is declared there (cfg-gated), not here.
