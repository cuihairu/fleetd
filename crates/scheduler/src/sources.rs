//! sources: the enqueue adapters that feed the task queue from non-user
//! origins (SRCQUEUE-001, 2026-11-30). One function per source, one
//! dedup key per concrete item — the queue itself (store::queue) stays
//! source-agnostic; this module is where priorities and dedup semantics
//! are decided:
//!
//! | source   | priority | preemptible | kind             |
//! |----------|----------|-------------|------------------|
//! | security | 0 (confirmed) / 2 (suspected) | false / true | event kind |
//! | ci       | 2 (main) / 3 (branch)         | true    | ci-fail    |
//! | todo     | 3                        | true    | todo-item  |
//! | user     | 1 (CLI default)          | true    | —          |
//!
//! Todo items are re-checked at dispatch time (already checked-off or
//! blocked lines land `skipped`, not dispatched).

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use std::path::PathBuf;
use store::queue::{submit_with, SubmitOpts};

/// Dedup salt: first 40 chars of the item text (SRCQUEUE-001 todo rule)
/// hashed to a stable hex tag. `DefaultHasher::new()` has fixed keys, so
/// the tag is stable across processes.
pub fn hash40(text: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let head: String = text.trim().chars().take(40).collect();
    let mut h = DefaultHasher::new();
    head.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn workspaces_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join("workspaces")
}

fn todo_path(repo: &str) -> PathBuf {
    workspaces_dir().join(repo).join("todo.md")
}

// --- TodoSource -------------------------------------------------------

/// A todo line the queue may act on: unchecked and not marked blocked
/// (same predicate the R5 auto-continuation has used since 11-29).
pub fn is_actionable(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("- [ ]")
        && !t.to_lowercase().contains("blocked")
        && !t.contains('⛔')
        && !t.contains("阻塞")
}

/// First actionable line of a todo.md body, verbatim.
pub fn first_actionable(content: &str) -> Option<String> {
    content
        .lines()
        .find(|l| is_actionable(l))
        .map(|l| l.trim().to_string())
}

/// Enqueue the next actionable todo item of a seat's repo. The task body
/// is inlined (no auto-<pid>.md scratch file anymore); the todo.md path
/// stays as the task_file source note. Priority 3, dedup on the item's
/// first-40-chars hash — re-scans never double-queue the same line while
/// a copy is still in flight.
pub fn submit_todo(c: &Connection, repo: &str, item: &str) -> Result<String> {
    let dedup = format!("{repo}|todo|{}", hash40(item));
    let todo = todo_path(repo);
    let brief = format!(
        "继续 {repo} todo.md 的下一项（自动续派,RELIABILITY R5）:\n\n{item}\n"
    );
    submit_with(
        c,
        SubmitOpts {
            task_file: todo.to_string_lossy().as_ref(),
            repo,
            priority: 3,
            preemptible: true,
            source: "todo",
            kind: Some("todo-item"),
            dedup_key: Some(&dedup),
            body: Some(&brief),
            note: None,
        },
    )
}

/// Dispatch-time re-check (SRCQUEUE-001 todo rule): the item must still
/// be present, unchecked and unblocked in the CURRENT todo.md. A deleted
/// or edited todo file counts as stale — never re-dispatch on a guess.
pub fn todo_still_actionable(repo: &str, brief: &str) -> bool {
    todo_still_actionable_in(&workspaces_dir(), repo, brief)
}

fn todo_still_actionable_in(base: &std::path::Path, repo: &str, brief: &str) -> bool {
    let Some(item) = brief.lines().rev().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(base.join(repo).join("todo.md")) else {
        return false;
    };
    content
        .lines()
        .any(|l| l.trim() == item.trim() && is_actionable(l))
}

// --- CiSource ---------------------------------------------------------

