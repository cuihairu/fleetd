//! fleetd-tray: standalone windows tray indicator binary.
//!
//! Standalone binary (split off 2026-11-27): zero python dependency, no DLL
//! closure baggage, deployment is copying one small exe. The main thread
//! blocks forever while the window thread lives (a returning main = process
//! exit = instant tray death, seen live on cuihaitao 2026-11-27).
//
// GUI subsystem: without this the exe links as a console binary and every
// launch (schtasks ONLOGON included) pops a terminal window on the desktop.
// The tray never reads stdin; the two stdout/eprintln diagnostics are lost in
// a GUI exe, which is fine — tray state is visible on the icon itself.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
fn main() {
    // Single-instance lock (D-12): a second tray must refuse to start —
    // two icons for one fleet confuses the operator. Inlined pid-file lock
    // (tray stays dependency-free; core's singleinstance not linked here).
    if !single_instance("tray") {
        eprintln!("fleetd-tray: already running; refusing double start");
        std::process::exit(75);
    }
    // Bind the StopHandle for the whole process lifetime: dropping it asks
    // the tray to remove its icon and quit (StopHandle::drop), so a plain
    // `tray_lib::spawn();` would kill the tray the instant main moves on.
    let _stop = fleetd_tray_lib::spawn();
    fleetd_tray_lib::wait_forever();
}

/// Atomic pid-file single-instance check. create_new is an atomic syscall:
/// losing the race means another instance owns it. A stale file whose owner
/// pid is dead gets reclaimed once.
#[cfg(target_os = "windows")]
fn single_instance(role: &str) -> bool {
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    let path = std::path::Path::new(&home)
        .join(".fleetd")
        .join(format!("{role}.pid"));
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                let _ = f.write_all(std::process::id().to_string().as_bytes());
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let owner = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if let Some(pid) = owner {
                    let alive = std::process::Command::new("tasklist")
                        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV"])
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
                        .unwrap_or(true);
                    if alive {
                        return false; // genuinely owned by a live process
                    }
                }
                let _ = std::fs::remove_file(&path); // stale — reclaim
            }
            Err(_) => return false,
        }
    }
    false
}

/// Linux desktop face (FLEET-DESKTOP-UI-001 leg 2): the same single-instance
/// contract, a pid file under ~/.fleetd (HOME, not USERPROFILE), liveness
/// checked via /proc — no tasklist on unix. Then the indicator owns the
/// process: run() blocks while the icon lives, and a missing DBus session
/// (headless box) exits honestly instead of hanging.
#[cfg(target_os = "linux")]
fn main() {
    if !single_instance("tray") {
        eprintln!("fleetd-tray: already running; refusing double start");
        std::process::exit(75);
    }
    if let Err(e) = fleetd_tray_lib::indicator::run() {
        eprintln!("fleetd-tray: no desktop session bus ({e})");
        std::process::exit(74);
    }
}

/// Atomic pid-file single-instance check, unix flavor of the Windows one:
/// create_new loses the race honestly; a stale file whose owner pid is dead
/// (no /proc/<pid>) gets reclaimed once.
#[cfg(target_os = "linux")]
fn single_instance(role: &str) -> bool {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let path = std::path::Path::new(&home)
        .join(".fleetd")
        .join(format!("{role}.pid"));
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                let _ = f.write_all(std::process::id().to_string().as_bytes());
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let owner = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if let Some(pid) = owner {
                    if std::path::Path::new("/proc").join(pid.to_string()).exists() {
                        return false; // genuinely owned by a live process
                    }
                }
                let _ = std::fs::remove_file(&path); // stale — reclaim
            }
            Err(_) => return false,
        }
    }
    false
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn main() {
    println!("fleetd-tray: tray surfaces exist for windows and linux");
}
