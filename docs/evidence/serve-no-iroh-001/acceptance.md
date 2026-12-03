# SERVE-NO-IROH-001: scratch serve side-effect flags (2026-12-04)

Ticket todo.md line 93. Acceptance (verbatim): 加 `--no-iroh`（或
`FLEETD_NO_IROH=1`）与 `--no-tmux-hooks` 让 scratch/单测 serve 零副作用：
验收=scratch serve 日志无 iroh face/tmux death-awareness 两行且 `ss -ltn`
无新监听，生产 serve 行为不变。

## What was built
- `run_serve_cli` grows two flags with env equivalents
  (`--no-iroh` / `FLEETD_NO_IROH=1`, `--no-tmux-hooks` / `FLEETD_NO_TMUX_HOOKS=1`):
  - **no-iroh**: skips `start_iroh_face` (the iroh endpoint bind) and
    `iroh_liveness::start_from_env`. The gateway-forward face keeps its own
    env opt-in (`FLEETD_GATEWAY_*`) — it never listens without it.
  - **no-tmux-hooks**: skips `ensure_tmux_death_awareness(port)` — the
    scratch serve never touches the machine's global tmux server
    (remain-on-exit + pane-died hooks).
  - Skips are announced in the log (`... skipped (--no-iroh)`) so a rig log
    proves which faces were deliberately off.
- Default path (no flags) is byte-identical — production behavior unchanged
  without any restart.

## Acceptance (live, `live/live.txt` + both serve logs)
Scratch HOME + scratch FLEETD_DB + poisoned XDG_RUNTIME_DIR; production
serve untouched:
- **Flagged serve (env form)**: log carries the two `skipped` lines.
- **Flagged serve (CLI form, mid-run)**: zero
  `iroh endpoint|iroh accept|death-awareness installed` lines; `ss -ltn`
  diff mid-run identical (zero new TCP listeners); zero iroh UDP sockets.
- **Contrast (same scratch serve, no flags)**: death-awareness installed +
  iroh face bound `[0.0.0.0:40969, [::]:44698]` — the exact side effects
  the flags gate, so the flags demonstrably change behavior and the
  default demonstrably does not.

## Gates
- 797 passed / 0 failed. i18n rc=0 (run **after** `git add` — see KB pit:
  the bare gate only scans tracked files, svcwatch.rs slipped through
  VAULT-004's gate run while untracked; fixed in 7ef8bd4).
- Commits: 7ef8bd4 (fix: english comments in svcwatch),
  2f84dc0 (feat: serve flags skip iroh and tmux hooks).
