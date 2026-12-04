# SEAT-FEED-B1 — acceptance evidence (2026-12-04)

Follow-up order (user, 2026-12-04): drop the remaining plan-A acceptance
path and execute plan B — migrate every remaining tmux seat (falcon /
beacon / croupier) to the stream channel, fix the bootstrap executor
column bug, and verify the feed engine fleet-wide. Task brief:
`/tmp/audit_tasks/fleetd-seat-feed-b1.task`. SEAT-FEED-TMUX-001 (plan A,
eed8a6d + d81263e) merges into this batch; the seatfeed module stays as
the tmux face for any seat that ever runs tmux again, and the migration
makes the stream face the only live one.

## Bootstrap executor column bug — fixed, pinned, proven live

`seat bootstrap <seat> --stream` wrote the seats row with
`INSERT OR IGNORE` — on a seat that already has a row (which is every
seat a migration touches) the insert silently did nothing: bootstrap
printed BOOTSTRAPPED while `seats.executor` stayed `tmux`. The kode
migration hit it first; this batch would have hit it three more times.

Fix: `store::ledger::upsert_seat_executor` — one atomic
`INSERT … ON CONFLICT(seat) DO UPDATE` that flips the executor, refreshes
cwd/updated_at, and leaves operational status alone (a `busy` row stays
`busy`). Unknown executor names are still rejected (closed wire enum).
The tmux bootstrap deliberately keeps create-if-missing — re-running it
over a stream seat must not silently downgrade the executor.

Pinned by `store::tests::stream_bootstrap_upsert_flips_executor_on_an_existing_seat`
(the migration shape: existing `tmux`/`busy`/empty-cwd row → flipped to
`stream`, cwd refreshed, status untouched; fresh seat → idle row; unknown
executor rejected).

Live proof at every migration below: falcon and beacon rows went in with
`executor='tmux', cwd=''` and came out `stream` + full cwd in the same
statement.

## Migration falcon (step 1 — most active)

Pre-state: tmux session idle since 12:06 (batch-1 turn done); its
composer still held a manually pasted, never-submitted batch-1 line —
discarded with the session (the task file itself survives at
`/tmp/audit_tasks/falcon-batch1-ci-p0.task`; nothing running was
interrupted). Queue row j1796348028falcon remains `delivered` — the
dispatcher's acceptance call, untouched.

- 12:21 `fleetd seat stop falcon` → session + procs killed, gate closed
- `fleetd seat enable falcon` → gate cleared
- `fleetd seat bootstrap falcon --stream` → BOOTSTRAPPED, seats row now
  `falcon|idle|stream|/home/cui/workspaces/falcon` (was
  `idle|tmux|''`)
- 12:21 `fleetd seat fire falcon "<falcon-batch2-ddc-pairing.task>"`
  → dispatch **115**, runner pid 337814, turn 1 running
- Stream face verified live in the runner transcript: the turn reads the
  repo, calls Bash and the fleetd MCP tools (`queue_list`,
  `seat_status`), and works DDC-004 (SPAKE2 pairing, studying the RFC
  9382 implementation in syncbond for the pattern).
- stop→feed→resume chain: pending this turn's end (filled below).
- Turn 1 ended at 14:37:21 — verdict **partial** (head at `c5adfe1`,
  tree not clean), so the auto-feed stood down by design; the live
  chain still owes falcon one `Completed`-classified stop. But the
  turn boundary proved the **inbox face** in production: a user
  补充单 (UI-D2D-001 supplement order) sent while the seat was busy
  had queued in the channel's inbox file, and the same runner process
  (pid 337814, session `874a30d9` resumed) claimed it as turn 2 the
  same second turn 1 ended — zero manual intervention, memory intact.
- Turn 2 at batch close (16:35) had run 3 hours on that supplement
  (DDC chain → UI-D2D-001), healthy but uncommitted: `stream.jsonl`
  growing, cache reads advancing, tool calls flowing, tree dirty=27
  the whole time. The migration discipline forbids killing a live
  turn, so it was left alone.
- **Honest status for falcon**: migration + fire + real pushed work
  (49b44af / b16c469 / c5adfe1) verified; the negative branch
  (`partial` stop → no feed) verified; inbox auto-continuation
  verified; its own `Completed`-classified stop→feed→resume chain is
  **still owed** and lands on its own once that turn ends (or on a
  commit-first fire, the recipe that landed it for croupier). The
  fleet-wide acceptance does not rest on it: today's `seat_feed` rows
  show 7 seats fed — beacon ×3, croupier, fleetd-gw, plus the
  tmux-face seats boundless / cockpit / spawn / rillane.

