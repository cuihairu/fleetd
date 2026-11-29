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
