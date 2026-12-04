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

## Follow-up gap fix (b3a5ec1, fleetd-gw seat recheck 2026-12-04)

Two side effects survived the landing above; both reproduced live against an
`origin/main` build (`live/M1-main-code-*`, scratch HOME/FLEETD_DB, tmux
isolated to a scratch socket via a PATH wrapper — this box's tmux ignores
`TMUX_TMPDIR` and a hermes guard keeps the real server at
`/tmp/tmux-1000/default`):

1. **gateway tunnel not gated by `--no-iroh`.** The face is judged a ship by
   `FLEETD_FLAGSHIP_URL` alone (`gateway.rs` ship check), so a scratch serve
   with just that variable set opened a tunnel listener
   (`FLEETD_GATEWAY_LISTEN=127.0.0.1:18099` in the demo) plus its own QUIC
   UDP endpoint sockets — despite "iroh faces skipped" in the same log
   (M1 serve.log; the listener self-closed after the 503 probe, the UDP
   sockets stayed for the whole run). "Own env opt-in, never listens" only
   holds when no flagship URL is set.
2. **`--no-tmux-hooks` only gated the startup install.** The presence watch
   (`watch_forever`) re-ensures every 60 s round, so the death hooks came
   back within the first round (M1 hooks at 6 s: `session-closed[0]
   run-shell ...` + `remain-on-exit: on`) and a scratch serve was never
   actually side-effect-free.

Fix (b3a5ec1, rebased onto main, keeps main's flag shape):
`gateway::start_from_env()` moves inside the `if no_iroh {} else {}` block;
`watch_forever(port, tmux_hooks)` skips the per-round re-ensure when the
flag is set (`scheduler::presence`).

Proof (`live/M2-fixed-*`, same flags/env as M1): no hooks at 6 s and 68 s,
`remain-on-exit: off`, zero UDP sockets owned by the serve, no `gateway:`
line at all — only the dashboard listener it was explicitly given.

Final A/B/C on the merged binary (`live/A|B|C-*`, 9 s runs): A (no flags) =
death-awareness installed + iroh face bound UDP [0.0.0.0:55731, [::]:44856]
+ gateway forward face — default path unchanged; B (flags) and C
(`FLEETD_NO_IROH=1 FLEETD_NO_TMUX_HOOKS=1`) = skipped lines, no hooks
(remain-on-exit off), only the 3799 dashboard listener, zero UDP.

Tests: full workspace 817 passed / 0 failed with a scratch `FLEETD_DB`
(`unit-tests.log`). Known pre-existing flake (not this commit — it only
touches `presence.rs` + `src/main.rs`): `selfupdate::tests::
drain_flag_sets_reads_and_clears_through_the_ledger` intermittently red
under parallel runs — `selfupdate` and `webhook` tests in the same process
`set_var("FLEETD_DB", ...)` concurrently, last writer wins. Green
single-threaded (230/230) and green in the two isolated reruns; same
family as the QUEUE-SNAPSHOT-TEST-FLAKE fixed by 1ce523f.
