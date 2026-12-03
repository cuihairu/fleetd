//! queue: pure decision primitives for the global task queue
//! (FLEETD-QUEUE-001, 2026-11-29). The store layer owns the SQL; this
//! module owns the numbers — timeouts, attempt limits, the preempt tiers
//! — so the state machine stays testable without a database.
//!
//! User mandate behind the design (2026-11-29, three questions): ① a global queue
//! must exist (full fleet = submit still succeeds, no more instant
//! failure) ② preemption ③ exclusivity — one claim, atomic, only the
//! claimer marks done.

/// A claim older than this without a heartbeat is a dead seat: the job
/// goes back to queued for automatic re-dispatch (the kode 2h-idle
/// lesson, RELIABILITY R5's execution path). This is the global backstop
/// floor of the two-level reclaim (QUEUE-DOC-DRIFT-001): the seat-ETA
/// sweep reclaims tighter than this when the seat advertised a short eta
/// (2x eta, per its own declaration); the watchdog's 5-min stale mark is
/// announcement only and must stay below this horizon.
pub const RECLAIM_TIMEOUT_SECS: i64 = 45 * 60;

/// A parked `review` verdict older than this requeues with attempt+1
/// (REVIEW-STALE-001): a verdict nobody passed must not strand the job —
/// review rows also block dedup (F1), so a lost review would otherwise
/// freeze its recurring source forever.
pub const REVIEW_STALE_SECS: i64 = 24 * 3600;

/// Re-dispatch attempts before a job dead-letters (manual intervention).
pub const MAX_ATTEMPTS: i64 = 3;

/// Tier-2 (session) preemption waits this long before evicting a lower
/// priority job. Tier-1 queue-jump needs no wait — it is just ordering.
pub const SESSION_PREEMPT_WAIT_SECS: i64 = 120;

/// Tier-3 (process kill) additionally demands this priority gap: killing
/// real work over a 1-step priority nudge is never justified.
pub const PROCESS_PREEMPT_MIN_DIFF: i64 = 4;

/// Job id: `j<unix-seconds><repo>`, per the task spec. Repo is sanitized
/// to a filename-safe tail so ids survive being used as temp file names.
pub fn job_id(ts: i64, repo: &str) -> String {
    let tail: String = repo
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(repo)
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let tail = if tail.is_empty() {
        "task".to_string()
    } else {
        tail
    };
    format!("j{ts}{tail}")
}

/// Priority clamps into 0..=9 (0 highest, 9 lowest; scheduler picks low
/// first). Out-of-range CLI input bends into range instead of erroring.
pub fn clamp_priority(p: i64) -> i64 {
    p.clamp(0, 9)
}

/// True when a claim has gone silent past the reclaim timeout.
pub fn reclaim_due(heartbeat_at: i64, now: i64, timeout_secs: i64) -> bool {
    heartbeat_at > 0 && now - heartbeat_at >= timeout_secs
}

/// After a re-queue increments attempt, is the job dead (no more tries)?
pub fn dead_letter(attempt_after_increment: i64) -> bool {
    attempt_after_increment >= MAX_ATTEMPTS
}

/// Starvation aging (SRCQUEUE-001): the effective ordering priority drops
/// half a level for every full 2h a job has waited, floored to an int.
/// Stored priority never changes — this only feeds claim ordering, where
/// ties fall back to created_at ASC so the older (longer-waiting) job wins.
/// A pri=4 job that has waited 2h therefore orders as 3 and, on the tie,
/// ahead of a freshly submitted pri=3.
pub fn effective_priority(priority: i64, created_at: i64, now: i64) -> i64 {
    let waited_secs = (now - created_at).max(0);
    let two_hour_steps = waited_secs / 7200;
    let aged = priority as f64 - 0.5 * two_hour_steps as f64;
    aged.floor().max(0.0) as i64
}

/// Capability requirements (RES-CAPS-001): a task header line
/// `[requires: android-real, ios-sign]` declares caps the chosen host or
/// device must cover. Empty list = no capability gate (any host matches).
///
/// Parsing conventions follow the job-payload header grammar (gate.rs):
/// the line is trimmed, list markers stripped, the value comma-split
/// (half- and full-width) with whitespace tolerated. The `[requires: …]`
/// bracket form and a bare `requires:` line both parse.
pub fn parse_requires(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw
            .trim()
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim();
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some(inner) = rest.strip_suffix(']') else {
            continue;
        };
        // `[requires: …]` / `[requires：…]` — unknown bracketed headers are
        // ignored (other headers like `[fleetd-job]` are not declarations).
        let Some(value) = inner
            .strip_prefix("requires:")
            .or_else(|| inner.strip_prefix("requires："))
        else {
            continue;
        };
        for piece in value.split([',', '，']) {
            let cap = piece.trim().trim_matches('`');
            if !cap.is_empty() && !out.iter().any(|c: &String| c == cap) {
                out.push(cap.to_string());
            }
        }
        break; // one declaration wins (same last-wins rule as gate headers)
    }
    out
}

