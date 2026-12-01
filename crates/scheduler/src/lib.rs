//! fleetd-scheduler: events HTTP face, scheduler, headless runs, MCP, pyhost, SCM.
//! Server layer — depends on the ledger/dispatch primitives in fleetd-core.

#[cfg(target_os = "windows")]
pub mod afunix_win;
pub mod attach;
pub mod callback;
pub mod events;
pub mod gateway;
pub mod headless;
pub mod infra;
pub mod iroh_face;
pub mod iroh_liveness;
pub mod jobs;
pub mod loadwatch;
pub mod presence;
pub mod review_check;
pub mod route_state;
pub mod pyhost;
pub mod scheduler;
pub mod selfupdate;
pub mod sources;
pub mod webhook;
pub mod watch;
// The Windows SCM face moved to the `service` crate with the 2026-11-27
// split; it is declared there (cfg-gated), not here.
