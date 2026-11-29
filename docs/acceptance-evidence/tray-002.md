# FLEETD-TRAY-002 acceptance evidence

Date: 2026-11-29
Head at evidence: `14d948b` (main)
Task: tray data plane moves off loopback HTTP (TcpStream + `GET
127.0.0.1:3790`) onto the flagship unix socket (`flagship.sock`); native
panel window renders socket data in-process (no browser); disconnect grays
the icon; zero TCP / ports / URL faces anywhere on the tray path. Windows
AF_UNIX viability was confirmed before implementation (Win10 1803+).

## Deliverables

- `crates/tray/src/afunix.rs` — raw WinSock AF_UNIX client (std's windows
  `UnixStream` is still nightly-only, E0658 on rustc 1.100; `peek` too,
  #76923). Path rule `<home>\.fleetd\flagship.sock`,
  `FLEETD_FLAGSHIP_SOCK` overrides. One line command in, whole JSON answer
  out; 2 s recv timeout so a hung flagship can never freeze the UI thread.
- `crates/tray/src/tray.rs` — full rewrite: data plane is
  `afunix::fetch("status"|"board")` only; `FLEETD_STATUS_URL` /
  `FLEETD_PANEL_URL` / 3790 are gone from the tray crate. Menu has no
  URL/port row. Panel = native window (`FleetdPanelHost`, 760x520,
  DrawTextW), refreshed by a 5 s timer pulling `board` off the socket —
  disconnect renders "flagship 未运行 — 5 秒后重试" inside the same window,
  recovery is automatic.
- Disconnect state machine: status fetch `None` → icon desaturated
  ((77r+151g+28b)>>8), rotation stops, tooltip "flagship 未运行
  (flagship.sock 未连)", retry every 5 s (RETRY_MS) — no retry storm.
- Serve side: `crates/scheduler/src/afunix_win.rs` (raw WinSock AF_UNIX
  listener for windows; stale socket file removed before bind) and
  `events::serve_on_unix` (unix) — both accept-loop with a 4-byte protocol
  sniff: HTTP clients (machines CLI, curl) keep `handle_stream`, the tray's
  line commands (`status` / `summary` / `seats` / `dispatches` / `events` /
  `board`) go to `handle_line_conn`. `PrefixStream` replays sniffed bytes so
  no client sees its first byte eaten.
- windows serve faces: AF_UNIX (tray) + named pipe `\\.\pipe\flagship`
  (machines CLI, D-1) always; TCP only with `--http` or a configured
  `[serve] bind`.

## Acceptance results (live, imac real machine, 2026-11-29 09:5x-10:0x CST)

imac (Windows, build 26300): deployed `fleetd.exe` + `tray.exe`
(x86_64-pc-windows-gnu cross build), flagship serve as scheduled task
`fleetd-serve` (`fleetd serve`, no --http), tray as `fleetd-tray` (/IT,
console session). Probe: UI Automation button name == tray tooltip text
(tooltip needs hover; UIA exposes it without). Transcript
`C:\Users\cui\fleetd\accept-out.txt` via schtasks /IT (UIA is blind from
non-interactive sessions).

| # | check | result |
|---|-------|--------|
| 1 | tooltip shows socket data | `fleetd 0.1.0 — 0 在飞` — version + in-flight read off the local flagship.sock (imac flagship has its own config, hosts=[], hence 0; the linux flagship shows 43 on the same protocol) |
| 2 | stop serve → gray | `taskkill /IM fleetd.exe /F` → within 7 s: `flagship 未运行 (flagship.sock 未连)` (gray + rotation stop + 5 s gentle retry) |
| 3 | restart serve → recover | `schtasks /Run /TN fleetd-serve` → tooltip back to `fleetd 0.1.0 — 0 在飞` |
| 4 | no TCP/HTTP/port on tray path | tray crate has no TcpStream / no URL env vars / no port (grep-clean); tray wire is `status\n` → JSON over AF_UNIX |
| 5 | socket dual protocol | linux flagship: `status`/`board` line commands answer JSON; same socket answers `GET /v1/machines HTTP/1.1` with 200 (machines CLI unaffected) |
| 6 | panel = native window, no browser | `FleetdPanelHost` window class, socket data drawn via DrawTextW; no URL/浏览器 on any path |

Notes:
- The UIA name on this Windows build renders as `fleetd - ship running
  <live tip>` — the `fleetd - ship running` prefix is the NIM_ADD-time tip
  the OS composes into the accessibility name; the dynamic suffix is the
  live tooltip and flips exactly with phases 1-3 above.
- Regression caught live during this acceptance: plain `fleetd serve`
  gated the TCP face on `--http` only, dropping the dashboard
  (`[serve] bind` configured = explicit user intent, dashboard-001) —
  fixed in `14d948b`, verified `0.0.0.0:3790` LISTEN + dashboard 200 +
  socket line protocol all green after service restart.

## Residuals

- `presence` death-hook keeps a `127.0.0.1:3790` TCP loopback *fallback*
  for pane_died posts (unix-socket first). Producer side, pre-existing
  (sibling's tmux death layer); untouched — the tray task scopes to the
  tray data plane. Harmless: with the socket face always up the fallback
  never fires; with no `--http`/bind there is no TCP listener to hit.
- `set_tooltip` leaves stale bytes past the new NUL in `szTip` (Explorer
  reads C-string, no user-visible effect; UIA composition noted above is
  OS-side).
