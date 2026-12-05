# FLEET-REMOTE-VIEW-001 face 1 — work-runner terminal attach, kode live stream

Schedule row ⑧ acceptance: **work-runner terminal attach kode 流式 2 分钟**.
The gate (schedule row ⑥, the self-contained runtime bundle) landed earlier
today; this is the real-machine leg that was owed since ATTACH-REMOTE-001
(2026-12-04, whose 2-minute proof ran on the flagship box itself).

## Setup

- Watcher machine: **work-runner** (Debian 13, ZeroTier 10.147.19.166).
- Binary: the row-⑥ self-contained bundle at `~/fleetd-static-probe/fleetd`,
  sha256 prefix `c7a59c4bf9afcbc9`, `fleetd 0.1.0+g6ffcee7`, run under
  `env -i HOME=$HOME` — no `LD_LIBRARY_PATH`, no system libpython (that is
  the whole point of the bundle; DT_RPATH `$ORIGIN` + bundled libpython3.14).
- Flagship: `fleetd serve --no-tray` on the flagship box, TCP face bound
  `0.0.0.0:3790`; watcher connects over the fleet ZeroTier net.
- Seat: **kode** (stream executor, channel `~/.fleetd/seats/kode` on the
  flagship box, stream.jsonl served live by the SSE face).

## What ran

A read-only probe task was fired at the kode seat
(`fleetd seat fire kode /tmp/kode-probe-task.md` → dispatch 231, runner pid
3174588) so the stream carries a live turn, then on work-runner:

```
$ cd ~/fleetd-static-probe
$ timeout 135 env -i HOME=$HOME ./fleetd seat attach kode \
    --via http://10.147.19.130:3790 -f > attach-kode.log 2>&1
attach rc=124            # 135 s elapsed — the timeout cut the watcher
$ wc -l attach-kode.log  # 205 lines, 66935 bytes
```

Full raw capture: `attach-kode-135s.log` (this directory).

## Result

- First line `connected`; the log then carries kode's real transcript as it
  grew: the tail of kode's turn 12 (parse-defect finding, Edit/Bash tool
  lines, `■ result success dur=32ms`) **and** turn 13 answering the probe
  task — `**Probe reply (dispatch /tmp/kode-probe-task.md, read-only — no
  files touched, no commit):**` with the project summary and
  `2026-12-05 14:51 CST`. Continuous streaming across the whole 135 s window.
- The `timeout` kill (rc=124 = SIGTERM to the watcher) severed only the
  attach projection: kode's turn kept running afterwards
  (`~/.fleetd/seats/kode/state.json` → turn 13 `phase:running`), same
  read-only contract ATTACH-REMOTE-001 proved with SIGINT (rc=130).
- No code changed for this face: the `--via <url>` SSE attach landed
  yesterday (ATTACH-REMOTE-001); the row-⑥ bundle was the missing leg.

## Transport note (honest scope)

This leg rides the fleet ZeroTier net straight to the flagship's HTTP SSE
face (`--via http://10.147.19.130:3790`) — the machine has an HTTP path, so
the relay arm (`--via relay`, the no-HTTP-path fallback, ATTACH-REMOTE-001
face 2) was not exercised. Its real-machine acceptance stays owed, unchanged
(schedule row ⑤ wording: "work-runner 无直达路径同验").

## Side effects recorded honestly

- The first fire attempt went out as `fleetd dispatch-file ... kode --force`,
  whose machine-route pick sent it to **imac** (row `1796453363-kode`,
  host=imac) — a read-only probe task on a wrong host. It runs bounded and
  its row joins the known leak backlog (the backfill sweep reports **95
  dispatched rows past the window across 44 host/repo groups, closes 0 —
  "no signal stays open"**; that backlog is a pre-existing board item, this
  adds one row to it). The stream-seat face `fleetd seat fire kode` is the
  correct fire path for stream seats and is what the acceptance used.
- An earlier queue dispatch (`j1796453167kode`, MCP `fleet_dispatch`) stays
  queued/unclaimed — queue jobs are claim-based and kode's idle runner does
  not poll; the serve dispatcher did not hand it to kode during this window.
  Harmless (same read-only text) and left as found.

---

# FLEET-REMOTE-VIEW-001 face 2 — imac tray 席位流 panel over flagship SSE

