//! Planner trait (ROLE-004, 2026-11-29 user-added role): requirement
//! breakdown — the START of the task lifecycle. Without it the Claimer has
//! no source: user requirements arrive coarse ("give the game an image UI")
//! and must become atomic tasks (acceptance criteria + blocked conditions +
//! review-by) before the queue can carry them.
//!
//! Two implementations:
//! - ManualPlanner: the user/orchestrator supplies the checklist verbatim
//!   (today's default; zero deps).
//! - LlmPlanner: a text model reads repo context + the requirement and
//!   emits atomic tasks (opencode-go gpt-6-luna / glm-5.3 endpoint; key in
//!   magpie providers.json).

use serde::{Deserialize, Serialize};

/// One atomic task produced by a Planner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskItem {
    /// Imperative one-liner (what done looks like, not how).
    pub title: String,
    /// Acceptance criteria — evidence the Reviewer will demand.
    pub acceptance: String,
    /// External conditions that gate this item (empty = actionable now).
    #[serde(default)]
    pub blocked_on: String,
    /// Review chain declaration, e.g. ["test"] or ["user-verify"].
    #[serde(default)]
    pub review_by: Vec<String>,
    /// Execution order hint (lower first); Planner may chain dependencies.
    #[serde(default)]
    pub order: u32,
}

/// What a Planner returns: the broken-down checklist plus an optional
/// human-facing summary of the decomposition strategy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Breakdown {
    pub tasks: Vec<TaskItem>,
    pub strategy: String,
}

pub trait Planner: Send + Sync {
    fn name(&self) -> &'static str;
    fn breakdown(&self, requirement: &str, repo: &str) -> anyhow::Result<Breakdown>;
}

/// ManualPlanner: parse a markdown checklist the user/orchestrator wrote.
/// Lines: `- [ ] title | acceptance: ... | blocked: ... | review-by: test`
pub struct ManualPlanner;

impl Planner for ManualPlanner {
    fn name(&self) -> &'static str {
        "manual"
    }

    fn breakdown(&self, requirement: &str, _repo: &str) -> anyhow::Result<Breakdown> {
        let mut tasks = Vec::new();
        let mut order = 0u32;
        for line in requirement.lines() {
            let t = line.trim();
            if !t.starts_with("- [ ]") {
                continue;
            }
            let body = t.trim_start_matches("- [ ]").trim();
            let mut parts = body.splitn(2, '|');
            let title = parts.next().unwrap_or(body).trim().to_string();
            let mut acceptance = String::new();
            let mut blocked_on = String::new();
            let mut review_by = Vec::new();
            if let Some(rest) = parts.next() {
                for kv in rest.split([';', '|']) {
                    let kv = kv.trim();
                    if let Some(v) = kv.strip_prefix("acceptance:") {
                        acceptance = v.trim().to_string();
                    } else if let Some(v) = kv.strip_prefix("blocked:") {
                        blocked_on = v.trim().to_string();
                    } else if let Some(v) = kv.strip_prefix("review-by:") {
                        review_by = v.split(',').map(|s| s.trim().to_string()).collect();
                    }
                }
            }
            order += 1;
            tasks.push(TaskItem { title, acceptance, blocked_on, review_by, order });
        }
        if tasks.is_empty() {
            anyhow::bail!("no `- [ ]` items found in requirement checklist");
        }
        Ok(Breakdown { tasks, strategy: "manual checklist".into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_planner_parses_checklist() {
        let req = "- [ ] add login UI | acceptance: screenshot shows form | review-by: test\n\
                   - [ ] wire real payments | blocked: merchant credentials";
        let b = ManualPlanner.breakdown(req, "shop").unwrap();
        assert_eq!(b.tasks.len(), 2);
        assert_eq!(b.tasks[0].acceptance, "screenshot shows form");
        assert_eq!(b.tasks[0].review_by, vec!["test"]);
        assert_eq!(b.tasks[1].blocked_on, "merchant credentials");
    }

    #[test]
    fn manual_planner_rejects_non_checklist() {
        assert!(ManualPlanner.breakdown("just prose, no tasks", "x").is_err());
    }
}