/// One `gh run list` entry (the fields sync-ci filters on).
#[derive(Debug, Clone, Deserialize)]
pub struct CiRun {
    #[serde(rename = "databaseId")]
    pub id: u64,
    #[serde(rename = "headSha")]
    pub sha: String,
    #[serde(rename = "headBranch")]
    pub branch: String,
    pub conclusion: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

pub fn parse_runs(json: &str) -> Result<Vec<CiRun>> {
    serde_json::from_str(json).context("parse gh run list JSON")
}

/// First failed job name from `gh run view --json jobs` output.
pub fn first_failed_job(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    v.get("jobs")?
        .as_array()?
        .iter()
        .find(|j| j.get("conclusion").and_then(|c| c.as_str()) == Some("failure"))
        .and_then(|j| j.get("name"))
        .and_then(|n| n.as_str())
        .map(String::from)
}

/// Priority decision for a failed run: main-branch failures are pri 2,
/// branch failures pri 3 (SRCQUEUE-001 CiSource rule). `None` = the run
/// is not a failure (nothing to enqueue).
pub fn ci_priority(branch: &str, conclusion: Option<&str>) -> Option<i64> {
    if conclusion != Some("failure") {
        return None;
    }
    let main = matches!(branch, "main" | "master");
    Some(if main { 2 } else { 3 })
}

const CI_RATE_LIMIT_SECS: i64 = 600;

/// `fleetd queue sync-ci <repo>`: inspect the repo's newest workflow run
/// for its local HEAD sha; a failure lands as a queued ci job (deduped on
/// repo|ci|sha|first-failed-job). Same repo rate-limited to one enqueue
/// per 10 minutes.
pub fn sync_ci(c: &Connection, repo: &str) -> Result<String> {
    use std::process::Command;
    let dir = workspaces_dir().join(repo);
    anyhow::ensure!(dir.is_dir(), "repo dir not found: {}", dir.display());
    // Rate limit: one ci enqueue per repo per 10m (query, not timer).
    let last: Option<i64> = c
        .query_row(
            "SELECT created_at FROM task_queue WHERE source='ci' AND repo=?1
             ORDER BY created_at DESC LIMIT 1",
            [repo],
            |r| r.get(0),
        )
        .optional()?;
    let now = now_secs();
    if let Some(t) = last {
        if now - t < CI_RATE_LIMIT_SECS {
            bail!(
                "ci sync rate limited for {repo} (last enqueue {}s ago, limit {CI_RATE_LIMIT_SECS}s)",
                now - t
            );
        }
    }
    let sha = Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .context("run git rev-parse")?;
    anyhow::ensure!(sha.status.success(), "git rev-parse failed in {}", dir.display());
    let sha = String::from_utf8_lossy(&sha.stdout).trim().to_string();
    let runs = Command::new("gh")
        .args(["run", "list", "--limit", "20", "--json",
               "databaseId,headSha,headBranch,conclusion,name"])
        .current_dir(&dir)
        .output()
        .context("run gh run list")?;
    anyhow::ensure!(runs.status.success(), "gh run list failed: {}",
        String::from_utf8_lossy(&runs.stderr).trim());
    let list = parse_runs(&String::from_utf8_lossy(&runs.stdout))?;
    // Newest run for the local HEAD (gh lists newest-first).
    let Some(run) = list.iter().find(|r| r.sha == sha) else {
        bail!("no workflow run for HEAD {sha} in {repo}");
    };
    let Some(pri) = ci_priority(&run.branch, run.conclusion.as_deref()) else {
        bail!(
            "latest run for HEAD {sha} is {} — nothing to enqueue",
            run.conclusion.as_deref().unwrap_or("pending")
        );
    };
    let job = Command::new("gh")
        .args(["run", "view", &run.id.to_string(), "--json", "jobs"])
        .current_dir(&dir)
        .output()
        .context("run gh run view")?;
    let job_name = if job.status.success() {
        first_failed_job(&String::from_utf8_lossy(&job.stdout))
            .unwrap_or_else(|| "unknown-job".to_string())
    } else {
        "unknown-job".to_string()
    };
    let dedup = format!("{repo}|ci|{sha}|{job_name}");
    let brief = format!(
        "CI failed on {repo}@{} (branch {}, run {} `{}`):\nhead failing job: {job_name}\n\
         Check the run, fix, push; report the run URL as evidence.\n",
        &sha[..sha.len().min(12)],
        run.branch,
        run.id,
        run.name.as_deref().unwrap_or("-"),
    );
    submit_with(
        c,
        SubmitOpts {
            task_file: "inline://ci-fail",
            repo,
            priority: pri,
            preemptible: true,
            source: "ci",
            kind: Some("ci-fail"),
            dedup_key: Some(&dedup),
            body: Some(&brief),
            note: None,
        },
    )
}

// --- SecuritySource ---------------------------------------------------

/// Strict security-event shape (SRCQUEUE-001 SecuritySource rule): any
/// unknown field rejects the whole event — garbage never enters the queue.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecEvent {
    pub kind: String,
    pub confidence: String,
    pub detail: String,
}

