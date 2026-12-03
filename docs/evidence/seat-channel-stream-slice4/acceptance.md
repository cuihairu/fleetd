# SEAT-CHANNEL-STREAM slice 4 — codex seats ride the same channel

Todo line 28 ④: codex seats use the same stream channel, faces and
verdict path as claude seats, via `codex exec --json`.

## Faces landed

- `fleetd_core::seatstream::codex_spawn_argv` — `exec --json
  --dangerously-bypass-approvals-and-sandbox` (fresh) / `… resume <id>`
  (continue; clap takes parent options before the subcommand), trailing
  `-` = prompt on stdin. The never-in-argv prompt rule carries over.
- `fleetd_core::seatstream::codex_line_fact` — maps the codex event
  contract onto the same `LineFact` the claude parser produces:
  thread.started → session id; item.completed(agent_message) → ◆ text;
  item.completed(command_execution) → ▷ command; item.completed(error) →
  ◆ message; turn.completed / turn.failed → ■ result success / error.
  Reasoning (and any future item shape) parses but renders nothing.
- `scheduler::seatstream::AgentKind` (Claude | Codex) — per-channel file
  `~/.fleetd/seats/<seat>/agent` (one word). Missing file = claude, so
  existing channels need no migration and the ledger schema is untouched.
  The kind selects the spawn face, the parse face and the binary name
  (`launch::locate("codex")`).
- `fleetd seat bootstrap <name> --stream --agent codex [root]` — writes
  the kind file; unknown agent names are refused; `--agent` without
  `--stream` is refused (tmux seats run claude by definition).
- The runner (`seat stream-run`), feed loop, stop-event ingest, verdict
  classification, gate and SSE board face are kind-blind — they already
  operate on `LineFact` and channel files.

## Tests

Core: 10 new codex parser/argv tests with the shapes captured live from
codex-cli 0.173.0 (2026-12-04 probe against the bifrost gateway:
thread.started / item.completed / turn.failed / error fixtures are the
real captured lines). Scheduler: agent-kind file test + a codex turn rig
on a fake binary (digest renders ◆/▷/■, reasoning suppressed, session id
from thread.started, resume subcommand in argv, prompt on stdin) + the
existing claude rigs re-prove the shared loop. Suite ~778 green.

## Live wiring rig (scratch HOME + scratch ledger + fake codex, torn down)

`seat bootstrap codex-rig --stream --agent codex` → `seat fire`:

- turn 1: codex digest in transcript, session `thrd-rig-1` captured, one
  todo item marked + git commit;
- stop event ingested in-process → verdict completed → gate review →
  busy-feed: `auto-feed` dispatch row + inbox turn;
- turn 2: `--- turn 2 … resume=thrd-rig-1 ---` — the codex resume face;
  second item marked, open=0 → no feed → runner exits 0;
- ledger: dispatches `work the todo` (909f8d2→c81a738) and `auto-feed`
  (c81a738→257f27b) both completed→review; events stop×completed ×2 +
  review_pending ×2; seat row executor=stream, idle at the end.
- Zero tmux anywhere (stream bootstrap + runner path only).

Evidence: live/transcript.txt, live/stream.jsonl (raw codex events),
live/state-final.json, live/ledger-dispatches.txt, live/ledger-events.txt,
live/git-log.txt.

## Honest scope note: the real-codex turn is blocked on a credential

A live `codex exec` turn on this host fails before any model call:
`turn.failed — Missing environment variable: BIFROST_API_KEY`
(~/.codex/config.toml uses provider `bifrost`, base_url
http://127.0.0.1:8081/v1; the key is not exported in ~/.bashrc — only a
comment names it — nor present in the login environment). NOT fixed
here: it is a user-side credential. What IS proven: the parser against
real captured event lines, and the full channel wiring (fire → turn →
stop → feed → resume → drain) on a binary emitting those exact shapes.
A real codex seat turns live the moment the key exists in the seat's
environment; no code path is missing.
