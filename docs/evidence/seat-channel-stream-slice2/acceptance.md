# SEAT-CHANNEL-STREAM slice 2 — event-driven seat feed (the AUTO-DISPATCH loop)

Todo line 28, slice 2: the continuation loop. A stream seat's own stop
event with actionable todo feeds the seat back through its channel —
fire → result → feed → resume turn → … → todo exhausted → stop, with
zero tmux writes anywhere.

Commits: 9eda6b6 (feed face + events wiring + `seats.cwd` baseline),
55e5121 (stop event counts the workdir's todo), 26035d7 (prompt rides
stdin, not argv), e2cbe5a (busy feed records the dispatch row).
Suite green throughout; two of these fixes were caught live by this rig.

## Code map

- `crates/scheduler/src/seatstream.rs` — `CONTINUE_PROMPT` (the standing
  continuation order), `feed(c, seat)` (noauto gates → busy→inbox /
  idle→fresh turn), `feed_in` (dir-injected body; the busy path records
  an `auto-feed` dispatch row so the inbox turn's stop event has a
  baseline).
- `crates/scheduler/src/events.rs` — `ingest_and_dispatch`: on
  `Completed && open > blocked`, stream seats feed through their channel;
  tmux seats keep the R5 queue continuation. Same trigger, same todo
  source — delivery is the only difference.
- `crates/store/src/ledger.rs` — `capture_seat_head` reads the seat's
  registered `seats.cwd` first, `/home/cui/workspaces/<seat>` convention
  stays the fallback (scratch/non-convention workspaces used to get no
  baseline → everything read untracked).
- `crates/core/src/presence.rs` — `todo_counts_at(base)`: the stop event
  counts the todo of the workdir the turn actually ran in.

## Design fact that makes the loop work

The runner ingests its own stop event **in-process**. At report time the
state file still reads `running` (the runner marks `exited` after the
report returns), so the feed takes the busy path and lands in the inbox
of the very runner that reported — the turn loop then eats it as the next
resume turn. One feed per completed turn; the turn boundary is the
throttle. When the todo is exhausted (`open=0`), no feed, the inbox is
empty, the loop ends and the runner exits.

## Live rig (scratch ledger, real claude, 3-item todo)

Setup identical in shape to slice 1: `FLEETD_DB=/tmp/feed-home/.fleetd/ledger.db`,
scratch git workspace with a committed 3-line todo (FEED-A/B/C: create a
file, commit, tick, commit), seat `feed-seat` executor=stream,
cwd=/tmp/feed-home/workspaces/feed-seat (bootstrap joins root+name —
passing the full seat path doubles the cwd; caught on the first try).

| leg | proof |
|-----|-------|
| fire | `seat fire feed-seat task-a.md` → runner pid; turn 1 (fresh) did FEED-A: commits `7f73c04`+`593e620`, ticked; stop event `completed` head=593e620 **open=2** (the `todo_counts_at` fix — pre-fix it read 0 and starved the feed) |
| auto-feed | feed took the busy path (runner between turns), recorded dispatch row id2 tag=`auto-feed` baseline=593e620, appended the continuation prompt to the inbox; turn 2 opened `resume=6c4d3982` |
| sustain | turn 2 executed the remaining FEED-B and FEED-C **in one turn** (the continuation order says take the next item immediately — it did, without ending the turn): 4 more commits, todo fully ticked; stop event `completed` open=0 → no feed → loop ends |
| ledger | events: `stop completed` ×2 + `review_pending` ×2 (the acceptance gate sent both dispatches to review — the gate engages on the stream path exactly as on tmux); dispatches: fire row + auto-feed row, both closed |
| power-cycle | `seat send` (sleep 25) → killed mid-turn via `seat stop` (group signal -pid, gate closes) → `seat enable` → `seat send` probe → turn 4 `resume=6c4d3982…` answered `one` from **session memory across the runner death** (2.8 s) |
| tmux | `tmux ls` has no feed-seat session at any point |

## Live-caused fixes (each landed as its own commit with a regression test)

1. **`todo_counts_at`** (55e5121): the stop event read open/blocked from
   the hardcoded `$HOME/workspaces/<seat>` path — 0/0 for a scratch
   workspace, so `open > blocked` was never true and nothing fed. The
   event now counts the workdir the turn ran in.
2. **stdin prompt** (26035d7): the seat's KB sheet (written by the seat
   itself during turn 1) began with a `-` bullet; as an argv element,
   claude's parser rejected the whole turn: `error: unknown option '-
   2026-12-04 feed-rig-a: …'`. Prompts are untrusted text — they ride
   stdin (`claude -p` reads stdin with no positional), never argv.
3. **busy-feed baseline** (e2cbe5a): the busy feed recorded no dispatch
   row, so the inbox turn's stop event had no in-flight row → `untracked`
   → the chain would die after one fed turn with 3+ items. The busy feed
   records the `auto-feed` row (baseline auto-captured from `seats.cwd`).

## Honest deviations

- The e2e ran on a scratch seat carrying the kode scenario shape (dispatch
  → result → presence → auto-feed → next 单, zero tmux). Migrating the
  real production kode seat onto the stream channel is the rollout slice —
  it changes a live seat's channel and waits for the remaining slices
  (dashboard SSE, codex kind, Windows node) plus user sign-off.
- The scratch dispatches landed in `review` (no inline acceptance spec on
  the rig task book) — the adversarial gate engaging on stream turns is
  itself the proof the gate path is shared.
- Presence on stream seats was proven in slice 1 (leg F) and is unchanged
  here; the rig did not spin a second serve.
