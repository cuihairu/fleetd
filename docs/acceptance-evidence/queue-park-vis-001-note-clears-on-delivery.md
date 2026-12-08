# QUEUE-PARK-VIS-001 follow-up: park note must not survive delivery

Follow-up to `f065ef8` ("fix: name stream park reason in queue note").

## Defect

`stream_park_reason` (src/main.rs) now emits three distinct notes so a ledger
read can tell a transient busy deferral apart from a permanent misconfiguration.
But `mark_delivered` never cleared `note`, so a row that was parked, later
claimed, and successfully delivered kept its park reason forever.

Observed 2026-12-08 on the production ledger: 24 rows carry
`waiting: local stream seat unavailable` while sitting in `status='review'`
(delivered and awaiting the gate) — across attempts that had already been
claimed. A ledger read cannot distinguish those from a live park, which is
exactly the ambiguity QUEUE-PARK-VIS-001 was written to remove.

The note column is also the only reader-visible "why is this not progressing"
signal: its single non-test reader is the `queue get` display
(src/main.rs), which prints `note` verbatim.

## Fix

`mark_delivered` is the one transition both delivery paths take (machine/legacy
route and the stream route via `seatstream::fire_queued`), so clearing `note`
there covers both:

    UPDATE task_queue SET status='delivered', claimed_by=?2,
        heartbeat_at=?3, note=NULL
     WHERE id=?1 AND status IN ('claimed','delivered')

Notes are still written by `submit` (triage marker), `release_waiting` (park
reason), `requeue_after_failure`, `reclaim_*`, `review`, `gate_pass` and
`request_done` — all of which describe a state the row is actually in. Only the
delivery transition resolves a park reason, so only that transition clears it.

## Verification

- `cargo check --workspace` → rc=0.
- `cargo test -p store --lib` → **167 passed; 0 failed**.
- New regression test `queue::tests::park_note_does_not_survive_delivery`
  reproduces the observed sequence: submit → claim → `release_waiting` with the
  real park string → assert note present → claim again → `mark_delivered` →
  assert `status='delivered'` and `note IS NULL`.
- Production ledger untouched during the run (scratch `TMPDIR` + `FLEETD_DB`;
  `PRAGMA schema_version` verified 67 → 67 before and after).

## Not deployed

The fix lands on `main`. The running flagship binary is `d2a0f8e`, which predates
even `f065ef8` — see the standing go-live decision (build → `install -m755` →
`systemctl --user restart fleetd` → verify `/proc/<pid>/exe --version`).