/// The repo a task book declares for itself (REPO-BIND-001). Two shapes:
/// the `[fleetd-job] id=… repo=x …` header the flagship injects at
/// dispatch, and a plain `repo: x` line in a hand-written brief. Dispatch
/// cross-checks this declaration against the repo it was given and
/// refuses on mismatch (bidirectional validation: the injected header is
/// the source side, this parse is the verify side) — a book naming one
/// repo while dispatch targets another would run the seat in a foreign
/// checkout. Returns the LAST declaration (same last-wins rule as gate
/// headers); None = the book declares no repo.
pub fn parse_repo_decl(text: &str) -> Option<String> {
    let mut found = None;
    for raw in text.lines() {
        let line = raw
            .trim()
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim();
        // Injected header: tokens of "[fleetd-job] id=… repo=x …".
        if line.starts_with("[fleetd-job]") {
            for tok in line.split_whitespace() {
                if let Some(v) = tok.strip_prefix("repo=") {
                    let v = v.trim_matches('`');
                    if !v.is_empty() {
                        found = Some(v.to_string());
                    }
                }
            }
            continue;
        }
        // Brief line: "repo: x" / "repo：x" / "[repo: x]".
        let open = line.strip_prefix('[').unwrap_or(line);
        let rest = open.strip_suffix(']').unwrap_or(open);
        let Some(value) = rest
            .strip_prefix("repo:")
            .or_else(|| rest.strip_prefix("repo："))
        else {
            continue;
        };
        let value = value.trim().trim_matches('`');
        if !value.is_empty() {
            found = Some(value.to_string());
        }
    }
    found
}

/// Which required caps are missing from an available set (RES-CAPS-001):
/// the gap a dispatch checks before handing a job to a machine. Returns
/// an empty vector when every requirement is covered.
pub fn caps_missing(available: &[String], requires: &[String]) -> Vec<String> {
    let mut missing: Vec<String> = requires
        .iter()
        .filter(|r| !available.iter().any(|a| a == *r))
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

/// Caps stored as a JSON array in the queue/resources `caps`/`requires`
/// columns. A corrupt cell must never crash a dispatch read — it reads as
/// no caps rather than an error (honest absence).
pub fn caps_list_json(list: &[String]) -> String {
    serde_json::to_string(list).unwrap_or_else(|_| "[]".to_string())
}

/// Inverse of [`caps_list_json`]: a valid JSON string array becomes a Vec;
/// anything else (NULL, garbage, `null`) is an empty list.
pub fn list_from_caps_json(cell: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(cell).unwrap_or_default()
}

/// What the dispatcher should do about a waiting high-priority job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreemptAction {
    /// Nothing: the job waits (not full, or no better victim).
    Wait,
    /// Slot ordering alone resolves it (tier 1: queue jump, zero loss).
    QueueJump,
    /// Tier 2: evict the named victim's session for resume later.
    SessionEvict { victim: String },
    /// Tier 3: kill the named victim outright (emergency semantics).
    ProcessKill { victim: String },
}

/// One running job as the preempt decision sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningJob {
    pub id: String,
    pub priority: i64,
    pub preemptible: bool,
}

