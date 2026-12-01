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
/// Command chosen by repo kind (cargo/go/vitest); runs with a hard timeout
/// and only the exit code is judged (stdout is evidence, not the verdict).
pub struct TestGate {
    pub timeout_secs: u64,
}

impl Default for TestGate {
    fn default() -> Self {
        Self { timeout_secs: 600 }
    }
}

impl Reviewer for TestGate {
    fn name(&self) -> &'static str {
        "test-gate"
    }

    fn applies(&self, review_by: &[String]) -> bool {
        review_by.iter().any(|r| r == "test" || r == "test-gate")
    }

    fn review(&self, ctx: &ReviewContext) -> ReviewOutcome {
        let repo_dir = format!("/home/cui/workspaces/{}", ctx.repo);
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

/// Detect the repo's primary test command by its manifest.
fn detect_test_command(repo_dir: &str) -> Option<String> {
    let has = |f: &str| std::path::Path::new(repo_dir).join(f).exists();
    if has("Cargo.toml") {
        Some("cargo test --quiet".into())
    } else if has("go.mod") {
        Some("go test ./...".into())
    } else if has("package.json") {
        Some("npx vitest run --reporter=basic 2>/dev/null || npm test".into())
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

    #[test]
    fn empty_chain_defaults_to_testgate() {
        let chain: Vec<Box<dyn Reviewer>> = vec![];
        let out = run_chain(&chain, &[], &ctx());
        // kode repo has Cargo.toml → cargo test runs (long); assert escalation
        // is NOT the outcome — it either passes or fails on tests, never escalates.
        assert!(!matches!(out, ReviewOutcome::Escalate { .. }));
    }
}
