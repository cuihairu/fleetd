# BOARD-R4 evidence — same-repo double-run guard (`--force` pass-through)

Taskbook source: todo.md line 15 (registered from the 12-04/05 field
evidence: seep=rillane ran two concurrent orders to one repo over each
other). No separate task file exists for this one — the todo line is the
brief.

## What was built

- `store::ledger::active_task_for_repo(c, repo)` — the newest
  `state='dispatched'` `tasks` row for a repo. Post-BOARD-R3 an open row
  IS an in-flight job (callback / quiet-log reaper / backfill all close
  them now), so `tasks` is the honest per-repo flying signal — no shadow
  list to keep in sync.
- `refuse_if_flying(c, repo, force)` (src/main.rs) — the gate
  `dispatch()` runs right after payload validation, before any host
  contact, so a refusal costs nothing. Message carries the flying id and
  the escapes: 「已有在飞 <job_id> — repo '<repo>' has an open dispatch;
  it closes via the job-done callback or the quiet-log reaper (fleetd job
  backfill sweeps now), --force dispatches anyway」.
- `dispatch()` gained `force: bool`; the `dispatch-file` face parses
  `--force` (usage line updated), the queue-drain caller passes `false` —
  a queue job that hits the gate requeues with the refusal as its reason
  and retries after the flying job closes, which is exactly the waiting
  behavior the queue already has.
- Both routes (machine and legacy) sit behind the gate because it lives
  in `dispatch()` before the route fork (legacy is only reachable as the
  machine route's fallback).

## Tests

- `store`: `active_task_for_repo_names_the_flying_row_only` — empty
  ledger → None; newest open row wins; other repos invisible; closing
  the newest exposes an older open row; all closed → None. 165 passed.
- `fleetd` bin: `refuse_if_flying_blocks_the_second_same_repo_order` —
  in-memory ledger: refusal message contains the flying id and `--force`;
  other repos unaffected; force passes; after `close_task_done` the gate
  reopens by itself. 20 passed.
- Workspace: 30 suites, **865 passed, 0 failed**.

## Live fire (rig: scratch HOME + scratch FLEETD_DB, local host)

Rig config = one local linux host (`workdir=/tmp/b4rig/workspaces`,
`scratch=/tmp/b4rig/scratch`), fresh scratch ledger. Probe task answers
one line (`B4-PROBE ok`), no commits.

1. First dispatch → accepted: `DISPATCH repo=b4repo -> machine=local`,
   `LEDGER id=1796435646-b4repo host=local state=dispatched`.
2. Second dispatch, same repo → **refused, rc=1**:
   `Error: 已有在飞 1796435646-b4repo — repo 'b4repo' has an open
   dispatch; ... --force dispatches anyway`. Census between the two:
   exactly one `b4repo` row — the refusal leaked nothing.
3. Third dispatch with `--force` → gate passed:
   `LEDGER id=1796435667-b4repo` (a second real launch).
4. The probe turns really ran: `/tmp/b4rig/scratch/fleetd-b4repo.log`
   carries `B4-PROBE ok` (plus environment noise from the model
   catalog warning, unrelated).

Rig torn down after (plain `rm -rf` — the rig ran the CLI face only, no
serve daemon, so the pkill hazard never came into play).

## Notes

- The gate follows the ledger, not a timestamp: a stuck-open row keeps
  refusing until it closes (callback / reaper after go-live, backfill on
  demand). `--force` is the operator's documented pass-through, exactly
  as the taskbook names it.
- Queue-drain interplay: a queued same-repo job that hits the gate
  requeues (`dispatch failed: 已有在飞 …`) instead of double-running —
  the seep=rillane failure mode is what this closes.
- `dispatch-file --headless` and the natural-language `dispatch` face
  are NOT behind this gate (different delivery channel / dispatches
  table); the board scoped the guard to the task-file dispatch entry.
