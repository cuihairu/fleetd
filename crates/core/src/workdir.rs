//! Seat workdir normalization (FLEETD-WORKDIR-001, 2026-11-29). The fleet
//! norm is one seat per directory: `<home>/workspaces/<seat>` on every
//! machine, local and remote. Dispatch used to launch agents in the
//! workspaces ROOT (the host `workdir`), which is how six seats ended up
//! sharing one cwd and littering it. Every launch site composes the seat
//! dir through here; a host whose workdir is not a workspaces root is a
//! config error and must refuse to launch with a hint — not silently
//! spawn somewhere else.

use anyhow::{Context, Result};

/// Is this directory the workspaces root itself (not some other dir)?
/// Accepts both separators so windows-style roots validate on linux too.
fn is_workspaces_root(dir: &str) -> bool {
    let trimmed = dir.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .map(|last| last == "workspaces")
        .unwrap_or(false)
}

/// The directory a seat must launch in: `<workdir>/<seat>` where workdir
/// is the host's workspaces root. Rejects (with a fix hint) when the host
/// workdir is not a workspaces root, and when the seat name tries to
/// escape the root (separators or `..`).
pub fn seat_dir(workdir: &str, seat: &str) -> Result<String> {
    let seat = seat.trim();
    if seat.is_empty() {
        anyhow::bail!("empty seat name");
    }
    if seat.contains(['/', '\\']) || seat == ".." {
        anyhow::bail!("seat name must be a plain directory name, got '{seat}'");
    }
    if !is_workspaces_root(workdir) {
        anyhow::bail!(
            "host workdir '{workdir}' is not a workspaces root — \
             the norm is <home>/workspaces/<seat>; fix [[hosts]].workdir in fleet.toml"
        );
    }
    let sep = if workdir.contains('\\') { '\\' } else { '/' };
    Ok(format!(
        "{}{}{seat}",
        workdir.trim_end_matches(['/', '\\']),
        sep
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composes_seat_dir_under_workspaces_roots() {
        // the three configured hosts (fleet.toml), each in its own style
        assert_eq!(
            seat_dir("/home/cui/workspaces", "cage").unwrap(),
            "/home/cui/workspaces/cage"
        );
        assert_eq!(
            seat_dir("C:\\Users\\cui\\workspaces", "imac-seat").unwrap(),
            "C:\\Users\\cui\\workspaces\\imac-seat"
        );
        assert_eq!(
            seat_dir("/root/workspaces", "dev-seat").unwrap(),
            "/root/workspaces/dev-seat"
        );
        // a trailing slash on the root must not double it
        assert_eq!(
            seat_dir("/home/cui/workspaces/", "x").unwrap(),
            "/home/cui/workspaces/x"
        );
    }

    #[test]
    fn rejects_non_workspaces_roots_with_hint() {
        for bad in ["/home/cui", "~", "", "C:\\Users\\cui", "/tmp"] {
            let err = seat_dir(bad, "seat").unwrap_err().to_string();
            assert!(err.contains("workspaces root"), "bad={bad} err={err}");
            assert!(err.contains("fleet.toml"), "hint must name the fix");
        }
    }

    #[test]
    fn rejects_seat_names_that_escape_the_root() {
        let err = seat_dir("/home/cui/workspaces", "../escape")
            .unwrap_err()
            .to_string();
        assert!(err.contains("plain directory name"));
        assert!(seat_dir("/home/cui/workspaces", "a/b").is_err());
        assert!(seat_dir("/home/cui/workspaces", "").is_err());
        assert!(seat_dir("/home/cui/workspaces", "  ").is_err());
    }

    #[test]
    fn root_predicate_distinguishes_lookalikes() {
        assert!(is_workspaces_root("/home/cui/workspaces"));
        assert!(is_workspaces_root("C:\\Users\\cui\\workspaces\\"));
        assert!(!is_workspaces_root("/home/cui/workspaces-old"));
        assert!(!is_workspaces_root("/home/cui"));
        // a seat dir is a root only when the seat is literally "workspaces"
        assert!(!is_workspaces_root("/home/cui/workspaces/cage"));
    }
}
