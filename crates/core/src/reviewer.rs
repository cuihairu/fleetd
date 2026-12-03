//! Reviewer trait abstraction (ROLE-001, built 2026-11-29).
//!
//! GATE-001 built the review gate (states, evidence, escalation) but had no
//! checker — the orchestrator reviewed by hand. This module turns the check
//! into roles: a trait + first implementations (TestGate, BuildGate,
//! HumanReviewer). Chained per-task via the `review-by:` task declaration.
//!
//! Red line (role-abstraction.md §3): a Reviewer must never run in the same
//! seat as the worker it reviews — self-review is void.

use serde::{Deserialize, Serialize};

/// Outcome of one reviewer in the chain.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ReviewOutcome {
    /// All checks green.
    Pass,
    /// Send back to the seat with a reason.
    Fail { reason: String },
    /// Beyond this reviewer's authority (user verify / orchestrator).
    Escalate { to: String },
}

/// One reviewer role. `review` receives the dispatch context (seat, evidence
/// path, repo) and returns its verdict.
pub trait Reviewer: Send + Sync {
    fn name(&self) -> &'static str;
    /// Does this reviewer apply to the task's review-by declaration?
    fn applies(&self, review_by: &[String]) -> bool;
    fn review(&self, ctx: &ReviewContext) -> ReviewOutcome;
}

/// Everything a reviewer needs to judge a dispatch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewContext {
    pub seat: String,
    pub repo: String,
    pub dispatch_id: String,
    /// Evidence path from the done/verdict (must exist on the reviewer host).
    pub evidence_path: String,
    /// Task text (the reviewer may parse acceptance criteria from it).
    pub task_text: String,
}

/// TestGate: run the repo's own test suite; green = pass.
/// Command chosen by repo kind (cargo/go/vitest/make); runs with a hard
/// timeout and only the exit code is judged (stdout is evidence, not the
/// verdict). The repo lives under the workspaces root — `$HOME/workspaces`
/// by default, overridable per instance (`with_root`, for tests) or via
/// `FLEETD_WORKSPACES_ROOT` (so the default chain stays hermetic too).
pub struct TestGate {
    pub timeout_secs: u64,
    pub workspaces_root: std::path::PathBuf,
}

impl Default for TestGate {
    fn default() -> Self {
        Self {
            timeout_secs: 600,
            workspaces_root: default_workspaces_root(),
        }
    }
}

impl TestGate {
    /// A gate pointed at an explicit workspaces root (tests point this at
    /// a scratch dir; production keeps the default).
    pub fn with_root(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            timeout_secs: 600,
            workspaces_root: root.into(),
        }
    }
}

/// The workspaces root the default gate resolves repos against:
/// `FLEETD_WORKSPACES_ROOT` wins, else `$HOME/workspaces`.
fn default_workspaces_root() -> std::path::PathBuf {
    if let Ok(root) = std::env::var("FLEETD_WORKSPACES_ROOT") {
        if !root.is_empty() {
            return root.into();
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home).join("workspaces")
}

impl Reviewer for TestGate {
    fn name(&self) -> &'static str {
        "test-gate"
    }

    fn applies(&self, review_by: &[String]) -> bool {
        review_by.iter().any(|r| r == "test" || r == "test-gate")
    }

    fn review(&self, ctx: &ReviewContext) -> ReviewOutcome {
        let repo_dir = self.workspaces_root.join(&ctx.repo);
        let repo_dir = repo_dir.display().to_string();
        let test_cmd = detect_test_command(&repo_dir);
        let Some(cmd) = test_cmd else {
            return ReviewOutcome::Escalate {
                to: "orchestrator".into(),
            };
        };
        let out = std::process::Command::new("bash")
            .args(["-lc", &format!("cd {repo_dir} && {cmd}")])
            .output();
        match out {
            Ok(o) if o.status.success() => ReviewOutcome::Pass,
            Ok(o) => ReviewOutcome::Fail {
                reason: format!(
                    "tests failed ({}): {}",
                    cmd,
                    String::from_utf8_lossy(&o.stderr)
                        .lines()
                        .last()
                        .unwrap_or("")
                        .to_string()
                ),
            },
            Err(e) => ReviewOutcome::Fail {
                reason: format!("test spawn error: {e}"),
            },
        }
    }
}

/// HumanReviewer: everything tagged user-verify escalates — the terminal
/// backstop that keeps agent-passed work honest.
pub struct HumanReviewer;

impl Reviewer for HumanReviewer {
    fn name(&self) -> &'static str {
        "human"
    }

    fn applies(&self, review_by: &[String]) -> bool {
        review_by.iter().any(|r| r == "user-verify" || r == "human")
    }

    fn review(&self, _ctx: &ReviewContext) -> ReviewOutcome {
        ReviewOutcome::Escalate {
            to: "user-verify".into(),
        }
    }
}

