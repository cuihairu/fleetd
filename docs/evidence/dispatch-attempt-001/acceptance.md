# DISPATCH-ATTEMPT-001: results and callbacks bound to their attempt (2026-12-04)

Ticket todo.md line 38. The bug this closes was captured live in
SEAT-CHANNEL-STREAM slice 5: a dead turn's stop event closed the NEXT
dispatch as completed (cross-attribution), and callbacks reported the
seat's newest row regardless of which turn produced the result
(docs/evidence/seat-channel-stream-slice5/, 38-line anomaly record).

## Attempt identity
- `SeatEvent.attempt: Option<i64>` (crates/core/src/verdict.rs) — the
  dispatch row the turn belongs to. Serde default keeps legacy tmux Stop
  hooks (no attempt) on the old newest-in-flight face.
- Channel `attempt` file (one-word, like the `agent` file): written
  whenever a dispatch row is recorded — fire (`spawn_runner`) and the
  auto-feed (`feed_in`). The runner stamps it on every stop event
  (`stop_event(workdir, attempt_of(dir))`).
- `record_dispatch` now returns the row id; the fire receipt carries it
  (`DELIVERED ... (dispatch N dir ...)`).

## Attribution + idempotency
- `ledger::attempt_inflight(seat, id)`: seat-scoped, open-rows-only.
  `ingest` matches on `ev.attempt` when present, else `inflight` (legacy).
  A late stop for a finished (or foreign-seat) attempt finds nothing and
  closes nothing — its event records `untracked`.
- `close_dispatch` guards exactly-once: a second terminal event on the
  same attempt (Stop + SessionEnd, or a replay racing another ingest)
  finds the row closed and records only — the gate runs once.
- Callback payload: attempt-stamped events report `dispatch_by_id(attempt)`
  (their own row); legacy events keep `latest_dispatch`.

## Acceptance (ticket): 同席两次派送,旧 Stop 迟到/重放后新单状态与回调正确,结果只收口一次
- `a_stamped_stop_closes_its_own_attempt_row` — two open rows, stop
  attempt=old → old closed, the other in-flight row untouched.
- `a_late_stop_for_a_closed_attempt_closes_nothing` — replay of a closed
  attempt → verdict untracked, the other row stays open.
- `a_replayed_stop_closes_exactly_once` — same attempt twice → one close,
  exactly one review_pending row (gate ran once).
- `payload_reports_the_attempt_row_not_the_newest` — callback body carries
  the attempt's row id/tag; unstamped keeps the newest-row face.
- `the_runner_reports_its_attempt_on_the_real_path` + 
  `the_stop_event_stamps_the_channel_attempt` — the runner really stamps
  the channel file's id (42/7 fixtures).

## Gates
- cargo test --workspace: 790 passed / 0 failed (6 new).
- i18n gate OK. Commit 94ac224 (rebased over 639b157, pushed).
- Go-live: same as AUTO-DISPATCH-001 — the in-serve attribution activates
  at the flagship's next restart (kode mid-turn at closeout; rides the
  kode production migration decision). Stream runners are new processes
  per turn, so the runner-side stamping is live for any newly spawned
  runner as soon as the CLI face runs it (seat fire / auto-feed via a
  restarted serve; the runner binary is target/release itself).
