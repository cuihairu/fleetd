//! gate: the adversarial review gate between "agent says done" and "done"
//! (FLEETD-GATE-001, 2026-11-28). A seat reporting completion no longer
//! lands as done directly: the dispatch enters the `review` state and an
//! external checker (orchestrator / review seat) must pass it with evidence.
//!
//! Pure layer — types and the decision function only; the SQLite state
//! transitions live in store::ledger, the CLI/MCP faces in the binary/mcp.

use crate::verdict::Verdict;

/// How a task's completion may be verified. Declared in the task file
/// (`acceptance: <mode>`); anything unreadable or undeclared defaults to
/// adversarial — the safe gate ("no evidence, no done").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Acceptance {
    /// Task text is its own receipt (pure docs / ledger ticks): verdict
    /// Completed lands as done without review.
    SelfCheck,
    /// A checker must review the effect and pass it with evidence (default).
    #[default]
    Adversarial,
    /// Like adversarial, plus the user must verify in person (hard gate for
    /// beacon-island style tasks where only the user can see the effect).
    UserVerify,
}

impl Acceptance {
    pub fn as_str(&self) -> &'static str {
        match self {
            Acceptance::SelfCheck => "self-check",
            Acceptance::Adversarial => "adversarial",
            Acceptance::UserVerify => "user-verify",
        }
    }

    /// Parse one mode token. Strict: unknown names are None so callers fall
    /// back to the default instead of inventing a weaker gate.
    pub fn parse(s: &str) -> Option<Acceptance> {
        match s.trim().to_ascii_lowercase().as_str() {
            "self-check" | "self_check" | "selfcheck" => Some(Acceptance::SelfCheck),
            "adversarial" => Some(Acceptance::Adversarial),
            "user-verify" | "user_verify" | "userverify" => Some(Acceptance::UserVerify),
            _ => None,
        }
    }
}

/// What the gate knows about the dispatched task. Extensible: acceptance is
/// the only field the gate reads today; task files carry more (scope, repos)
/// that later gates may consult.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskSpec {
    pub acceptance: Acceptance,
    /// `verify: <shell command>` declarations (GATE-002) — the mechanical
    /// checks the auto checker runs against the seat's declared head, in
    /// file order. Empty = the dispatch owes a human/LLM checker.
    pub verify: Vec<String>,
    /// `screenshot: <path>` declarations — artifacts the checker must find
    /// on disk next to the verify commands (existence, size, image
    /// signature; the content is for a reviewer with eyes).
    pub screenshots: Vec<String>,
}

impl TaskSpec {
    /// Parse a task file body. Undeclared acceptance stays adversarial.
    pub fn from_task_text(text: &str) -> TaskSpec {
        TaskSpec {
            acceptance: parse_acceptance(text).unwrap_or_default(),
            verify: parse_verify(text),
            screenshots: parse_screenshots(text),
        }
    }

    /// The dispatch declares a mechanical check the auto checker may run:
    /// at least one verify command, and not a mode that reserves the
    /// verdict for the user (user-verify is passed in person, never by a
    /// script).
    pub fn auto_checkable(&self) -> bool {
        !self.verify.is_empty() && self.acceptance != Acceptance::UserVerify
    }
}

/// Scan task text for an `acceptance: <mode>` declaration. Tolerates a
/// markdown list marker and surrounding whitespace; the value is matched
/// case-insensitively. Returns the LAST declaration so a task that widens
/// the gate mid-file wins over an early weaker one.
pub fn parse_acceptance(text: &str) -> Option<Acceptance> {
    let mut found = None;
    for line in text.lines() {
        let t = line.trim().trim_start_matches('-').trim_start_matches('*');
        let t = t.trim();
        if let Some(rest) = t
            .strip_prefix("acceptance:")
            .or_else(|| t.strip_prefix("acceptance："))
        {
            if let Some(a) = Acceptance::parse(rest) {
                found = Some(a);
            }
        }
    }
    found
}

/// Scan task text for an `evidence: <path>` declaration — the artifact the
/// watchdog's acceptance probe checks (same convention as `acceptance:`:
/// last declaration wins, list markers tolerated, backticks stripped).
/// The path is used verbatim; a relative path is resolved against the
/// probe's cwd (declare absolute or repo-relative-from-workspaces).
pub fn parse_evidence(text: &str) -> Option<String> {
    let mut found = None;
    for line in text.lines() {
        let t = line.trim().trim_start_matches('-').trim_start_matches('*');
        let t = t.trim();
        if let Some(rest) = t
            .strip_prefix("evidence:")
            .or_else(|| t.strip_prefix("evidence："))
        {
            let rest = rest.trim().trim_matches('`').trim();
            if !rest.is_empty() {
                found = Some(rest.to_string());
            }
        }
    }
    found
}

