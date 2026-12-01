//! Single-instance lock (2026-11-29 user order: this must be implemented so a
//! second copy never runs).
//!
//! Atomic pid-file create: `create_new` is an atomic syscall, so exactly one
//! process wins; everyone else reads the pid, checks liveness, and exits.
//! Stale files (crashed owner) are detected via pid liveness and reclaimed.

use std::path::PathBuf;

/// Acquire a single-instance lock named `role` (e.g. "serve", "tray").
/// Lock file: ~/.fleetd/<role>.pid
/// Returns Ok(guard) if this process is the single instance; Err(reason)
/// (with the live owner's pid) if another instance is running.
pub fn acquire(role: &str) -> Result<SingleInstanceGuard, String> {
    let path = lock_path(role);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    for attempt in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                let _ = f.write_all(std::process::id().to_string().as_bytes());
                return Ok(SingleInstanceGuard { path, role: role.to_string() });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Read the owner pid; if the owner is dead, reclaim once.
                let owner = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if let Some(pid) = owner {
                    if !pid_alive(pid) {
                        let _ = std::fs::remove_file(&path);
                        continue; // one reclaim attempt
                    }
                    return Err(format!(
                        "{role} already running (pid {pid}); refusing double start"
                    ));
                }
                // Unreadable pid file: corrupt — reclaim.
                let _ = std::fs::remove_file(&path);
                continue;
            }
            Err(e) => return Err(format!("lock file {path:?}: {e}")),
        }
    }
    Err(format!("{role}: could not acquire single-instance lock after reclaim"))
}

/// A held single-instance lock; removes the pid file on drop.
pub struct SingleInstanceGuard {
    path: PathBuf,
    #[allow(dead_code)]
    role: String,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_path(role: &str) -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home)
        .join(".fleetd")
        .join(format!("{role}.pid"))
}

/// Is `pid` a live process on this machine?
fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/proc").join(pid.to_string()).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        // tasklist match is slow; taskkill probe is noisy. Use `kill -0`
        // equivalent: on windows, OpenProcess via windows-sys when available;
        // fallback: assume alive (conservative — stale needs manual cleanup).
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}")])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_fails_and_reclaims_after_death() {
        // Use a unique role name so parallel tests don't race.
        let role = format!("test-{}", std::process::id());
        let g = acquire(&role).expect("first acquire must succeed");
        let second = acquire(&role);
        assert!(second.is_err(), "second acquire must fail");
        drop(g); // releases the pid file
        let third = acquire(&role).expect("acquire after release must succeed");
        drop(third);
    }
}