## Migration beacon (step 2 — the gap engineering worked twice)

Beacon was mid-turn (SET-UX-12, fed by the plan-A tmux face at 12:06:55).
Rather than kill working state, `noauto-nudge/beacon` was planted first,
so the plan-A feeder stood down on its own at the turn boundary:

- 12:20:10 beacon stop event: **completed**, head 20bb116, open 13,
  dirty 0 — the fed turn closed its own loop: the 12:06:55 feed's
  auto-feed baseline (dispatch 114) classified this stop Completed, the
  commit is on origin/main (`docs: record island pixel gate pipeline
  restore`), and dispatch 114 passed the adversarial gate on that
  evidence. The plan-A chain is thereby proven end-to-end a second time
  (feed → turn → commit → stop completed → gate).
- 12:20:10 serve journal: `fleetd seat-feed: beacon skipped (noauto)` —
  the gate ordered the feeder out of the way, leaving the migration gap.
- `seat stop beacon` → session + procs killed (only a lingering
  background shell of the ended turn) · `seat enable` ·
  `bootstrap --stream` → seats row now
  `beacon|idle|stream|/home/cui/workspaces/beacon`; noauto flag removed.
- Fired the Daily Build watch ordered by the brief → dispatch **116**,
  runner pid 345859: watch beacon nightly run 47253292869 (windows-x86_64,
  still running at fire time); green → record artifact line; red → pull
  failed-step logs and attribute by evidence, no fix attempt this turn.

### Beacon chain 1 — the serve-context defect, found live and worked around

Turn 1 (dispatch 116) ended no_progress at 12:22:22. Two ingests fired at
once — the runner's own attempt-stamped stop (honest `no_progress`, right
baseline) and the global Stop hook's legacy `session_end` POST (no
attempt → matched the stale in-flight dispatch 107 from hours earlier).
The feed branch took the hook's `Completed` and fired: dispatch **117**
was recorded, `turn.md` written, attempt stamp set — and then the runner
spawn **died silently in the serve context**: no runner process, no
runner.log truncation (spawn never reached it), zero journal trace. The
only copy of the error was the HTTP response body the hook discards
(`curl -sf … >/dev/null 2>&1`).

- Root cause of the spawn death: still open (follow-up ticket; same
  spawn works from the CLI, so it is serve-context-specific).
- Workaround that unblocked the chain: the turn.md was already in place,
  so `setsid nohup fleetd seat stream-run beacon >> runner.log 2>&1 &`
  resumed it — turn 2 (pid 356252) ran dispatch 117 to completion and
  produced commit `3ab6db0` (pushed).
- Visibility fix landed in this batch: `events.rs` now prints
  `EVENTS feed <seat>: <verdict><executed>` to the serve journal
  whenever a feed executes anything — the next silent spawn failure
  leaves a trace.
- The hook double-ingest itself (a stream turn's end producing both an
  attempt-stamped runner stop AND a legacy hook POST that misattributes)
  is documented as a follow-up: the hook should skip seats whose stream
  channel dir exists, or carry the attempt.

### Beacon chain 2 — the runner-side feed face, fully automatic

Turn 2's end proved the *runner-side* feed (the one that matters for
every migrated seat): 12:59:12 stop → `seat_feed` event row (note
`**SET-UX-12 [P1]`) → the feed branch spawned the resume runner itself,
no manual touch. Dispatch **120** carries the inbox order. Turn 3
(pid 362915) is the Daily Build 47253292869 red-attribution turn: the
run concluded **red** (windows-x86_64, ~1h46m), beacon is watching the
failed step with the visual-evidence gate and will attribute by
evidence (its standing order: attribution only, no fix attempt this
turn). Turn 3 still running at batch closure — its own end will be one
more feed datapoint, recorded in the beacon seat's own evidence.

Also live proof of memory continuity across resumes: turn 3 opened on
the red run without re-reading context (`send`/feed resume keeps the
claude session id — `--resume 794b7aff`).

## Migration croupier (step 3)

The brief called croupier the longest-idle seat — stale by fire time: it
was 14m51s into a live turn (DATA-04x analytics work). Same discipline:
`noauto-nudge/croupier` planted, waiting for its natural turn end, then
the same three steps and a fire with
`/tmp/audit_tasks/croupier-data-batch.task` (DATA 族 P1 + PROBE, BLOCKED
units honestly marked).

- 13:30 `seat stop croupier` → pane + procs killed · `seat enable` ·
  `bootstrap --stream` → `croupier|idle|stream|/home/cui/workspaces/croupier`
  (was `tmux` + empty cwd) · noauto flag removed