/// Every `<key>: <value>` declaration in the text, in file order — the
/// list-shaped counterpart of `parse_acceptance` / `parse_evidence` (those
/// keep one value; a task may declare several checks). Same conventions:
/// list markers, surrounding whitespace and backticks tolerated, the
/// full-width colon accepted, empty values dropped.
fn decl_values(text: &str, key: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        let t = line.trim().trim_start_matches('-').trim_start_matches('*');
        let t = t.trim();
        let prefixed = t
            .strip_prefix(key)
            .or_else(|| t.strip_prefix(key.replace(':', "：").as_str()));
        if let Some(rest) = prefixed {
            let rest = rest.trim().trim_matches('`').trim();
            if !rest.is_empty() {
                found.push(rest.to_string());
            }
        }
    }
    found
}

/// Scan task text for `verify: <shell command>` declarations (GATE-002):
/// the checks the auto checker runs in a scratch checkout of the seat's
/// declared head. Every declaration is kept in order — the dispatch owes
/// all of them green.
pub fn parse_verify(text: &str) -> Vec<String> {
    decl_values(text, "verify:")
}

/// Scan task text for `screenshot: <path>` declarations (GATE-002): the
/// artifacts the auto checker must find on disk (repo-relative paths
/// resolve inside that scratch checkout; absolute paths as written).
pub fn parse_screenshots(text: &str) -> Vec<String> {
    decl_values(text, "screenshot:")
}

/// What the gate decides when a seat reports a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    /// Completion enters the review state; a checker must pass it with
    /// evidence before the dispatch lands as done.
    EnterReview,
    /// Completion lands as done directly (self-check tasks only).
    DirectDone,
    /// Not a completion — existing verdict semantics apply (resume notes,
    /// close with the partial/stalled outcome). Never enters review.
    Reject,
}

impl GateDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            GateDecision::EnterReview => "enter_review",
            GateDecision::DirectDone => "direct_done",
            GateDecision::Reject => "reject",
        }
    }
}