/// `fleetd queue ingest-security <file|->`: confirmed → pri 0 and
/// non-preemptible; suspected → pri 2 with a triage note; unknown
/// confidence → refused.
pub fn ingest_security(c: &Connection, repo: &str, text: &str) -> Result<String> {
    let ev: SecEvent = serde_json::from_str(text.trim())
        .context("invalid security event (fields: kind, confidence, detail; unknown fields rejected)")?;
    let (pri, preemptible, note) = match ev.confidence.as_str() {
        "confirmed" => (0, false, None),
        "suspected" => (2, true, Some("suspected: needs triage")),
        other => bail!("unknown confidence '{other}' (want confirmed|suspected)"),
    };
    let dedup = format!("{repo}|security|{}|{}", ev.kind, hash40(&ev.detail));
    let brief = match note {
        Some(n) => format!("[{n}] security event `{}`:\n{}\n", ev.kind, ev.detail),
        None => format!("security event `{}`:\n{}\n", ev.kind, ev.detail),
    };
    submit_with(
        c,
        SubmitOpts {
            task_file: "inline://security",
            repo,
            priority: pri,
            preemptible,
            source: "security",
            kind: Some(&ev.kind),
            dedup_key: Some(&dedup),
            body: Some(&brief),
            note,
        },
    )
}

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// --- tests ------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use store::queue::{claim_next, get_row, list, request_done};

    fn mem_db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA busy_timeout=2000;").unwrap();
        store::ledger::migrate(&c).unwrap();
        c
    }

    #[test]
    fn todo_submit_dedupes_on_line_hash_and_inlines_body() {
        let c = mem_db();
        let item = "- [ ] fix the flange (: high";
        let a = submit_todo(&c, "repo-x", item).unwrap();
        let b = submit_todo(&c, "repo-x", item).unwrap();
        assert_eq!(a, b, "same line twice must dedup to one row");
        let row = get_row(&c, &a).unwrap();
        assert_eq!(row.source, "todo");
        assert_eq!(row.priority, 3);
        assert!(row.task_brief.as_deref().unwrap().contains("fix the flange"));
        assert_eq!(list(&c, None, 10).unwrap().len(), 1);
        // A different line is a different key.
        let other = submit_todo(&c, "repo-x", "- [ ] other item").unwrap();
        assert_ne!(other, a);
    }

    #[test]
    fn todo_recheck_rejects_checked_blocked_or_gone_lines() {
        assert!(is_actionable("- [ ] do it"));
        assert!(!is_actionable("- [x] done it"));
        assert!(!is_actionable("- [ ] do it (blocked: waiting)"));
        assert!(!is_actionable("- [ ] do it ⛔"));
        // The re-check reads the repo's todo.md under an explicit base —
        // no global env mutation (parallel tests).
        let dir = std::env::temp_dir().join(format!("srcq-todo-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("repo-y")).unwrap();
        std::fs::write(dir.join("repo-y").join("todo.md"), "- [ ] live line\n").unwrap();
        let brief = "继续 repo-y todo.md 的下一项（自动续派,RELIABILITY R5）:\n\n- [ ] live line\n";
        assert!(todo_still_actionable_in(&dir, "repo-y", brief));
        // Checked off -> stale.
        std::fs::write(dir.join("repo-y").join("todo.md"), "- [x] live line\n").unwrap();
        assert!(!todo_still_actionable_in(&dir, "repo-y", brief));
        // Gone entirely -> stale.
        std::fs::remove_file(dir.join("repo-y").join("todo.md")).unwrap();
        assert!(!todo_still_actionable_in(&dir, "repo-y", brief));
    }

    #[test]
    fn ci_parse_and_priority_rules() {
        let runs = parse_runs(
            r#"[{"databaseId":7,"headSha":"abc","headBranch":"main","conclusion":"failure","name":"CI"},
                {"databaseId":6,"headSha":"def","headBranch":"feat/x","conclusion":null,"name":"CI"}]"#,
        )
        .unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].id, 7);
        // main red -> 2; branch red -> 3; green -> nothing.
        assert_eq!(ci_priority("main", Some("failure")), Some(2));
        assert_eq!(ci_priority("master", Some("failure")), Some(2));
        assert_eq!(ci_priority("feat/x", Some("failure")), Some(3));
        assert_eq!(ci_priority("main", Some("success")), None);
        assert_eq!(ci_priority("main", None), None);
        let jobs = first_failed_job(
            r#"{"jobs":[{"name":"build","conclusion":"success"},{"name":"test","conclusion":"failure"}]}"#,
        );
        assert_eq!(jobs.as_deref(), Some("test"));
    }

    #[test]
    fn security_maps_confidence_and_rejects_unknown_fields() {
        let c = mem_db();
        let confirmed = ingest_security(
            &c,
            "repo-z",
            r#"{"kind":"security-leak","confidence":"confirmed","detail":"key in repo"}"#,
        )
        .unwrap();
        let row = get_row(&c, &confirmed).unwrap();
        assert_eq!(row.priority, 0);
        assert!(!row.preemptible);
        assert_eq!(row.source, "security");
        assert_eq!(row.kind.as_deref(), Some("security-leak"));
        let suspected = ingest_security(
            &c,
            "repo-z",
            r#"{"kind":"security-leak","confidence":"suspected","detail":"maybe key"}"#,
        )
        .unwrap();
        let row = get_row(&c, &suspected).unwrap();
        assert_eq!(row.priority, 2);
        assert!(row.preemptible);
        assert!(row.note.as_deref().unwrap_or("").contains("suspected"));
        // Unknown fields are refused outright.
        assert!(ingest_security(
            &c,
            "repo-z",
            r#"{"kind":"x","confidence":"confirmed","detail":"d","extra":1}"#,
        )
        .is_err());
        // Unknown confidence is refused.
        assert!(ingest_security(
            &c,
            "repo-z",
            r#"{"kind":"x","confidence":"maybe","detail":"d"}"#,
        )
        .is_err());
    }

    #[test]
    fn todo_gate_lines_reaching_a_claim_lands_skipped_when_stale() {
        // Full lane: submit a todo whose line disappears from todo.md
        // before dispatch -> the dispatcher marks it skipped (the
        // dispatcher-side wiring lives in main.rs queue_tick; the store
        // face is mark_skipped, already covered in queue.rs tests).
        let c = mem_db();
        let id = submit_todo(&c, "repo-w", "- [ ] vanish soon").unwrap();
        claim_next(&c, "serve").unwrap();
        store::queue::mark_skipped(&c, &id, "todo line no longer actionable").unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "skipped");
        assert!(request_done(&c, &id, "serve", "/ev").is_err(),
            "skipped rows are terminal — done must refuse");
    }
}