Schedule row ⑨ acceptance: **imac tray 面板看 kode/falcon 实时状态行**
(Windows tray, fleet view over the flagship's open HTTP/SSE faces).

## Setup

- Watcher machine: **imac** (Windows, LAN 192.168.5.117, no ZeroTier — it
  reaches the flagship over the LAN face `192.168.5.188:3790`).
- Binary: locally cross-built `tray.exe`
  (`cargo build --release --target x86_64-pc-windows-gnu`, CI runner pool
  congested), sha256 `e5867cdddc464e7853a650eaf696a5f66d4325076ead6c68854c9b554ae259d2`,
  hash-verified on imac after scp; deployed to `C:\Users\cui\.fleetd\tray.exe`
  (previous binaries kept as `tray.exe.bak-frv2/3/4`), started by the
  `fleetd-tray` schtask, console session 5.
- Flagship pointer: `%USERPROFILE%\.fleetd\dashboard.conf`
  `flagship=http://192.168.5.188:3790` (already there for the board row).

## The topology rule this face forced (code)

imac runs its **own** satellite `fleetd.exe` service (session 0) whose
ProgramData socket exists — the tray's socket-first data plane would answer
for imac's private ledger, not the fleet. `stream::remote_flagship()` now
makes the whole tray (status line, menu seats, stream panel) go HTTP-only
when the configured flagship is a non-loopback address; loopback still means
"this box" and keeps the socket face (flagship-box behavior unchanged).
First real-machine proof: the menu's disabled status row rendered
`fleetd — 0 在飞 (远程)` (`imac-menu-stream-row.png`) — the flagship's
health over HTTP, not imac's local serve.

## Acceptance capture

`fleetd seat fire kode/falcon` (dispatch 245/246, read-only probe), then the
panel opened on imac (menu row 席位流 (实时), or WM_COMMAND 104 directly):

`imac-panel-fleetview.png` shows, on imac, the fleet view composed from the
flagship's `/v1/health` + live SSE tails:

- header `fleetd — 5 在飞 (远程 @ coding)` — busy count with the new rule
  (stream-seat channel `state == "active"` counts: queue counters
  (`inflight`) stay 0 for stream turns);
- the fleet's seats worst-first with the menu vocabulary (X gone/dead,
  O idle, the 87-seat fleet incl. servify/seep/soar …);
- **falcon's live transcript tail indented under its row**
  (`▷ Bash` / `▷ Read` / `◆ Live-stream probe 应答 …`) — SSE text that
  exists nowhere on imac, pulled live from the flagship.

Serve health after the capture: 0.01 s (unharmed by this pass). kode does
not show a tail in this frame — its probe turns complete in ~13 s, falcon's
run ~100 s, so falcon is the one mid-turn at capture time.

## Two real defects found and fixed on the way

1. **The panel window was never shown.** `open_panel_for` created
   `FleetdPanelHost` with `CreateWindowExW` and no `ShowWindow` — the row
   "opened" an invisible window (window scan: `vis=False`). Nobody noticed
   since TRAY-MENU-DEDUP retired the old panel row. Fixed: `ShowWindow(SW_SHOWNORMAL)`
   + `SetForegroundWindow` after create.
2. **Stream turns read as idle.** `/v1/health` counts `inflight` from queue
   dispatch rows; a mid-turn stream seat reports `state: "active"` with
   `inflight: 0`, `level: "idle"`. `busy_count` and the panel's tail picker
   now include `state == "active"` (unit-tested: the HEALTH fixture carries
   a `state:active, inflight:0` seat and the count reads it).

## Incident on the way (recorded honestly, root cause owed)

At 15:43:04, after ~10 min of the panel's 5 s refresh cycle (health + up to
three 1.2 s SSE tail reads per cycle), the flagship serve logged
`event handling error: Broken pipe (os error 32)` and **every HTTP face
wedged** (`/v1/health`, `/v1/seats`, `/` all timed out; 82 CLOSE-WAIT
sockets, 6 with unread Recv-Q; internal scheduler jobs kept running). A
`systemctl --user restart fleetd.service` restored the fleet (health 0.01 s).
The tray's rapid SSE connect/disconnect pattern is the trigger on the
serve's event/disconnect path — **serve-side robustness against peer
disconnect on the SSE faces is now a real, owed fix** (schedule candidate);
the panel's own polling also deserves a slower cadence. The acceptance
capture above ran in a single short pass against the restarted serve.

## Drive-tooling notes (for the next real-machine pass)

- schtasks /IT lands in console session 5; over ssh EnumWindows sees
  session 0's window station only — all window drives must go through
  schtasks, and every script must log to a file (console output is lost).
- A track-popup menu opened via PostMessage never takes keyboard focus:
  SendKeys goes to the focused window. Injected MOUSE events are captured
  by the menu (click anywhere dismisses), and the panel row can be driven
  directly with `PostMessage(WM_COMMAND, 104)`.
- Console hosts photobomb screenshots: run every drive task as
  `powershell -WindowStyle Hidden` direct actions, and lift the panel
  `HWND_TOPMOST` (keep it topmost) right before the shot.

