# SEAT-CHANNEL-STREAM slice 3 — board watch: the SSE seat stream page

Todo line 28 ⑥③ (2026-12-03 user order: 「接了就需要看板能 attach 进去看
状态」): the dashboard can attach to a stream seat — one SSE connection,
transcript tail replay then live follow, zero polling.

Commit: 38ba9db (server SSE face + board `SeatStreamView` + seat-card
click-through).

## Server

- `GET /v1/seats/<seat>/stream` — `text/event-stream`: replays the last
  200 transcript lines, then one `data:` event per new line (800 ms poll),
  an SSE `: ping` comment keeping idle connections honest. Bounded at
  30 minutes per connection (a forgotten tab cannot hold a thread forever);
  EventSource reconnects and replays the tail. Handled **before** the
  request-tuple match — a streaming face never returns `(status, payload)`.
- Seat names pass one strict charset gate ([A-Za-z0-9_-]) before touching
  any path — `%2F`, dots and traversal shapes answer `{"error":"bad seat"}`.
- A seat without a stream channel gets ONE honest line instead of an
  empty stream (`seat X runs on the tmux executor — no stream channel
  (read-only board: attach via tmux)`); the connection then closes, so
  an EventSource does not spin on a seat that will never produce one.
- `new_lines_since(path, &mut offset)` (crates/scheduler/src/seatstream.rs)
  is the pure increment face: byte offsets, complete lines only (a partial
  line waits), lossy at line boundaries only, truncated files re-read from
  the top. Two regression tests cover partial-line and truncation.

## Board

- New `seat` view (`?view=seat&seat=<name>`): EventSource on the stream
  face, terminal-like scrollback (`pre.stream`, auto-scroll, last 800
  lines kept), live/connecting badge, presence badge from the summary
  poll. Seat cards on the tasks and health views click through to it.
- Read-only on purpose: the intervention face stays `fleetd seat send` /
  `seat fire` (the board's footer says so). No write surface was added.
- Build chain per board-bundle lesson: `npm install && npm run build` →
  `cp dist/index.html crates/scheduler/src/dashboard.html` → cargo build.
  The first `npm run build` failed (`vite: not found` — no node_modules)
  and a pipe masked it, copying a stale bundle; caught by grepping the
  served page for the new strings before believing the deploy.

## Live rig (scratch serve :3797, scratch ledger, torn down after)

All legs green (docs/evidence/seat-channel-stream-slice3/live/sse-legs.txt):

- tail burst of a seeded 4-line transcript + `: ping` heartbeats;
- a line appended **while the stream was open** arrived as its own event
  within the poll window (the increment face);
- unknown seat and a real tmux-executor row (kode) each got the honest
  one-line refusal;
- `foo%2Fbar` and `foo.bar` seat names → `bad seat` 404; `../etc` was
  normalized away by curl itself and fell to the generic route 404;
- served board page carries the new view (`grep -a -c` = 2 string hits),
  per the include_str!-bundle verification rule.

## Honest scope notes

- The initial tail replay is the last 200 lines per connect — EventSource
  reconnects replay the tail rather than resuming mid-stream by event id.
- The scratch rig used a hand-seeded channel (the runner's transcript
  format is exactly what slice 1's live turns wrote — same renderer).
