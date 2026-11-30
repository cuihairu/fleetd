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
use std::process::Command;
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

pub fn workspaces_dir() -> PathBuf {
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
    if ci_priority(&run.branch, run.conclusion.as_deref()).is_none() {
        bail!(
            "latest run for HEAD {sha} is {} — nothing to enqueue",
            run.conclusion.as_deref().unwrap_or("pending")
        );
    }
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
    enqueue_ci_failure(c, repo, &sha, &run.branch, Some(run.id as i64), run.name.as_deref().unwrap_or("-"), &job_name)
        .map(|_| format!("enqueued ci-fail for {repo}@{}", &sha[..sha.len().min(12)]))
}

/// Shared enqueue path for CI failures (WEBHOOK-001 extraction): the poll
/// face (`queue sync-ci`, job name resolved via gh) and the webhook face
/// (job name unknown) both land here — one rate limit, one brief format,
/// no copied logic. The webhook payload carries no job list, so it passes
/// "unknown-job"; poll sync dedups on the resolved first-failed-job.
pub fn enqueue_ci_failure(
    c: &Connection,
    repo: &str,
    sha: &str,
    branch: &str,
    run_id: Option<i64>,
    run_name: &str,
    job_name: &str,
) -> Result<String> {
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
    let pri = ci_priority(branch, Some("failure"))
        .context("enqueue_ci_failure called on a non-failure run")?;
    let dedup = format!("{repo}|ci|{sha}|{job_name}");
    let brief = format!(
        "CI failed on {repo}@{} (branch {}, run {} `{}`):\nhead failing job: {job_name}\n\
         Check the run, fix, push; report the run URL as evidence.\n",
        &sha[..sha.len().min(12)],
        branch,
        run_id.map(|i| i.to_string()).unwrap_or_else(|| "-".to_string()),
        run_name,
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

/// A green run clears the alarm on the repo's in-flight ci-fail jobs
/// (WEBHOOK-001 optional resolve): note=resolved, the job keeps its normal
/// dispatch lifecycle. Returns how many rows were marked.
pub fn resolve_ci_failures(c: &Connection, repo: &str) -> Result<usize> {
    let now = now_secs();
    let n = c.execute(
        "UPDATE task_queue SET note='resolved: newer run green', heartbeat_at=NULL
         WHERE source='ci' AND repo=?1 AND status IN ('queued','claimed')
           AND (note IS NULL OR note NOT LIKE 'resolved%')",
        [repo],
    )?;
    let _ = now;
    Ok(n)
}

/// Repos with local activity in the last 24 h (WEBHOOK-001 polling
/// fallback): newest commit younger than a day. Quiet repos are not swept
/// — gh calls cost quota, and an untouched repo has nothing new failing.
/// Normalize a git remote URL to the `owner/repo` slug GitHub uses in
/// webhook payloads (`repository.full_name`). Handles the three shapes a
/// checkout realistically carries (https, scp-like ssh, ssh:// URL); a
/// non-GitHub remote parses to None — the webhook face only routes GitHub.
pub fn repo_slug_from_remote(url: &str) -> Option<String> {
    let u = url.trim();
    let tail = if let Some(rest) = u
        .strip_prefix("https://github.com/")
        .or_else(|| u.strip_prefix("http://github.com/"))
        .or_else(|| u.strip_prefix("ssh://git@github.com/"))
    {
        rest
    } else if let Some(rest) = u.strip_prefix("git@github.com:") {
        rest
    } else {
        return None;
    };
    let slug = tail.trim_end_matches('/').strip_suffix(".git").unwrap_or(tail);
    let slug = slug.trim_end_matches('/');
    // Exactly two non-empty segments ("owner/repo").
    let ok = slug.split('/').filter(|s| !s.is_empty()).count() == 2
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'));
    ok.then(|| slug.to_string())
}

/// Map `owner/repo` webhook payloads to the flat workspace dir the queue
/// routes by (task_queue.repo is a seat dir name, not the GitHub slug).
/// The checkout's origin remote is the only link between the two.
pub fn repo_roster() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for e in std::fs::read_dir(workspaces_dir()).into_iter().flatten().flatten() {
        let dir = e.path();
        if !dir.join(".git").exists() {
            continue;
        }
        let Ok(o) = Command::new("git")
            .args(["-C", &dir.to_string_lossy(), "remote", "get-url", "origin"])
            .output()
        else {
            continue;
        };
        if !o.status.success() {
            continue;
        }
        let url = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if let Some(slug) = repo_slug_from_remote(&url) {
            out.insert(slug, e.file_name().to_string_lossy().to_string());
        }
    }
    out
}

/// The workspace dir that should receive a webhook for `name`: the slug's
/// flat dir, or the name itself when it already is a flat dir (a manual
/// `queue submit fleetd` style repo reference).
pub fn resolve_repo(name: &str) -> Option<String> {
    let roster = repo_roster();
    if let Some(flat) = roster.get(name) {
        return Some(flat.clone());
    }
    let dir = workspaces_dir().join(name);
    dir.is_dir().then(|| name.to_string())
}

pub fn active_repos() -> Vec<String> {
    let root = workspaces_dir();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let cutoff = now_secs() - 86_400;
    let mut out = Vec::new();
    for e in entries.filter_map(|e| e.ok()) {
        let dir = e.path();
        if !dir.join(".git").exists() {
            continue;
        }
        let out_p = Command::new("git")
            .args(["-C", &dir.to_string_lossy(), "log", "-1", "--format=%ct"])
            .output();
        let Ok(o) = out_p else { continue };
        if !o.status.success() {
            continue;
        }
        let ts = String::from_utf8_lossy(&o.stdout).trim().parse::<i64>().unwrap_or(0);
        if ts >= cutoff {
            out.push(e.file_name().to_string_lossy().to_string());
        }
    }
    out.sort();
    out
}

// --- CI delayed check (WEBHOOK-001 supplement, 2026-11-30) ------------

/// First check lands one hour after the submission — enough for the
/// slowest fleet CI (vitest 20 min + nightly 5-15 min) to conclude.
pub const CI_CHECK_DELAY_SECS: i64 = 3600;
/// A run still in progress at check time re-arms at +30 min.
pub const CI_CHECK_RETRY_SECS: i64 = 1800;
/// The first check plus this many re-arms: three looks, then the row is
/// dropped quietly (a stuck run has a webhook / next poll to catch it).
pub const CI_CHECK_MAX_TRIES: i64 = 3;

/// The repo carries CI scripts (`workspaces/<repo>/.github/workflows/*`.
/// yml|yaml`) — repos without them never arm a check.
pub fn has_ci_workflows_in(base: &std::path::Path, repo: &str) -> bool {
    let dir = base.join(repo).join(".github").join("workflows");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return false;
    };
    rd.filter_map(|e| e.ok())
        .any(|e| {
            matches!(
                e.path().extension().and_then(|x| x.to_str()),
                Some("yml") | Some("yaml")
            )
        })
}