- 13:30 `seat fire croupier "<croupier-data-batch.task>"` → dispatch
  **119**, turn 1
- Turn 1: 52 minutes of DATA-04x / economy-events contract work (en+zh
  docs, Go analytics facade + tests), commit `bcf7b64b3` landed and
  pushed. Ended **partial** at 13:49:21 — head moved but the tree went
  out with 26 modified files, so the verdict was honestly `partial` and
  the feed correctly stood down (no feed on partial, same rule as the
  plan-A negative branch).
- The 26 dirty files are a real work order, so they went out through the
  fleet channel: queue row `j1796363490croupier` — repo-tagged, and a
  stream seat has no queue poller, so `seat send` handed the seat the
  claim+execute order directly. Turn 2 (pid 611234, same session
  `2f360356`) claimed the row (queue: `claimed by=croupier`) and spent
  20 minutes validating — it found the test sample was passing on stale
  Nov-25 rows and that the whole previously-dispatched batch
  (DATA-034 / PROBE-001 / DEPLOY-002) was already `[x]` on main — but
  ended uncommitted. A `send`-initiated turn carries no
  dispatch/attempt baseline, so its stop honestly reads `untracked` and
  classifies nothing (only fire/auto-feed attempts get verdicts).
- Turn 3 (dispatch **130**, fire): committed the incident date-bomb and
  e2e fixes (`f8839c0ff`), tree went 26 → 1 dirty — ended **partial**
  again at 14:39:08, feed stood down again (by design).
- Turn 4 (dispatch **131**, fire): the finishing order — commit the
  last straggler, `queue done` the claimed row with evidence, stop.
  A clean-tree stop classifies `Completed` and must trigger the
  stream feed → turn 5 auto-resume (filled below).

## tmux residue

kode's old tmux session (seat already `stream` since its own migration)
was killed directly — the seats row was untouched
(`kode|idle|stream`), only the dead pane went. falcon / beacon /
croupier sessions died at their migration `seat stop`s and nothing
resurrected them (guard fix below). Final `tmux ls`: no session for any
seat in the registry — the remaining sessions (apollo, chirp, cockpit,
custos, ferry, fishpond, game-civilization, hello-lua, meshio, persona,
sandtable, soar, spawn + hermes-guard) belong to the tmux roster seats
that are not registered in the seats table at all, outside this
batch's scope.

## Host-side guard fix (tmux-server.service)

The roster self-heal (`/home/cui/.hermes/scripts/tmux-server-guard.sh`,
run by tmux-server.service) resurrected any killed roster pane with a
claude within ~60s — its gate check predated the stream channel, so a
migrated seat would have been handed a second live face (tmux pane +
stream runner) right after migration. kode proved the shape live
(12:20:50, 12:57:54 resurrects).

Patch: the guard now skips any seat whose registry row says
`exec=stream` (one `fleetd seat list` call per loop pass, awk-matched).
Service restarted; verified: stream seats stay dead, non-stream roster
seats (ferry, hello-lua, fishpond, …) still resurrect. Backup of the
pre-change script: `.bak-seat-feed-b1` alongside it.

## Full-fleet feed coverage

Seat registry at batch end — every seat on the stream channel, none on
tmux:

```
BigWorld   idle exec=stream     beacon   idle by=user exec=stream
boundless  idle exec=stream     croupier idle by=user exec=stream
falcon     idle by=user exec=stream      fleetd  idle exec=stream
fleetd-gw  idle exec=stream     kode     idle by=user exec=stream
rillane    idle exec=stream
```

`fleetd seat-feed list` head at the same moment shows the mixed-face
history in one place: beacon's three feeds span the plan-A tmux face
(12:06), the stream turn face (12:29, runner in-process) and the stream
inbox face (12:59).

### A seat nobody migrated in this batch — fleetd-gw, fully automatic

fleetd-gw was already `stream` before this batch, so its chain is the
cleanest single-seat proof of the production feed face: at 14:58:05 the
ledger shows the whole sequence inside one second —

```
14:58:05 stop             completed  4c2b3a8
14:58:05 review_pending   (gate handoff)
14:58:05 seat_feed        inbox SEAT-CHANNEL-STREAM [P1]
14:58:05 session_end      no_progress  (hook legacy POST, ignored)
14:58:06 observational    (the resumed runner heartbeats)
```

`completed` → the feed branch took the `stream` arm, wrote the
continuation order to the channel's inbox and spawned the resume runner
itself; no human hand. Beacon had shown this too (dispatch 120,
12:59:12), and now a seat outside the migration scope has done it
unattended as well.
