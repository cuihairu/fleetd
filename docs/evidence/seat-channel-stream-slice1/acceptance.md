# SEAT-CHANNEL-STREAM slice 1 — claude runner + channel + presence

Todo line 28, slice 1 of the seat stream channel: fleetd spawns
`claude -p --output-format stream-json --verbose --include-partial-messages`
per turn, reads the JSONL event stream, and keeps a per-seat channel —
no tmux anywhere on the stream path.

Commits: 331f46a (core pure faces + `Executor::Stream` + auto-nudge refusal),
eb55281 (scheduler runner + channel IO), 5f907eb (cli/main/presence wiring),
25a368a (comment fix-forward). Suite at closeout: 758 passed / 0 failed.

## Code map

- `crates/core/src/seatstream.rs` — pure: pinned argv, `line_fact` /
  `render_fact` (the JSONL contract), `classify_stream` presence.
- `crates/core/src/executor.rs` — `Executor::Stream` wire variant.
- `crates/scheduler/src/seatstream.rs` — channel dir IO, `RunState`,
  runner turn loop (turn.md first, then inbox), `fire` / `send` / `stop` /
  `attach` / `reconcile_round`, in-process stop-event ingest.
- `src/main.rs` + `src/cli.rs` — `seat bootstrap --stream`, `seat fire`
  routing, `seat send`, `seat attach [-f]`, internal `seat stream-run`.
- `crates/scheduler/src/presence.rs` — stream seats ride the same
  `reconcile_round` after the tmux seats.

## Channel layout (`~/.fleetd/seats/<seat>/`)

`stream.jsonl` (raw claude lines, append-only) · `transcript.txt` (human
digest: `--- turn N resume=<sid|fresh> ---` / `» prompt` / `◆ text` /
`▷ tool` / `■ result subtype dur=…`) · `session-id` · `state.json`
(phase running|exited, pid, exit_code, session_id, result, cost_usd,
duration_ms, turn; atomic tmp+rename) · `inbox` (send-while-busy) ·
`turn.md` · `inbox.claimed` · `stderr.log` · `runner.log`.

The stop event (`{"seat","head","open","blocked","dirty","kind":"stop"}`)
is ingested in-process via `events::ingest_and_dispatch(raw, true)` — the
same verdict/gate/callback/auto-continue path as the tmux Stop hook,
without the HTTP hop.

## Live rig (all legs green)

Rig shape (Option B): real `$HOME` (claude auth intact) + scratch ledger
`FLEETD_DB=/tmp/stream-home/.fleetd/ledger.db` (env flows into the runner
child, so its ingest lands scratch); channel dir under the real
`~/.fleetd/seats/stream-seat/` (inert without dispatch); scratch git
workspace `/tmp/stream-home/workspaces/stream-seat`; one scratch serve on
port 3799 (`FLEETD_NO_AGENT=1`) for a single presence round. The flagship
serve and its books were never touched (leg G cross-check).

| leg | proof |
|-----|-------|
| A | `seat bootstrap --stream stream-seat`: seats row `executor=stream`, channel dir created, `claude mcp add` best-effort, **zero tmux sessions** (legA-bootstrap.txt) |
| B | `seat fire` → detached runner → real claude turn 1: exit 0, `■ result success dur=7391ms`, session `5516ea81…`; claude wrote `probe.txt`; stream.jsonl = 354 system + 417 partials + 4 assistant + 1 user + 1 result; scratch events row `kind=stop verdict=untracked dirty=1`; dispatch closed `state=done` (legB-fire.txt) |
| C | `seat send "add a second line"` while idle → resume turn with `--resume 5516ea81…` (argv proof: exactly one `--resume`); probe.txt has two lines; claude-side session file is a single 44-entry session (legC-send.txt) |
| D | fire-while-busy → `TURN-IN-FLIGHT` refusal; send-while-busy → `QUEUED` into inbox; slow turn (`sleep 15`, dur=17676ms) then turn 4 from inbox wrote `queued.txt=inbox-ran` **with session memory** (assistant recalled the sleep it never saw a prompt for) (legD-fire-slow.txt) |
| E | `seat attach stream-seat` tail + `-f` follow work off transcript.txt; `tmux ls` has no `stream-seat` session (legE-attach.txt) |
| F | scratch serve presence round: `stream-seat\|idle\|…/stream.jsonl\|0\|0` lands in the same presence table as the tmux seats (legF-presence.txt) |
| G | production ledger cross-check after teardown: 0 stream-seat rows in seats and events (legG-ledger-final.txt) |

Raw result facts (jq over stream.jsonl): all 4 turns
`subtype=success`, `duration_ms` 7391 / 5160 / 17676 / 3201, `num_turns=2`.

## Deviations from the original ticket shape (all deliberate)

1. **Channel layout is a per-seat directory**, not flat
   `~/.fleetd/seats/<seat>.jsonl` / `.txt` files — state.json, inbox and
   session-id need a home next to the streams.
2. **Stop events are ingested in-process** by the runner instead of the
   tmux-hooks-http POST — same consumption path (verdict, close-dispatch
   gate, callbacks, auto-continue), one fewer hop. The queue-wakeup flag
   is serve-process-local, so the drain tick (≤5s) catches up on its own.
3. **Auto-nudge delivery honestly refuses** on stream seats
   (`dispatch_io::route_executor`) until slice 2 wires it: "use
   `fleetd seat fire`".
4. **`cost_usd` is `null`** in real claude result lines (verified live) —
   the digest renders `dur=` only when cost is absent; parser stays lenient.
5. **Scratch-rig verdicts read `untracked`**: `record_dispatch` captures
   its baseline HEAD from the hardcoded `/home/cui/workspaces/<seat>`
   convention, so a scratch workspace outside it has no baseline. Honest
   for production seats; candidate follow-up: read `seats.cwd` instead.

## Not yet in slice 1 (the ticket stays open)

kode scenario e2e (dispatch→result→presence→AUTO-DISPATCH with zero tmux
writes), power-cycle resume via a fresh runner after restart (the argv
contract is proven in leg C + unit tests; the reboot walk is slice 2+),
Windows node end-to-end, dashboard SSE, codex `exec --json` kind,
auto-nudge wiring through `route_executor`.
