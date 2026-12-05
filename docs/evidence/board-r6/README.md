# BOARD-R6 evidence — tray 「N 在飞」contract proven on a real machine

Taskbook source: todo.md line 17 (`status.in_flight` 已落 646da15; acceptance
= a tray screenshot on a real machine showing a non-zero count; in_flight
counts only genuine post-R3 closeout actives).

Machine: openclaw (Windows, console session 1 live). Binary: windows.yml
artifact from origin/main tip 55edef9 (`fleetd 0.1.0+g55edef9`,
fleetd.exe sha256 `4d0ade96bd3dc1db8bddcdc0dc4df15c1465f00d3dbeacb711b7539ba2261a09`,
fleetd-tray.exe sha256 `3eeb95c6445f6ed7cf1c37b67304de4816715c5105a0a6f9dd32799099a324fc`),
hash-verified after install. The nightly channel (artifact/schedule/
workflow_dispatch builds) is the sanctioned delivery face — no version-tag
release.

## Result

- `menu-inflight-1.png` — the tray context menu on openclaw's real desktop,
  title line **`fleetd 0.1.0 — 1 在飞`**, opened at 11:53 local while the
  headless dispatch row `1796442340-b6-shot-task` was open (no finished_at).
- `menu-inflight-0.png` — the same menu after closeout, title
  **`fleetd 0.1.0 — 0 在飞`** (11:59, tray restarted on the fresh state;
  see finding 3 for why a restart was needed).
- Socket probes (WinSock AF_UNIX, verb `status`, the same face the tray
  polls — `%PROGRAMDATA%\fleetd\flagship.sock`):
  - baseline: `{"build_hash":"55edef9",...,"in_flight":0,...}`
  - with the open headless row: `{"build_hash":"55edef9",...,"in_flight":1,...}`
  - after closeout: `{"build_hash":"55edef9",...,"in_flight":0,...}`
- The counted row was a REAL agent turn: `fleetd dispatch-file
  b6-shot-task.md b6shot --headless` spawned `claude --bg` on openclaw;
  `claude agents --json` reported the run `1f743954`
  (`cwd=C:\tmp\fleetd-runs\1796442340-b6-shot-task`) `state=done`, and the
  transcript carries the actual reply — `"openclaw ok 2 dirs"` over the
  GLM gateway.

## Field findings (what the acceptance attempt surfaced)

1. **imac's deployed tray is doubly disconnected.** Every deployed Windows
   binary there predates 646da15 (imac tray.exe 12/04, openclaw's old
   fleetd.exe 12/01 gb01b1e2; in_flight landed 12/05 00:50), so even a
   connected tray could not parse the field. And the socket convention
   moved under them: current binaries bind
   `%PROGRAMDATA%\fleetd\flagship.sock` (machine-global, because the
   flagship may run as the LocalSystem service while the tray runs as the
   console user — 2026-11-29 fix), while imac's deployed tray still looks
   in `%USERPROFILE%\.fleetd\flagship.sock`, a path that does not exist.
   imac needs the nightly binary redeploy; its interactive session is
   minimal anyway (no real desktop), so it is out of R6 scope.
2. **The claude trust wall on Windows is repo-wide and one-shot.** `claude
   --bg` refuses with "Workspace not trusted. Run claude once and accept
   the trust prompt" even when `.claude.json` projects[<dir>] carries every
   plausible trust flag — seeding flags is NOT sufficient for headless
   runs. The interactive flow (gateway env `[tools-config.claude.env]` set
   → login screen skipped → theme → security notes → trust prompt) accepts
   per **repository root**: saying yes to a folder under `C:\tmp\fleetd-runs`
   (git-init'd) trusts that whole repository "including anything added
   there later", so every future `<epoch>-<task>` run dir is covered by one
   acceptance. `bypassPermissionsModeAccepted: true` in `.claude.json`
   was also required by `--bg --permission-mode bypassPermissions`.
3. **The tray status line can freeze on serve churn.** After the row
   closed (probe reads `in_flight:0` from 11:54:05 on), the running tray
   kept rendering the stale cached line `1 在飞` — including in freshly
   opened menus — until the tray process was restarted; the fresh tray
   picked up `0 在飞` immediately. Serve side is correct (probes above);
   the wedged state sits in the tray's tick/fetch path after the flagship
   socket was torn down and re-bound underneath it (several serve
   restarts during bring-up). Follow-up tray item: tick fetch should
   recover from socket churn without a process restart.
4. **`fleetd watch` cannot run on Windows.** The tail face spawns unix
   `tail` ("program not found"), and claude runs never write
   `stream.jsonl` — poll_state hardcodes that file while the claude spec's
   out_file is `session-id`, so claude state is stuck at NOT-STARTED even
   on unix. Terminal state here came from `claude agents --json` directly.
5. **Headless rows leak by design gap.** Nothing in the tree closes
   `headless-*` dispatches rows automatically (the R3 reaper covers tasks
   rows of machine groups; watch only observes). The acceptance closed the
   row manually via the ingest face (`fleetd event headless-claude`,
   verdict printed `untracked` — the finished_at stamp still landed and
   in_flight returned to 0). Leak candidate left open for a later board
   item.
6. **Serve instance semantics on openclaw.** The deployed topology is
   schtask `\FleetD` (SYSTEM `serve --no-tray`) + schtask `\FleetDTray`
   (console session 1), both restored to Running by this acceptance (they
   had been down since the 12/01 reboot). A single-instance guard
   (`acquire("serve")`) means only one serve lives at a time: while the
   acceptance's temporary administrator serve ran, `\FleetD` activations
   exited silently, and the handover required killing the temporary serve
   first. Final state = deployed topology serving
   `%PROGRAMDATA%\fleetd\flagship.sock`, probes answering, tray connected.

## What was run (sequence)

1. windows.yml artifact for 55edef9 downloaded, scp'd to openclaw,
   hash-verified, installed (old binaries backed up as `*.bak-b6`).
2. openclaw bring-up: temporary administrator serve for the acceptance,
   nightly tray in session 1 (later handed back to the deployed `\FleetD`
   + `\FleetDTray` pair; both faces verified answering).
3. claude enablement (gateway env values from the fleet config's
   `[tools-config.claude.env]`; `.claude.json`
   `bypassPermissionsModeAccepted`; one interactive onboarding pass in a
   run-dir parent accepting the repo-level trust prompt).
4. Baseline probe: `in_flight: 0`.
5. `fleetd dispatch-file C:/Users/Administrator/.fleetd/b6-shot-task.md
   b6shot --headless` → `HEADLESS claude/1796442340-b6-shot-task`, exit 0.
6. Probe: `in_flight: 1`. Menu driven via `PostMessageW(FleetdTrayHost,
   WM_APP+1, 0, WM_RBUTTONUP)` (the tray's own right-click path) with the
   cursor pre-positioned; screenshot captured in-session (CopyFromScreen
   via a `/IT` schtask) → `menu-inflight-1.png`.
7. Terminal state verified (`claude agents --json` → `state=done`,
   transcript reply `openclaw ok 2 dirs`), then closeout via
   `fleetd event headless-claude`; probe: `in_flight: 0`.
8. Tray restarted (finding 3), menu re-opened → `menu-inflight-0.png`.
9. Handover to the deployed serve pair (finding 6), final probe green.