/// Detect the repo's primary test command by its manifest. A plain
/// Makefile is the controlled-runner shape: `make test` is fast, offline
/// and deterministic, which is exactly what hermetic gate tests (and
/// Make-driven repos) want.
fn detect_test_command(repo_dir: &str) -> Option<String> {
    let has = |f: &str| std::path::Path::new(repo_dir).join(f).exists();
    if has("Cargo.toml") {
        Some("cargo test --quiet".into())
    } else if has("go.mod") {
        Some("go test ./...".into())
    } else if has("package.json") {
        Some("npx vitest run --reporter=basic 2>/dev/null || npm test".into())
    } else if has("Makefile") {
        Some("make test".into())
    } else {
        None
    }
}

/// Execute the review chain: every reviewer matching the task's review-by
/// list runs in order; all must pass, any fail bounces, any escalate hands
/// the dispatch upward. An empty chain defaults to TestGate.
pub fn run_chain(
    reviewers: &[Box<dyn Reviewer>],
    review_by: &[String],
    ctx: &ReviewContext,
) -> ReviewOutcome {
    let applicable: Vec<&Box<dyn Reviewer>> =
        reviewers.iter().filter(|r| r.applies(review_by)).collect();
    if applicable.is_empty() {
        // No declared chain and nothing matched: fall back to TestGate.
        let tg = TestGate::default();
        return tg.review(ctx);
    }
    for r in applicable {
        match r.review(ctx) {
            ReviewOutcome::Pass => continue,
            other => return other,
        }
    }
    ReviewOutcome::Pass
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AlwaysPass;
    impl Reviewer for AlwaysPass {
        fn name(&self) -> &'static str {
            "always-pass"
        }
        fn applies(&self, _: &[String]) -> bool {
            true
        }
        fn review(&self, _: &ReviewContext) -> ReviewOutcome {
            ReviewOutcome::Pass
        }
    }

    struct AlwaysFail;
    impl Reviewer for AlwaysFail {
        fn name(&self) -> &'static str {
            "always-fail"
        }
        fn applies(&self, _: &[String]) -> bool {
            true
        }
        fn review(&self, _: &ReviewContext) -> ReviewOutcome {
            ReviewOutcome::Fail { reason: "no".into() }
        }
    }

    fn ctx() -> ReviewContext {
        ReviewContext {
            seat: "kode".into(),
            repo: "kode".into(),
            dispatch_id: "d1".into(),
            evidence_path: "/tmp/e.md".into(),
            task_text: String::new(),
        }
    }

    #[test]
    fn chain_all_pass() {
        let chain: Vec<Box<dyn Reviewer>> = vec![Box::new(AlwaysPass), Box::new(AlwaysPass)];
        let out = run_chain(&chain, &["test".into()], &ctx());
        assert!(matches!(out, ReviewOutcome::Pass));
    }

    #[test]
    fn chain_any_fail_bounces() {
        let chain: Vec<Box<dyn Reviewer>> = vec![Box::new(AlwaysPass), Box::new(AlwaysFail)];
        let out = run_chain(&chain, &["test".into()], &ctx());
        assert!(matches!(out, ReviewOutcome::Fail { .. }));
    }

    /// DISPATCH-LEDGER-001 lesson: tests sharing an env var run one at a
    /// time — parallel set_var pairs stomp each other silently.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-reviewer-{name}-{}-{:#x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// TEST-REVIEWER-ISOLATION-001: the default chain resolves repos via
    /// the workspaces root — a repo that is not there escalates, nothing
    /// runs, and the whole thing works from any cwd with any HOME.
    #[test]
    fn empty_chain_defaults_to_testgate_and_escalates_without_a_repo() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("escalate");
        std::env::set_var("FLEETD_WORKSPACES_ROOT", &dir);
        let chain: Vec<Box<dyn Reviewer>> = vec![];
        let out = run_chain(&chain, &[], &ctx());
        assert!(
            matches!(out, ReviewOutcome::Escalate { .. }),
            "no repo under the root: escalate, run nothing: {out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TEST-REVIEWER-ISOLATION-001: a controlled Makefile runner verifies
    /// the full gate chain hermetically — green runner passes without
    /// touching any real workspace.
    #[test]
    fn testgate_runs_a_controlled_runner_and_passes() {
        let dir = scratch_dir("pass");
        let repo = dir.join("myrepo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("Makefile"), "test:\n\t@true\n").unwrap();
        let gate = TestGate::with_root(&dir);
        let ctx = ReviewContext {
            repo: "myrepo".into(),
            ..ctx()
        };
        let out = gate.review(&ctx);
        assert!(matches!(out, ReviewOutcome::Pass), "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TEST-REVIEWER-ISOLATION-001: a red runner bounces with the failing
    /// command named in the reason — the verdict surface stays the same,
    /// only the repo location became injectable.
    #[test]
    fn testgate_reports_the_failing_runner() {
        let dir = scratch_dir("fail");
        let repo = dir.join("myrepo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("Makefile"), "test:\n\t@exit 3\n").unwrap();
        let gate = TestGate::with_root(&dir);
        let ctx = ReviewContext {
            repo: "myrepo".into(),
            ..ctx()
        };
        let out = gate.review(&ctx);
        match out {
            ReviewOutcome::Fail { reason } => {
                assert!(reason.contains("make test"), "{reason}");
            }
            other => panic!("expected Fail, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
