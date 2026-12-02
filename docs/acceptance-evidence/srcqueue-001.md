# SRCQUEUE-001 acceptance evidence

Date: 2026-11-30
Scope: unified priority task queue — four sources, dedup, aging, inline
task briefs, RDB-style snapshot + auto-restore, 24h archive, stats face.
Heads: code in this repo (core/store/scheduler/main), all gates green,
live acceptance fully isolated from production (`FLEETD_DB`/`HOME`
pointed at `/tmp/srcq-live`, /tmp/srcq-kill; production ledger never
written — one stray test row from the deep-recovery refactor was caught
and deleted, row count back to 23 before this session's work).

## Gates

- `cargo test --workspace` — 0 failed (128 bin+267 lib total; new:
  aging primitive 1, queue v7 6, snapshot 5, sources 5, plus m7
  migration covered by the rollback test).
- `cargo build --workspace` ok; binary used for live runs:
  `target/debug/fleetd`.

## Live acceptance (isolated env)

| # | stage | result |
|---|-------|--------|
| 1 | `queue submit` inline brief | `QUEUED id=j1795994396local repo=local priority=1`; sqlite shows `source=user`, `priority=1` (new default), `task_brief` carries the full body |
| 2 | `queue snapshot-tick` | `SNAPSHOT snapshot rows=24 (writes_since=0)`; snapshot db has 24 rows, 24 with briefs |
| 3 | dispatch from brief, original file deleted | `rm task.md` then `queue claim` → full body printed from `task_brief` (file path still shown as source note) |
| 4 | main-db corruption → serve boot restore | smashed task_queue rootpage (rootpage 60 × page_size 4096 offset, 64B 0xDE): pre-read `database disk image is malformed`; boot log: `main task_queue is corrupt … recovering from queue-snapshot.db` / `in-place rebuild failed … renaming the ledger aside` / `recovered 24 queued-row(s)` / `serve: task queue recovered from snapshot`; post: integrity ok, 24 rows, acceptance row back `queued`, `ledger.db.corrupt-<ts>` left as forensic |
| 5 | kill -9 mid-snapshot atomicity (8 rounds) | random 50–900ms kills during forced dumps in a second env: `integrity_check=ok`, 24 rows intact every round (8/8), baseline snapshot never damaged; final clean tick converges snap=main=24 |
| 6 | archive | fresh `done` row → `ARCHIVED 0` (stays in main); backdated `completed_at −90000s` → `ARCHIVED 1`, main 24→23, archive 0→1; `queue list --archive` shows the row with completion time + evidence; `queue stats` → `local user 2026-11-29 DONE 1 FAILED 0` (sums task_queue+task_archive) |
| 7 | `queue sync-ci fleetd` (real gh) | HEAD 21c72fe run is success → `nothing to enqueue` (correct gate); wiring proven (git rev-parse, gh run list, sha match, conclusion gate); red-path priority/dedup covered by unit tests |
| 8 | done-face claim-owner gate | non-owner done on a claimed row refused (`not the claim owner`); after serve reboot the stale claim was reclaimed (queued, owner cleared) — re-claim → done works |

Also incidentally verified: serve boot reclaims stale claims; snapshot
gating fields print (`age`, `writes_since`).

## Environment notes

- gh needed `GH_CONFIG_DIR` pointed at the real config under the
  isolated HOME — env issue, not a code path issue.
- Production serve picks up the new binary + the two registered jobs
  (`queue-snapshot` every 1m, `queue-archive` every 60m) at its next
  6h selfupdate tick; jobs upsert-refresh their exe path on every boot.

## Re-verification 2026-12-03 (redispatch j1795993065fleetd, review-stale re-entry)

Job re-dispatched after sitting in review backlog >24h. Code confirmed intact at
HEAD (eea662d, pushed: `git log origin/main..HEAD` = 0). Fresh machine evidence:

### `cargo test --workspace` — rc=0

- 627 passed / 0 failed across 28 test binaries (all green).
- Flake observed on first run: `agent::tests::launch_pull_turns_an_early_death_into_the_reported_error`
  (ETXTBSY on the fake-claude fixture, parallel-test write/exec race in the
  agent crate — unrelated to SRCQUEUE; reran standalone: passed in 0.03s).
- Task-book test matrix, all ok (log lines):
  - dedup: `queue::tests::submit_inlines_the_body_and_dedup_collapses_in_flight`,
    `queue::tests::concurrent_submit_with_same_dedup_key_lands_one_row`,
    `queue::tests::review_blocks_dedup_until_a_verdict_lands`
  - aging: `queue::tests::aging_moves_a_two_hour_waited_pri4_ahead_of_fresh_pri3`
  - CiSource: `sources::tests::ci_parse_and_priority_rules`,
    `sources::tests::ci_failure_enqueues_via_shared_path_with_job_dedup` (main=2,
    branch=3, 10m rate limit rejects the second enqueue),
    `sources::tests::branch_failure_gets_priority_three`
  - SecuritySource: `sources::tests::security_maps_confidence_and_rejects_unknown_fields`
    (confirmed→pri=0/preemptible=false, suspected→pri=2, unknown field/confidence refused)
  - TodoSource: `sources::tests::todo_recheck_rejects_checked_blocked_or_gone_lines`,
    `sources::tests::todo_gate_lines_reaching_a_claim_lands_skipped_when_stale`
  - compat: `queue::tests::legacy_row_without_brief_falls_back_to_the_file`
  - plus: `submit_always_succeeds_and_clamps_priority`, `success_resolves_inflight_ci_failures`,
    `probe_maps_sync_ci_errors_to_outcomes`, `still_running_drops_after_three_looks`,
    `arm_only_repos_with_ci_workflows_and_debounces`, `sweep_consumes_due_rows_per_outcome`

### Live CLI (scratch env, production ledger untouched)

Env: `HOME=/tmp/srcq-live2/home FLEETD_DB=/tmp/srcq-live2/ledger.db`,
binary `target/debug/fleetd` built from HEAD (debug only — the release slot is
the production flagship binary and was never rebuilt). Full transcript:
`live-output.txt` (same dir when archived with this file).

| # | step | observed |
|---|------|----------|
| 1 | `queue submit … --no-preempt` | `QUEUED … priority=1 preemptible=false` — user default pri now 1 |
| 2 | `ingest-security -` confirmed | `src=security pri=0`, sqlite row: priority=0 preemptible=0 |
| 3 | `ingest-security -` suspected | `src=security pri=2`, row: priority=2 preemptible=1 |
| 4 | identical security event again | returned the SAME id (`…local-2`) — dedup, no second row |
| 5 | `queue list -n 10` | rows print `src=` column: `user` / `security pri=0` / `security pri=2` |
| 6 | `queue list --source security` | only the two security rows |
| 7 | sqlite SELECT of source/kind/dedup_key/priority/preemptible | all columns populated, kind=security-leak/todo-item, dedup_key=repo\|security\|hash40(detail) |
| 8 | `SELECT COUNT(*)` | 3 rows for 4 submissions — dedup collapsed the duplicate |

### Task-book line-by-line vs HEAD

- §1 schema (source/kind/dedup_key + (dedup_key,status) index, idempotent ALTER for
  legacy DBs): `ledger.rs` m7 `add_column_if_missing` — done.
- §2 dedup + aging: `store::queue::submit_with` (BEGIN IMMEDIATE, in-flight states
  incl. review); `core::queue::effective_priority` = `floor(priority − 0.5·⌊wait/2h⌋)` —
  the floor form is the only one that satisfies the spec's own acceptance case
  (wait-2h pri=4 must beat fresh pri=3; ceil would invert it) — done.
- §3 four sources: `sources.rs` todo/ci/security + user default pri=1 — done;
  dispatch-time todo recheck → `mark_skipped` wired in `main.rs` queue_tick.
- §4 integration: `queue list [--source]` / `--archive [--source]` faces done.
- §6 docs: `docs/design/DECISIONS.md` D-11; todo.md line 90 checked.