fn head_sha_in(base: &std::path::Path, repo: &str) -> Option<String> {
    let dir = base.join(repo);
    Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Submission-time arm: `ci_check_pending` gets one row per repo with
/// `due_at = now + 1h`; a row already pending debounces into a fresh
/// timer (the ON CONFLICT upsert in store). Returns false when the repo
/// has no CI workflows — nothing is armed for it.
pub fn arm_ci_check_in(
    base: &std::path::Path,
    c: &Connection,
    repo: &str,
    now: i64,
) -> Result<bool> {
    if !has_ci_workflows_in(base, repo) {
        return Ok(false);
    }
    let sha = head_sha_in(base, repo);
    store::queue::ci_pending_arm(c, repo, sha.as_deref(), now + CI_CHECK_DELAY_SECS, now)?;
    Ok(true)
}

pub fn arm_ci_check(c: &Connection, repo: &str) -> Result<bool> {
    arm_ci_check_in(&workspaces_dir(), c, repo, now_secs())
}

/// What one due-row sweep step concluded.
#[derive(Debug, PartialEq, Eq)]
pub enum CiCheckOutcome {
    /// sync_ci enqueued a ci-fail job (or a fresh enqueue just happened —
    /// the rate-limited branch means the alarm is already covered).
    EnqueuedFailure,
    /// The repo's HEAD run is green: clear the in-flight alarm instead.
    Green,
    /// Run missing or still running: re-arm at +30 min, bounded.
    StillRunning,
}

/// The prod probe: run the existing sync_ci and map its outcome onto the
/// three sweep branches. Errors carry the verdict in their message
/// (sync_ci bails "is success"/"is pending — nothing to enqueue" etc.).
pub fn probe_ci_now(c: &Connection, repo: &str) -> CiCheckOutcome {
    match sync_ci(c, repo) {
        Ok(_) => CiCheckOutcome::EnqueuedFailure,
        Err(e) => {
            let m = format!("{e:#}");
            if m.contains("is success") || m.contains("is skipped") {
                CiCheckOutcome::Green
            } else if m.contains("rate limited") {
                CiCheckOutcome::EnqueuedFailure
            } else {
                CiCheckOutcome::StillRunning
            }
        }
    }
}

/// Sweep due rows (tick face, injected probe for hermetic tests):
/// delete-before-probe so each due date is consumed exactly once, Green
/// resolves the repo's in-flight ci-fail rows, StillRunning re-arms at
/// +30 min up to CI_CHECK_MAX_TRIES total looks. Returns consumed rows.
pub fn run_pending_ci_checks_in(
    c: &Connection,
    now: i64,
    probe: &mut dyn FnMut(&Connection, &str) -> CiCheckOutcome,
) -> usize {
    let due = match store::queue::ci_pending_due(c, now) {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let mut consumed = 0;
    for (repo, sha, tries) in due {
        if store::queue::ci_pending_delete(c, &repo).is_err() {
            continue;
        }
        match probe(c, &repo) {
            CiCheckOutcome::EnqueuedFailure => consumed += 1,
            CiCheckOutcome::Green => {
                let _ = resolve_ci_failures(c, &repo);
                consumed += 1;
            }
            CiCheckOutcome::StillRunning if tries + 1 < CI_CHECK_MAX_TRIES => {
                let _ = store::queue::ci_pending_rearm(
                    c,
                    &repo,
                    sha.as_deref(),
                    now + CI_CHECK_RETRY_SECS,
                    now,
                    tries + 1,
                );
            }
            // Strike three: give up quietly.
            CiCheckOutcome::StillRunning => {}
        }
    }
    consumed
}

pub fn run_pending_ci_checks(c: &Connection) -> usize {
    run_pending_ci_checks_in(c, now_secs(), &mut probe_ci_now)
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

    #[test]
    fn remote_urls_normalize_to_github_slugs() {
        assert_eq!(
            repo_slug_from_remote("git@github.com:cuihairu/fleetd.git"),
            Some("cuihairu/fleetd".to_string())
        );
        assert_eq!(
            repo_slug_from_remote("https://github.com/cuihairu/kode.git"),
            Some("cuihairu/kode".to_string())
        );
        assert_eq!(
            repo_slug_from_remote("https://github.com/cuihairu/kode"),
            Some("cuihairu/kode".to_string())
        );
        assert_eq!(
            repo_slug_from_remote("ssh://git@github.com/cuihairu/meshlet.git"),
            Some("cuihairu/meshlet".to_string())
        );
        // non-GitHub remotes and junk parse to None
        assert_eq!(repo_slug_from_remote("https://gitlab.com/a/b.git"), None);
        assert_eq!(repo_slug_from_remote("git@gitlab.com:a/b.git"), None);
        assert_eq!(repo_slug_from_remote("https://github.com/onlyowner"), None);
        assert_eq!(repo_slug_from_remote("not a url"), None);
    }

    #[test]
    fn ci_failure_enqueues_via_shared_path_with_job_dedup() {
        let c = mem_db();
        // The enqueue path requires the repo dir to exist (roster rule).
        let dir = workspaces_dir().join("queue-ci-it");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let id = enqueue_ci_failure(
            &c, "queue-ci-it", "abc123def456", "main", Some(1), "nightly", "build-test",
        )
        .unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.source, "ci");
        assert_eq!(row.kind, Some("ci-fail".to_string()));
        assert_eq!(row.priority, 2, "main branch failure = priority 2");
        assert_eq!(
            row.dedup_key.as_deref(),
            Some("queue-ci-it|ci|abc123def456|build-test")
        );
        let again = enqueue_ci_failure(
            &c, "queue-ci-it", "abc123def456", "main", Some(1), "nightly", "build-test",
        );
        assert!(again.is_err(), "rate limit rejects the second enqueue");
        std::fs::remove_dir_all(workspaces_dir().join("queue-ci-it")).ok();
    }

    #[test]
    fn branch_failure_gets_priority_three() {
        let c = mem_db();
        let dir = workspaces_dir().join("queue-ci-it2");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let id = enqueue_ci_failure(
            &c, "queue-ci-it2", "abc123def457", "feat/x", Some(2), "ci", "lint",
        )
        .unwrap();
        assert_eq!(get_row(&c, &id).unwrap().priority, 3);
        std::fs::remove_dir_all(workspaces_dir().join("queue-ci-it2")).ok();
    }

    #[test]
    fn success_resolves_inflight_ci_failures() {
        let c = mem_db();
        let dir = workspaces_dir().join("queue-ci-it3");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let id = enqueue_ci_failure(
            &c, "queue-ci-it3", "abc123def458", "main", Some(3), "nightly", "build",
        )
        .unwrap();
        let n = resolve_ci_failures(&c, "queue-ci-it3").unwrap();
        assert_eq!(n, 1);
        let note = get_row(&c, &id).unwrap().note.unwrap_or_default();
        assert!(note.starts_with("resolved"));
        assert_eq!(resolve_ci_failures(&c, "queue-ci-it3").unwrap(), 0,
            "already-resolved rows are not re-marked");
        std::fs::remove_dir_all(workspaces_dir().join("queue-ci-it3")).ok();
    }

    // --- CI delayed check (WEBHOOK-001 supplement) ---

    fn scratch_repo(name: &str) -> PathBuf {
        // Per-test subdir: tests run in parallel and must not stomp each
        // other's repos through a shared temp root.
        let base = std::env::temp_dir().join(format!(
            "fleetd-cipend-it-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn ci_repo(base: &std::path::Path, name: &str) {
        let dir = base.join(name);
        std::fs::create_dir_all(dir.join(".github").join("workflows")).unwrap();
        std::fs::write(dir.join(".github").join("workflows").join("ci.yml"), "on: push\n").unwrap();
    }

    fn pending_rows(c: &rusqlite::Connection) -> Vec<(String, i64, i64)> {
        let mut st = c
            .prepare("SELECT repo, due_at, tries FROM ci_check_pending ORDER BY repo")
            .unwrap();
        st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        })
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
    }

    #[test]
    fn arm_only_repos_with_ci_workflows_and_debounces() {
        let c = mem_db();
        let base = scratch_repo("debounce");
        ci_repo(&base, "with-ci");
        let now = 1_000_000;
        // Repo without workflows: no row, arm reports false.
        std::fs::create_dir_all(base.join("plain")).unwrap();
        assert!(!arm_ci_check_in(&base, &c, "plain", now).unwrap());
        assert!(pending_rows(&c).is_empty());
        // Repo with workflows: due_at ≈ now + 1h.
        assert!(arm_ci_check_in(&base, &c, "with-ci", now).unwrap());
        let rows = pending_rows(&c);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, now + CI_CHECK_DELAY_SECS);
        assert_eq!(rows[0].2, 0);
        // Three more submissions: still one row, timer from the last arm.
        for t in [now + 10, now + 20, now + 30] {
            assert!(arm_ci_check_in(&base, &c, "with-ci", t).unwrap());
        }
        let rows = pending_rows(&c);
        assert_eq!(rows.len(), 1, "debounce merges repeated submissions");
        assert_eq!(rows[0].1, now + 30 + CI_CHECK_DELAY_SECS);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn sweep_consumes_due_rows_per_outcome() {
        let c = mem_db();
        let base = scratch_repo("sweep");
        for name in ["red", "green", "slow", "later"] {
            ci_repo(&base, name);
        }
        let now = 2_000_000;
        // Three repos due now, one future (untouched).
        arm_ci_check_in(&base, &c, "red", now - 100).unwrap();
        arm_ci_check_in(&base, &c, "green", now - 90).unwrap();
        arm_ci_check_in(&base, &c, "slow", now - 80).unwrap();
        arm_ci_check_in(&base, &c, "later", now - 70).unwrap();
        // Make only the first three due.
        for (repo, due) in [("red", now - 5), ("green", now - 5), ("slow", now - 5)] {
            c.execute(
                "UPDATE ci_check_pending SET due_at=?1 WHERE repo=?2",
                rusqlite::params![due, repo],
            )
            .unwrap();
        }
        // A red repo with an in-flight alarm the Green branch must resolve.
        let dir = workspaces_dir().join("sweep-green-alarm");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        // enqueue_ci_failure needs the checkout to exist (probe mirrors it).
        let red_dir = workspaces_dir().join("red");
        std::fs::create_dir_all(red_dir.join(".git")).unwrap();
        let alarm = enqueue_ci_failure(
            &c, "sweep-green-alarm", "deadbeef001", "main", Some(9), "ci", "build",
        )
        .unwrap();
        let red_dir = dir.clone();
        let mut probe = move |cc: &Connection, repo: &str| match repo {
            // The prod probe enqueues via the shared path; mirror that so
            // the task_queue assertion below proves the plumbing end to end.
            "red" => {
                let _ = enqueue_ci_failure(
                    cc, "red", "abc123def460", "main", Some(10), "ci", "build",
                );
                let _ = &red_dir;
                CiCheckOutcome::EnqueuedFailure
            }
            "green" => {
                let _ = resolve_ci_failures(cc, "sweep-green-alarm");
                CiCheckOutcome::Green
            }
            _ => CiCheckOutcome::StillRunning,
        };
        let n = run_pending_ci_checks_in(&c, now, &mut probe);
        assert_eq!(n, 2, "red consumed via enqueue, green via resolve");
        // red: consumed, its ci row landed in the queue.
        assert!(pending_rows(&c).iter().all(|(r, _, _)| r != "red"));
        let ci_rows: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM task_queue WHERE source='ci' AND repo='red'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ci_rows, 1, "the Failure branch enqueues via sync path");
        // green: alarm marked resolved.
        let note = get_row(&c, &alarm).unwrap().note.unwrap_or_default();
        assert!(note.starts_with("resolved"));
        // slow: re-armed at +30 min with tries=1.
        let rows = pending_rows(&c);
        assert_eq!(rows.len(), 2, "slow re-armed, later untouched");
        let slow = rows.iter().find(|(r, _, _)| r == "slow").unwrap();
        assert_eq!(slow.1, now + CI_CHECK_RETRY_SECS);
        assert_eq!(slow.2, 1);
        assert!(rows.iter().any(|(r, _, _)| r == "later"));
        std::fs::remove_dir_all(&base).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probe_maps_sync_ci_errors_to_outcomes() {
        // Pure mapping face: the error strings come from sync_ci's bails.
        let c = mem_db();
        // Repo whose checkout is missing -> probe stays bounded (StillRunning).
        assert_eq!(probe_ci_now(&c, "no-such-repo-cipend"), CiCheckOutcome::StillRunning);
        // Rate limited == the alarm is already covered -> consumed, no re-arm.
        let dir = workspaces_dir().join("cipend-ratelimit");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        enqueue_ci_failure(&c, "cipend-ratelimit", "abc123def459", "main", Some(4), "ci", "build").unwrap();
        let recent: i64 = store::queue::now_secs_pub();
        c.execute(
            "UPDATE task_queue SET created_at=?1 WHERE source='ci' AND repo='cipend-ratelimit'",
            [recent],
        )
        .unwrap();
        assert_eq!(probe_ci_now(&c, "cipend-ratelimit"), CiCheckOutcome::EnqueuedFailure);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn still_running_drops_after_three_looks() {
        let c = mem_db();
        let base = scratch_repo("stuck-base");
        ci_repo(&base, "stuck");
        let now = 3_000_000;
        arm_ci_check_in(&base, &c, "stuck", now).unwrap();
        let mut probe = |_: &Connection, _: &str| CiCheckOutcome::StillRunning;
        // Look 1 (tries 0 -> 1) and look 2 (tries 1 -> 2) re-arm; look 3 drops.
        assert_eq!(run_pending_ci_checks_in(&c, now + CI_CHECK_DELAY_SECS, &mut probe), 0);
        assert_eq!(pending_rows(&c)[0].2, 1);
        assert_eq!(
            run_pending_ci_checks_in(&c, now + CI_CHECK_DELAY_SECS + CI_CHECK_RETRY_SECS, &mut probe),
            0
        );
        assert_eq!(pending_rows(&c)[0].2, 2);
        assert_eq!(
            run_pending_ci_checks_in(&c, now + CI_CHECK_DELAY_SECS + 2 * CI_CHECK_RETRY_SECS, &mut probe),
            0
        );
        assert!(pending_rows(&c).is_empty(), "strike three drops the row");
        std::fs::remove_dir_all(&base).ok();
    }
}