/// The gate itself: verdict × acceptance → state-machine decision.
/// Only Verdict::Completed can move toward done; every other verdict keeps
/// its existing meaning (Reject here = "not the gate's business").
pub fn gate(verdict: Verdict, task: &TaskSpec) -> GateDecision {
    match verdict {
        Verdict::Completed => match task.acceptance {
            Acceptance::SelfCheck => GateDecision::DirectDone,
            Acceptance::Adversarial | Acceptance::UserVerify => GateDecision::EnterReview,
        },
        _ => GateDecision::Reject,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(a: Acceptance) -> TaskSpec {
        TaskSpec {
            acceptance: a,
            ..Default::default()
        }
    }

    // --- gate(): three acceptance tiers × Completed / non-Completed ---

    #[test]
    fn completed_self_check_lands_directly() {
        assert_eq!(
            gate(Verdict::Completed, &spec(Acceptance::SelfCheck)),
            GateDecision::DirectDone
        );
    }

    #[test]
    fn completed_adversarial_enters_review() {
        assert_eq!(
            gate(Verdict::Completed, &spec(Acceptance::Adversarial)),
            GateDecision::EnterReview
        );
    }

    #[test]
    fn completed_user_verify_enters_review() {
        assert_eq!(
            gate(Verdict::Completed, &spec(Acceptance::UserVerify)),
            GateDecision::EnterReview
        );
    }

    #[test]
    fn default_task_is_adversarial() {
        assert_eq!(
            gate(Verdict::Completed, &TaskSpec::default()),
            GateDecision::EnterReview
        );
    }

    #[test]
    fn evidence_declaration_parsed_from_task_text() {
        let t = "evidence: docs/acceptance-evidence/x.md\n";
        assert_eq!(
            parse_evidence(t),
            Some("docs/acceptance-evidence/x.md".into())
        );
        // list marker + backticks + fullwidth colon all tolerated
        assert_eq!(
            parse_evidence("- evidence: `docs/ev/y.md`"),
            Some("docs/ev/y.md".into())
        );
        assert_eq!(
            parse_evidence("evidence：docs/ev/z.md"),
            Some("docs/ev/z.md".into())
        );
        // last declaration wins
        let t2 = "evidence: docs/old.md\nlater: stuff\nevidence: docs/new.md";
        assert_eq!(parse_evidence(t2), Some("docs/new.md".into()));
        // empty value and absent declaration are None
        assert_eq!(parse_evidence("evidence:"), None);
        assert_eq!(parse_evidence("no declaration here"), None);
    }

    #[test]
    fn partial_never_enters_review() {
        for a in [
            Acceptance::SelfCheck,
            Acceptance::Adversarial,
            Acceptance::UserVerify,
        ] {
            assert_eq!(gate(Verdict::Partial, &spec(a)), GateDecision::Reject);
        }
    }

    #[test]
    fn stalled_and_no_progress_reject() {
        assert_eq!(
            gate(Verdict::Stalled, &spec(Acceptance::Adversarial)),
            GateDecision::Reject
        );
        assert_eq!(
            gate(Verdict::NoProgress, &spec(Acceptance::UserVerify)),
            GateDecision::Reject
        );
    }

    #[test]
    fn untracked_rejects() {
        assert_eq!(
            gate(Verdict::Untracked, &spec(Acceptance::SelfCheck)),
            GateDecision::Reject
        );
    }

    // --- acceptance parsing ---

    #[test]
    fn acceptance_declaration_parsed_from_task_text() {
        let t = "# task\n\nacceptance: self-check\n\n- [ ] tick the box";
        assert_eq!(TaskSpec::from_task_text(t), spec(Acceptance::SelfCheck));
    }

    #[test]
    fn acceptance_in_markdown_list_item_parsed() {
        let t = "- acceptance: user-verify\n";
        assert_eq!(TaskSpec::from_task_text(t), spec(Acceptance::UserVerify));
    }

    #[test]
    fn undeclared_or_unknown_acceptance_defaults_adversarial() {
        assert_eq!(
            TaskSpec::from_task_text("# task, no declaration"),
            TaskSpec::default()
        );
        assert_eq!(
            TaskSpec::from_task_text("acceptance: trust-me"),
            spec(Acceptance::Adversarial)
        );
    }

    #[test]
    fn acceptance_parse_normalizes_case_and_aliases() {
        assert_eq!(Acceptance::parse("Self-Check"), Some(Acceptance::SelfCheck));
        assert_eq!(
            Acceptance::parse("  adversarial  "),
            Some(Acceptance::Adversarial)
        );
        assert_eq!(
            Acceptance::parse("user_verify"),
            Some(Acceptance::UserVerify)
        );
        assert_eq!(Acceptance::parse(""), None);
    }

    #[test]
    fn last_declaration_wins() {
        // A task that starts as self-check but hardens later must gate.
        let t = "acceptance: self-check\n...\nacceptance: adversarial";
        assert_eq!(parse_acceptance(t), Some(Acceptance::Adversarial));
    }

    #[test]
    fn full_width_colon_accepted() {
        let t = "acceptance：self-check";
        assert_eq!(parse_acceptance(t), Some(Acceptance::SelfCheck));
    }

    // --- verify / screenshot declarations (GATE-002) ---

    #[test]
    fn verify_declarations_kept_in_order() {
        let t = "# task\nacceptance: adversarial\nverify: cargo test -q\n\
                 - verify: `cargo clippy -- -D warnings`\nverify：bash ci.sh\n";
        assert_eq!(
            parse_verify(t),
            vec![
                "cargo test -q".to_string(),
                "cargo clippy -- -D warnings".to_string(),
                "bash ci.sh".to_string(),
            ]
        );
        // Empty values drop; prose that merely mentions the word does not count.
        assert!(parse_verify("verify:\nverify:   \nplease verify the build\n").is_empty());
        // The plural key is a different declaration.
        assert!(parse_verify("screenshots: docs/a.png").is_empty());
    }

    #[test]
    fn screenshot_declarations_parsed() {
        let t = "screenshot: docs/shots/home.png\n- screenshot: `/tmp/after.jpg`\n";
        assert_eq!(
            parse_screenshots(t),
            vec![
                "docs/shots/home.png".to_string(),
                "/tmp/after.jpg".to_string()
            ]
        );
        assert!(parse_screenshots("no screenshots declared").is_empty());
    }

    #[test]
    fn task_spec_carries_the_declarations() {
        let t = "acceptance: adversarial\nverify: true\nscreenshot: a.png";
        let s = TaskSpec::from_task_text(t);
        assert_eq!(s.verify, vec!["true".to_string()]);
        assert_eq!(s.screenshots, vec!["a.png".to_string()]);
        assert!(s.auto_checkable());
    }

    #[test]
    fn auto_checkable_needs_a_command_and_never_a_user_verify_mode() {
        // Nothing declared: a human/LLM checker owes the review.
        assert!(!TaskSpec::default().auto_checkable());
        // Screenshots alone are existence, not a judgement.
        assert!(!TaskSpec::from_task_text("screenshot: a.png").auto_checkable());
        // user-verify is passed in person; the script must not.
        assert!(
            !TaskSpec::from_task_text("acceptance: user-verify\nverify: true").auto_checkable()
        );
        // An unreadable mode stays adversarial, which the checker may run.
        assert!(TaskSpec::from_task_text("acceptance: trust-me\nverify: true").auto_checkable());
    }
}
