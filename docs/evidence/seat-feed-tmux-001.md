# SEAT-FEED-TMUX-001 — acceptance evidence (2026-12-04)

Ticket (todo.md, P1, commit 4ec758b): the events consumer only had a stream
face; a tmux seat's stop event landed in the ledger with no consumer — no
seat_feed row, no continuation — so tmux auto-dispatch has been a total
vacuum since the shell `fleet-idle-watch` watcher retired. Plan A: give the
events consumer a tmux face (stop event kind=stop + presence idle recheck →
paste the standing continuation order through the same channel a human
`seat send` uses; no pane keyword watching). Acceptance: falcon and beacon
each verify one live auto-eat.

## Root cause was two layers, not one

1. **Trigger dead (host, outside the repo).** The global Claude Code Stop
   hook `~/.hermes/scripts/fleet-stop-hook.sh` lost its exec bit in the
   2026-11-27 17:19 hermes→fleetd rewrite (`-rw-rw-r--`). Every fire since
   then died with `/bin/sh: 1: ... Permission denied`, exit code 126 — the
   ledger had **zero stop events from any tmux seat, ever** (kode's three
   stops on 12-04 in the ticket were the stream face; tmux seats posted
   nothing). Found via the seat's own transcript jsonl
   (`~/.claude/projects/<seat-slug>/*.jsonl`, `async_hook_response` records
   the stderr and exit code the hook never surfaces anywhere else).
   Fix: `chmod +x` (mode now `-rwxrwxr-x`; mtime stays 11-27 because chmod
   only touches ctime — check mode, not mtime).
   Mechanical probe after the fix: synthetic payload posted as seat
   `hook-probe` → event row landed at 12:06:17 (verdict untracked, feed
   correctly did not fire — the seat has no fleet workdir). The POST path
   is proven end to end.
2. **Consumer missing (this repo).** `crates/scheduler/src/seatfeed.rs` is
   the new tmux face, wired into `ingest_and_dispatch` beside the stream
   face: executor `tmux` + verdict `Completed` + open > blocked →
   `seatfeed::request(seat)` spawns a detached worker (the hook's curl only
   waits 3 s), which re-checks the gates, records the `auto-feed` dispatch
   row (baseline = seat HEAD, so the fed turn classifies Completed and the
   chain survives past one turn), pastes the continuation order through the
   shared `tmux_paste_buffer` helper, verifies it in the composer, presses
   Enter, and leaves the `seat_feed` trail row naming the pointed unit.

## Live chain 1 — beacon: full auto-eat (natural trigger)

All rows from `~/.fleetd/ledger.db` (read-only), 2026-12-04:

| time | what |
|---|---|
| 11:56:35 | dispatch 111, beacon acceptance spark #1 (baseline 5abf5cb) |
| 12:06:36 | dispatch 113, beacon acceptance spark #2 (baseline 6432027) — first turn's commit 6432027 landed with the hook still dead, so no stop event existed for it |
| 12:06:53 | beacon `stop` event: **completed**, head dde36e2, open 13, dirty 0 (hook armed, post-chmod) |
| 12:06:55 | beacon `seat_feed` event: note `tmux **SET-UX-12 [P1]` |
| 12:06:54 | dispatch 114, tag `auto-feed`, baseline dde36e2 — the fed turn's stop will classify against it |

Serve journal: `fleetd seat-feed: beacon fed (tmux)`. Pane at 12:07 showed
beacon working SET-UX-12. The commit the fed turn was pointed at (dde36e2)
was pushed to origin before the feed. Spark dispatch 113's evidence file
(`docs/evidence/seat-feed-accept-20261204-b.md` in the beacon repo) passed
the adversarial gate. End to end: stop → classify completed → consumer
fires → gates pass → dispatch row → paste → Enter → seat_feed row → next
unit picked up, **2 seconds** after the stop event landed.

## Live chain 2 — falcon: trigger verified, stand-down branch correct

Falcon's batch turn ended at 12:06 PM with the hook already armed:

| time | what |
|---|---|
| 12:06:10 | falcon `stop` event: **partial**, head d343b5f, open 71, dirty 1 — the hook works on falcon too |
| — | no seat_feed row, no `auto-feed` dispatch, no feed journal line |

`partial` (head moved + tree dirty) is by design not feedable: the turn
left uncommitted work behind, and feeding a dirty tree would stack a new
turn on top of it. The consumer read the event, took the stand-down
branch, and touched nothing — the ledger shows the stop and nothing after
it. That verifies on falcon's real machine: hook delivery, verdict
classification, and the consumer's negative branch. The positive branch
(fed on a clean completed stop) is beacon's chain above; falcon's positive
run was still pending at evidence-writing time because a manually pasted
dispatch line sat un-submitted in falcon's composer (not ours to
interrupt) and queue job j1796348028 (repo=falcon, status `delivered`)
owns the seat — the `queue has work` gate holds the feed until the queue
settles, by design (the 2026-11-26 falcon interleaving incident).

## Known ghosts, documented not laundered

Dispatch rows left `active` from the dead-hook era (their turns finished
but no stop event ever arrived to close them): falcon 106/107/109, beacon
111. Newer dispatch rows shadow them for classification, so they are
inert; they are recorded here rather than synthetically closed.

## Follow-up taken from this ticket

Queue rows parked in `delivered` by an owner that never settles them
starve the tmux feed indefinitely (the gate defers, the seat idles, no new
trigger ever arrives). A delivered row whose turn provably ended (a later
stop event exists) could read as settled. Not built here — scope stayed on
the ticket; filed as the follow-up in todo.md.
