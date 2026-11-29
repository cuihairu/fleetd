//! queue: pure decision primitives for the global task queue
//! (FLEETD-QUEUE-001, 2026-11-29). The store layer owns the SQL; this
//! module owns the numbers — timeouts, attempt limits, the preempt tiers
//! — so the state machine stays testable without a database.
//!
//! User mandate behind the design (2026-11-29 三问): ① a global queue
//! must exist (full fleet = submit still succeeds, no more instant
//! failure) ② preemption ③ exclusivity — one claim, atomic, only the
//! claimer marks done.

/// A claim older than this without a heartbeat is a dead seat: the job
/// goes back to queued for automatic re-dispatch (the kode 2h-idle
/// lesson, RELIABILITY R5's execution path).
pub const RECLAIM_TIMEOUT_SECS: i64 = 45 * 60;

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
