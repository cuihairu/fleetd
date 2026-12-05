//! fleetd-mcp: stdio MCP tool face.
//!
//! Standalone entry (the `fleetd mcp` subcommand): exposes the fleet
//! query/operation tools to external AI clients such as Claude/Cursor.
//! No runtime coupling with the flagship HTTP faces (scheduler/events);
//! its own crate since the 2026-11-27 split (it had been mixed into the
//! flagship service layer by mistake).

pub mod mcp_server;
pub mod tools;
pub use mcp_server::run_stdio;
pub mod registered;
pub mod stale;
