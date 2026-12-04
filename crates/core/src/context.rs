//! Seat context binding (FLEETD-CTX-001): one seat owns one repo on one
//! host. The guard makes it impossible for a task addressed to seat A to
//! operate in repo B — the failure that let a fishpond task be pasted into
//! the chirp seat.
//!
//! Rule: a task file may only reference workspaces under its own repo's
//! seat dir. Any `workspaces/<other-repo>` path is a context violation and
//! the submit is refused before it enters the queue.

use rusqlite::{Connection, OptionalExtension};
use std::sync::OnceLock;

/// Seat binding: which repo and host a seat is pinned to.
#[derive(Debug, Clone, PartialEq)]
pub struct SeatBinding {
    pub seat: String,
    pub repo: String,
    pub cwd: String,
}

/// Load a seat's binding from the ledger `seats` row (cwd = absolute seat
/// dir). repo is the last path component of cwd — the seat↔repo binding
/// lives in one place: the seat's cwd.
pub fn binding(c: &Connection, seat: &str) -> anyhow::Result<Option<SeatBinding>> {
    let mut st = c.prepare("SELECT seat, cwd FROM seats WHERE seat = ?1")?;
    let row = st
        .query_row([seat], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?;
    Ok(row.map(|(seat, cwd)| {
        let repo = std::path::Path::new(&cwd)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        SeatBinding { seat, repo, cwd }
    }))
}

/// Workspace path prefixes we recognize (POSIX + Windows).
const PREFIXES: [&str; 2] = [
    "/home/cui/workspaces/",
    "C:\\Users\\cui\\workspaces\\",
];

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'
}

/// Extract the repo token immediately after a workspace prefix.
fn after_prefix(rest: &str) -> Option<String> {
    let end = rest.find(is_name_char).unwrap_or(0);
    let tail = &rest[end..];
    let len = tail.find(|c: char| !is_name_char(c)).unwrap_or(tail.len());
    if len == 0 {
        None
    } else {
        Some(tail[..len].to_string())
    }
}

/// Return the distinct repo names referenced by a task file's workspace
/// paths. Empty = no explicit path (allowed; the task header pins repo).
pub fn referenced_repos(task_text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = task_text.as_bytes();
    for prefix in PREFIXES {
        let pb = prefix.as_bytes();
        if pb.len() > bytes.len() {
            continue;
        }
        for i in 0..=bytes.len() - pb.len() {
            if &bytes[i..i + pb.len()] == pb {
                let rest = &task_text[i + pb.len()..];
                if let Some(name) = after_prefix(rest) {
                    if !out.contains(&name) {
                        out.push(name);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// Guard: refuse a task body that references a repo other than its own.
/// `repo` is the target seat's repo (== seat name in this deployment).
///
/// Split out from `check_context` (QUEUE-EDIT-001) so an in-memory body — the
/// `queue edit --body` flow, which never lands the text on disk — runs the
/// same check instead of skipping it.
pub fn check_context_text(text: &str, repo: &str) -> anyhow::Result<()> {
    let refs = referenced_repos(text);
    let foreign: Vec<&String> = refs.iter().filter(|r| r.as_str() != repo).collect();
    if !foreign.is_empty() {
        anyhow::bail!(
            "context violation: task for repo '{repo}' references other repo workspaces: {} — \
             one seat owns one repo; cross-repo work needs its own seat/queue entry",
            foreign.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    let _ = OnceLock::<u8>::new(); // keep std::sync import honest for future caches
    Ok(())
}

/// Guard: refuse a task file that references a repo other than its own.
/// `repo` is the target seat's repo (== seat name in this deployment).
pub fn check_context(task_file: &str, repo: &str) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(task_file)
        .map_err(|e| anyhow::anyhow!("read task file: {e}"))?;
    check_context_text(&text, repo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_referenced_repos() {
        let t = "cd /home/cui/workspaces/fishpond && ... ; /home/cui/workspaces/fishpond/todo.md";
        assert_eq!(referenced_repos(t), vec!["fishpond"]);
    }

    #[test]
    fn windows_paths_extracted() {
        let t = r"C:\Users\cui\workspaces\wingman\src";
        assert_eq!(referenced_repos(t), vec!["wingman"]);
    }

    #[test]
    fn multiple_repos_detected() {
        let refs = referenced_repos(
            "go /home/cui/workspaces/fishpond then edit /home/cui/workspaces/chirp",
        );
        assert_eq!(refs, vec!["chirp", "fishpond"]);
    }
}
