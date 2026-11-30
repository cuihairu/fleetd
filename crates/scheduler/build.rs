//! Build script (FLEETD-SELFUPDATE-001): same git-hash stamp as the root
//! crate — each package needs its own build script to see the env var.
use std::process::Command;

fn main() {
    let hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=FLEETD_BUILD_HASH={hash}");
    // Same ref watch as the root build script, but relative to this crate:
    // `.git/HEAD` resolved to crates/scheduler/.git/HEAD, which does not
    // exist — cargo treats a missing watched file as always-dirty, so this
    // crate (and the bin) recompiled on every single build (observed
    // 2026-12-01: two back-to-back release builds = two full recompiles,
    // and every `update local` replaced a binary that had not changed).
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/heads");
}
