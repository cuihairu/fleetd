# fleetd

**Fleet control plane** — a Rust service that dispatches coding-agent tasks across
machines, tracks seat lifecycle, enforces adversarial review before "done", and
observes every machine it owns.

> 中文说明见下方「中文简介」。

## What it does

- **Dispatch**: send atomic tasks (task `.md` files) to seats — tmux sessions
  running claude/codex/opencode — on any registered machine (local, ssh, or
  agent-connected). A headless launch that cannot start (agent binary missing
  from PATH and `~/.local/bin`, or it dies at once) fails the dispatch with
  the log tail and writes no `dispatched` row — `dispatch-file --headless`
  (claude `--bg` / codex / opencode) and the ship-side `fleetd agent` pull
  loop follow the same rule (the flagship marks a pull task `failed` and
  logs why; a ship without the agent binary has its pulls held).
- **Seat lifecycle**: `seat fire / send / stop / disable / enable / list /
  gate-check` — full control over seat processes and their dispatch gates.
- **Adversarial review gate (GATE-001)**: a dispatch cannot be marked done
  without passing review with evidence. `review list / pass / fail`.
- **Automated checker (GATE-002)**: a task that declares `verify: <shell
  command>` lines is checked by `fleetd review auto` — the commands run in a
  scratch checkout of the seat's declared head (scratch `FLEETD_DB`, push to
  the default branch verified first); green passes with the log as evidence,
  red bounces the seat with the failing command. Tasks without a `verify:`
  block stay with a human reviewer; `user-verify` is never auto-passed.
- **Presence & events**: Stop-hook driven seat state (working/idle/dead),
  pane-died detection, structured event log (`events` table).
- **Resource plane**: per-machine facts (executors/tools/devices/runtime) via
  probe, queryable via CLI / HTTP (`/v1/*`) / MCP.
- **Scheduler**: built-in job scheduler (resource guard, infra watchdog)
  with a SQLite ledger; nightly binaries are published by the Windows
  GitHub Actions schedule, not by the scheduler.
- **MCP face**: `fleetd mcp` exposes dispatch/review/memory tools to coding
  agents over stdio.
- **Dispatch callbacks**: `dispatch` / `dispatch-file` / `seat fire` take
  `--callback <url>`; when the seat's next terminal event is ingested, the
  verdict is POSTed there once as JSON (`fleetd callback` lists pending ones).
- **Pure control plane**: `fleetd serve --no-agent` (or `FLEETD_NO_AGENT=1`,
  or `[flagship] agent_enabled = false`) keeps this box scheduling only —
  dispatch skips its own host entry and `fleetd agent` does not start.
- **Credential seam**: `fleetd cred check|resolve <IDENTITY/ITEM/FIELD>`
  resolves a reference through the box's backend — `FLEETD_CRED_BACKEND` =
  `persona` (Connect API over a unix socket, token from
  `PERSONA_CONNECT_TOKEN`, never a file) or `file`
  (`~/.fleetd/secrets/<identity>/<item>/<field>`, mode 0600). `check` prints
  length + sha256 prefix, `resolve` prints the value and nothing else; the
  ledger gets `cred.resolved`/`cred.denied` rows without the value.
  `[update] token_ref` hands the resolved GitHub token to `gh` as
  `GITHUB_TOKEN` (docs/vault-design.md).

## Quick start

```bash
cargo build --release
./target/release/fleetd serve --http  # UDS socket + TCP 127.0.0.1:3790
./target/release/fleetd seat list      # see seats
./target/release/fleetd dispatch-file task.md repo-name
./target/release/fleetd dispatch-file task.md repo-name --callback http://127.0.0.1:8080/done  # optional: one POST when the seat stops
./target/release/fleetd seat send kode "continue with task 3"
```

## Layout

```
crates/
├── core/      # dispatch/gate/presence/executor/machine (pure logic + tmux)
├── store/     # SQLite ledger (dispatches/events/resources/jobs/memory)
├── mcp/       # MCP stdio tool face (rmcp)
├── tray/      # Windows tray binary
└── probe/     # machine fact collection
docs/          # design docs & architecture decisions
assets/        # coding-standards.md (auto-injected into every dispatch)
```

## Coding standards (enforced)

Every dispatched task auto-carries `assets/coding-standards.md`. Highlights:
comments in English only, f-strings in Python, official SDKs for protocols
(no hand-rolled frames), atomic commits with todo hash.

## 中文简介

fleetd 是舰队控制面：向多台机器上的编码代理席位派发任务、管理席位生命周期、
强制"对抗检查通过才算完成"、感知每台受管机器的资源与状态。派单任务书自动
携带编码规范（英文注释/f-string/官方 SDK 等），席位无法以"不知道规范"推脱。
