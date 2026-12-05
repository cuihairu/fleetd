//! fleetd-tray library face. The tray binary is Windows-only, but the board
//! URL contract (TRAY-001), the menu plan (TRAY-MENU-DEDUP) and the
//! flagship HTTP/SSE data plane (FLEET-REMOTE-VIEW-001 face 2) are pure and
//! testable everywhere.

pub mod board;
pub mod menu;
pub mod stream;

#[cfg(target_os = "windows")]
pub mod afunix;
#[cfg(target_os = "windows")]
pub mod tray;

#[cfg(target_os = "windows")]
pub use tray::spawn;
#[cfg(target_os = "windows")]
pub use tray::wait_forever;
