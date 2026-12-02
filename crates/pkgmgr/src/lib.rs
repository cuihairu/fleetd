//! Package-manager plane (PM-001, user order 2026-12-03).
//!
//! fleetd tracks which package managers exist on each host, what registry
//! source each one currently uses, whether that source is a mirror, and how
//! far away it is. It can also switch a manager to a built-in mirror
//! (Chinese acceleration lists: npmmirror, Tsinghua, Aliyun, rsproxy,
//! USTC) with a timestamped backup and a `--restore` rollback.
//!
//! Scope: CONFIGURATION only — which source each manager points at. The
//! managers themselves are installed by humans (see the resource-plane
//! design note in crates/store/src/resources.rs).
//!
//! Remote commands follow the fleet convention: `local` runs directly,
//! anything else goes over ssh. Windows hosts land in cmd.exe, so windows
//! payloads are either plain commands (npm/pip/winget/scoop/cargo all have
//! cmd-compatible CLIs) or `powershell -EncodedCommand` (UTF-16LE base64,
//! same pattern as crates/mcp/src/tools.rs) when a file write is needed.
//! imac is such a host — its ssh lands in cmd, not PowerShell (lesson:
//! imac is Windows behind the name).

pub mod detect;
pub mod setsource;
pub mod sources;

pub use detect::{PkgMgr, detect};
pub use setsource::{apply_set_source, detect_and_report};
pub use sources::{PkgSource, read_sources, set_source, source_report};