/// The preempt decision (three tiers, user 2026-11-29):
/// 1. Queue jump (default) — slots free or the newcomer is not actually
///    more urgent than what runs: wait, and normal priority ordering
///    claims it next. Zero loss.
/// 2. Session evict — slots full, the high-priority job waited past the
///    threshold, and some running job outranks it: evict the LOWEST-value
///    runner (highest priority number) for resume.
/// 3. Process kill — like tier 2 but the gap is >= PROCESS_PREEMPT_MIN_DIFF
///    and the victim is preemptible: kill outright.
///
/// `waited_secs` is how long the high-priority job has sat in queue.
pub fn preempt_decision(
    high_priority: i64,
    waited_secs: i64,
    slots_full: bool,
    running: &[RunningJob],
) -> PreemptAction {
    if !slots_full {
        return PreemptAction::QueueJump;
    }
    if waited_secs < SESSION_PREEMPT_WAIT_SECS {
        return PreemptAction::Wait;
    }
    // Victim = the running job least important relative to the waiter.
    let mut victims: Vec<&RunningJob> = running
        .iter()
        .filter(|r| r.priority > high_priority)
        .collect();
    // Least valuable first: biggest priority number wins the cut.
    victims.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.id.cmp(&b.id)));
    let Some(victim) = victims.first() else {
        return PreemptAction::Wait;
    };
    if victim.preemptible && victim.priority - high_priority >= PROCESS_PREEMPT_MIN_DIFF {
        PreemptAction::ProcessKill {
            victim: victim.id.clone(),
        }
    } else {
        PreemptAction::SessionEvict {
            victim: victim.id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_id_shape_and_sanitization() {
        assert_eq!(job_id(1700000000, "kode"), "j1700000000kode");
        // Path components and separators collapse to the bare tail.
        assert_eq!(job_id(1, "a/b/kode"), "j1kode");
        assert_eq!(job_id(1, "a\\b\\kode"), "j1kode");
        // Garbage repo falls back to "task" rather than an empty tail.
        assert_eq!(job_id(1, "///"), "j1task");
        assert_eq!(job_id(1, ""), "j1task");
    }

    #[test]
    fn priority_clamps_into_band() {
        assert_eq!(clamp_priority(0), 0);
        assert_eq!(clamp_priority(5), 5);
        assert_eq!(clamp_priority(9), 9);
        assert_eq!(clamp_priority(-3), 0);
        assert_eq!(clamp_priority(99), 9);
    }

    #[test]
    fn reclaim_respects_timeout_and_zero_sentinel() {
        let now = 1_000_000;
        assert!(reclaim_due(now - 301, now, 300));
        assert!(!reclaim_due(now - 299, now, 300));
        assert_eq!(now - 300, now - 300); // exactly at timeout -> due
        assert!(reclaim_due(now - 300, now, 300));
        // 0 = never heartbeated; treat as fresh, not ancient.
        assert!(!reclaim_due(0, now, 300));
    }

    #[test]
    fn repo_decl_reads_header_and_brief_lines() {
        // Injected flagship header shape.
        let header = "[fleetd-job] id=j123 repo=fleetd (dispatched by flagship serve)\n\
                      [fleetd-job] completion: fleetd queue done j123 <seat>\n\
                      body";
        assert_eq!(parse_repo_decl(header).as_deref(), Some("fleetd"));
        // Hand-written brief shape, list marker and backticks tolerated.
        assert_eq!(
            parse_repo_decl("# t\n- repo: `kode`\nbody").as_deref(),
            Some("kode")
        );
        // Bracketed shape like the requires header.
        assert_eq!(
            parse_repo_decl("[repo: seep]\nbody").as_deref(),
            Some("seep")
        );
        // Full-width colon variant.
        assert_eq!(parse_repo_decl("repo：meshlet").as_deref(), Some("meshlet"));
        // No declaration at all.
        assert_eq!(parse_repo_decl("# t\nacceptance: self-check\n"), None);
        // Unknown bracketed headers are not declarations.
        assert_eq!(
            parse_repo_decl("[requires: cargo]\n[fleetd-job] completion: x"),
            None
        );
        // Last declaration wins.
        assert_eq!(parse_repo_decl("repo: a\nrepo: b").as_deref(), Some("b"));
        // The id= token is not a repo token.
        assert_eq!(
            parse_repo_decl("[fleetd-job] id=j1 repo=x").as_deref(),
            Some("x")
        );
    }

    #[test]
    fn attempts_dead_letter_at_three() {
        assert!(!dead_letter(1));
        assert!(!dead_letter(2));
        assert!(dead_letter(3));
        assert!(dead_letter(4));
    }

    fn run(id: &str, pri: i64, preemptible: bool) -> RunningJob {
        RunningJob {
            id: id.to_string(),
            priority: pri,
            preemptible,
        }
    }

    #[test]
    fn tier1_queue_jump_when_slots_free() {
        let running = vec![run("low", 8, true)];
        assert_eq!(
            preempt_decision(0, 9999, false, &running),
            PreemptAction::QueueJump
        );
        // Empty running list reads as not-full.
        assert_eq!(
            preempt_decision(0, 9999, false, &[]),
            PreemptAction::QueueJump
        );
    }

    #[test]
    fn tier2_needs_wait_threshold() {
        // Gap 8 with preemptible victim crosses into tier 3 once the wait
        // threshold passes; below the threshold nothing happens at all.
        let running = vec![run("low", 8, true)];
        assert_eq!(
            preempt_decision(0, 119, true, &running),
            PreemptAction::Wait
        );
        assert_eq!(
            preempt_decision(0, 120, true, &running),
            PreemptAction::ProcessKill {
                victim: "low".into()
            }
        );
    }

    #[test]
    fn tier2_evicts_least_valuable_runner() {
        // All gaps < 4: session evict, worst runner first (b, pri 9).
        let running = vec![run("a", 4, true), run("b", 5, true), run("c", 4, true)];
        assert_eq!(
            preempt_decision(2, 300, true, &running),
            PreemptAction::SessionEvict { victim: "b".into() }
        );
    }

    #[test]
    fn tier2_skips_equal_or_better_runners() {
        let running = vec![run("peer", 5, true), run("better", 2, true)];
        assert_eq!(
            preempt_decision(5, 300, true, &running),
            PreemptAction::Wait
        );
    }

    #[test]
    fn tier3_requires_gap_and_preemptible() {
        // Gap 5 >= 4 and preemptible -> kill.
        let running = vec![run("low", 8, true)];
        assert_eq!(
            preempt_decision(2, 300, true, &running),
            PreemptAction::ProcessKill {
                victim: "low".into()
            }
        );
        // Gap 3 < 4 -> downgrade to session evict.
        let running = vec![run("low", 5, true)];
        assert_eq!(
            preempt_decision(2, 300, true, &running),
            PreemptAction::SessionEvict {
                victim: "low".into()
            }
        );
        // Big gap but non-preemptible (compile-verify class) -> evict only.
        let running = vec![run("pinned", 9, false)];
        assert_eq!(
            preempt_decision(0, 300, true, &running),
            PreemptAction::SessionEvict {
                victim: "pinned".into()
            }
        );
    }

    #[test]
    fn parse_requires_reads_bracket_header_and_dedupes() {
        let text = "[fleetd-job] id=j1\n\
                    [requires: android-real, ios-sign, android-real]\n";
        assert_eq!(
            parse_requires(text),
            vec!["android-real".to_string(), "ios-sign".to_string()]
        );
        // full-width colon and comma also parse
        assert_eq!(
            parse_requires("[requires：gcc，vcpkg]\n"),
            vec!["gcc".to_string(), "vcpkg".to_string()]
        );
    }

    #[test]
    fn parse_requires_ignores_other_headers_and_empty_values() {
        assert!(parse_requires("[fleetd-job] id=j1\n").is_empty());
        assert!(parse_requires("[requires:]\n").is_empty());
        assert!(parse_requires("requires: no brackets is not the header\n").is_empty());
    }

    #[test]
    fn caps_missing_reports_only_the_gap() {
        let available = vec!["android".into(), "android-emu".into(), "cargo".into()];
        let requires = vec!["android-real".into(), "ios-sign".into(), "cargo".into()];
        assert_eq!(
            caps_missing(&available, &requires),
            vec!["android-real".to_string(), "ios-sign".to_string()]
        );
        // full coverage = no gap
        assert!(caps_missing(&available, &["android".into()]).is_empty());
    }

    #[test]
    fn caps_json_round_trips_and_corrupt_cells_read_empty() {
        let list = vec!["android".into(), "android-real".into()];
        let j = caps_list_json(&list);
        assert_eq!(list_from_caps_json(&j), list);
        assert!(list_from_caps_json("null").is_empty());
        assert!(list_from_caps_json("not json").is_empty());
        assert!(list_from_caps_json("[\"x\"").is_empty()); // truncated
    }

    #[test]
    fn aging_halves_every_two_hours_and_floor_keeps_half_steps_visible() {
        let now = 1_000_000;
        // Fresh job: no aging.
        assert_eq!(effective_priority(4, now, now), 4);
        // Spec acceptance: 2h-waited pri=4 orders at 3 — tied with a fresh
        // pri=3, where created_at ASC then puts the waiter first.
        assert_eq!(effective_priority(4, now - 7200, now), 3);
        // 4h: a full level. 6h: 1.5 levels floor to 2.
        assert_eq!(effective_priority(4, now - 14_400, now), 3);
        assert_eq!(effective_priority(4, now - 21_600, now), 2);
        // Under 2h nothing moves; aging never goes negative.
        assert_eq!(effective_priority(4, now - 7199, now), 4);
        assert_eq!(effective_priority(0, now - 86_400, now), 0);
        // Future timestamp (clock skew) must not create urgency.
        assert_eq!(effective_priority(4, now + 3600, now), 4);
    }
}
