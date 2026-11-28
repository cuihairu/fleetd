# FLEETD-QUEUE-001 acceptance evidence

Date: 2026-11-29
Head at evidence: `5e764db` (binary `fleetd 0.2.0+g5e764db`, built AFTER
commit, deployed via `fleetd.service` restart)
Task: global task queue — submit always succeeds (saturation absorber),
exclusive atomic claim, priority queue-jump, three-tier preemption,
heartbeat-based crash reclaim (the kode 2h-idle lesson), done gated by
GATE-001 semantics.

## Deliverables

- `crates/core/src/queue.rs` — pure decision primitives: reclaim timeout
  (300 s), attempt cap (3), tier-2 wait threshold (120 s), tier-3 priority
  gap (≥4), `job_id` (`j<ts><repo>`), `preempt_decision` (Wait / QueueJump
  / SessionEvict / ProcessKill), 11 unit tests.
- `crates/store/src/queue.rs` — SQL face over the new `task_queue` table:
  `submit` (never fails on the face), `claim_next` (atomic conditional
  UPDATE, rows==1 = ownership), `heartbeat`, `mark_delivered`,
  `requeue_after_failure` + dead letter, `reclaim_stale`,
  `request_done` (ownership + evidence + gate), `review` (pass needs
  evidence), `fail`, `list`, `active_count`; 10 unit tests incl. the
  two-connection claim race.
- Schema v5 (ledger.rs): `task_queue` table + `(status, priority,
  created_at)` index. Named `task_queue`, NOT `jobs` — the pre-existing
  `jobs` table is the cron scheduler's, unrelated semantics.
- CLI `fleetd queue {submit,claim,done,fail,review,heartbeat,list}`.
  Named `queue`, NOT `job` — `fleetd job` already belongs to the cron
  face (`add/list/run/stats`).
- Serve loop: every 5 s — reclaim dead claims, then drain queued jobs by
  priority while dispatcher slots last (sum of `max_concurrent` over
  non-disabled hosts); job-id + how-to-done header injected into the
  dispatched task text; dispatch failure requeues with attempt+1.
- GATE linkage: `queue done` without evidence is refused ("no evidence,
  no done"); undeclared/adversarial acceptance → `review` state →
  orchestrator `queue review <id> pass|fail` (pass requires evidence on
  the job, fail → `failed`); `acceptance: self-check` tasks land done
  directly.

## Acceptance results (live, 2026-11-29 06:0x, real ledger)

| # | check | result |
|---|-------|--------|
| 1 | concurrent claim race: 8 CLI processes, 1 queued job | exactly **1 JOB + 7 NO-JOB**, single owner `racer1` |
| 2 | lost race falls through: 2 processes, 2 queued jobs | one job each, zero double-claim |
| 3 | priority queue jump (tier 1): pri 9 then pri 0 submitted, one claimer | claims pri 0 first, then pri 9 |
| 4 | done without evidence | refused: `Error: no evidence, no done (GATE-001 safe gate)`, exit 1 |
| 5 | done with evidence, acceptance undeclared (adversarial default) | `REVIEW` — never direct done |
| 6 | review pass → done; review fail → failed | both live |
| 7 | done with evidence, `acceptance: self-check` | `DONE (direct_done)` |
| 8 | ownership: done/fail by non-owner | refused (`not the claim owner`) |
| 9 | heartbeat | `HEARTBEAT` ok; wrong seat refused |
| 10 | crash reclaim (live serve): claim held by a dead CLI seat, heartbeat backdated past 300 s | journal: `QUEUE reclaim: j…qreclaim back to queued (heartbeat timeout)` then `QUEUE dispatch: … -> delivered` within one 5 s tick |
| 11 | re-dispatch routing | machine route over SSH: `DISPATCH repo=qreclaim -> machine=dev (running 0/2)`, tasks row `1795903451-qreclaim host=dev state=dispatched`, queue row → `delivered by=serve attempt=1` |
| 12 | tests | workspace 25 test binaries ok (core 110, store 60, incl. 21 new) |
| 13 | tier 2/3 preemption | decision functions + detection live in the tick (PREEMPT log + victim flag); session-Esc / process-kill execution deferred to the tmux-hook integration (below) |

Dead-letter lifecycle observed in the same live session: the delivered
job never receives a heartbeat (its "seat" is a finished CLI process), so
serve reclaimed it at attempt 1→2 and again 2→3 — at the cap the job
dead-letters (`failed`, note `dead letter: heartbeat timeout`) instead of
looping re-dispatches forever.

## Honest deviations

- Tier-1 preemption (queue jump) is the default and fully live. Tier 2
  (session evict + resume) and tier 3 (process kill) are implemented as
  decision + detection: the tick logs `QUEUE preempt(session|kill)` and
  flags the victim when a high-priority job out-waits the threshold at
  full capacity. The actual Esc-injection / kill execution needs the
  tmux-hook face (FLEETD-TMUXHOOK-001 territory) and lands there.
- `fleetd queue done` re-reads the task file at done time for the
  acceptance declaration — the file is the single source of truth, same
  as dispatches; a task that edits its own acceptance line mid-flight
  changes its own gate (same semantics as the dispatch gate).
- CLI is `fleetd queue`, spec text said `fleetd job` — the cron
  scheduler owns that verb in the shipped CLI; collision avoided rather
  than overloading.
- Table is `task_queue`, spec sketch said `jobs` — same collision, cron
  table exists since schema v1.
- The reclaim acceptance simulates the 5-minute gap by backdating
  `heartbeat_at` (the predicate serve evaluates); the constant itself is
  unit-tested. Waiting 5 real minutes adds wall clock, not coverage.
