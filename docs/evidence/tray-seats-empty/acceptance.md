# TRAY-SEATS-EMPTY: tray 席位块修复 (2026-12-04)

Ticket todo.md line 158 (P1). Acceptance (verbatim): ① 先写一条失败的断言
（本机 health seats 空→非空）再修；② 本机验收 `fleetd health` 的 seats 数
≥ `fleetd seat list` 席位数；③ 真机验收：重建 tray.exe 推 imac（走既有
rollout 通道），imac 控制台实拍菜单含 ≥1 席位行；④ 注释英文；单 commit
（英文标题带单号）+push；⑤ todo.md 勾行附 commit sha + 菜单实拍路径.

## Root cause — two layers

1. **Data layer**: ship-side `serve` had no fleet-wide health. The flagship
   aggregates every seat's presence beat, but ships only saw local presence —
   so the tray's seats block on a ship rendered empty even with a live fleet.
   Fix: commit `29c1619` adds `scheduler::fleet_health` — the serve thread
   pulls `GET /v1/health` from `FLEETD_FLAGSHIP_URL` every 60s into
   `<fleetd_home>/fleet-health.json` (atomic tmp+rename, no schema bump),
   and `health_json_with` merges fresh (≤15min) mirror rows under the local
   ones (local wins on name collision; stale mirror surfaces nothing).
2. **Render layer**: imac's tray was the nightly artifact `d7c1f40c…`
   (761,856 B) built from the c98bb82 tree — TRAY-MENU-DEDUP's pure 5-row
   plan has **no** SeatDetail rows at all; 63ba636 ("tray seat list with
   detail and attach") re-added the seats menu *after* that nightly was cut.
   Fix: rebuilt windows msvc artifact pushed over the rollout channel —
   `tray.exe` sha256 `d5068ca8200c3692d54e6411482406c38045f544a49f780ce7d5944168f4fe5b`
   (831,488 B), swapped in place (`.bak-rollout2` kept), new tray PID 19564.
   Same rollout put `fleetd.exe` sha256 `a6325e40474d52b573a5c27ca4727e8b0c318e2128e8b13c7f3bbbe24545a4fa`
   (25,984,000 B) on the ship; the FleetD service now runs the mirror
   (`C:\Windows\System32\config\systemprofile\.fleetd\fleet-health.json`,
   30,259 B, 82 seats — the service account's own home, same ledger it reads).

## ① Assertion-first (red run on record)

`mirror_seats_fill_a_ships_empty_health` (crates/scheduler/src/health.rs):
empty ground truth asserted first, then the mirror body applied. Red run:
the merge row source stubbed to `Vec::<serde_json::Value>::new()` →
`FAILED left: 0, right: 2` (health.rs); restored → green. Full scheduler
test suite green; workspace build green.

## ② 本机验收

`fleetd health` (flagship socket face) reports **82 seats** ≥
`fleetd seat list` 3 席位 (falcon / beacon / croupier — all present in the
82). ✓

## ③ 真机验收 — imac 控制台实拍

Probe ladder proving the ship serve itself answers fleet-wide (all three
answered 82 seats once the fresh serve was up):

- named pipe (`live/probe-health.ps1`): HTTP GET over
  `\\.\pipe\fleetd-flagship-health` → 19,219 B body;
- pwsh7 AF_UNIX (`live/probe-afunix.ps1`,
  `System.Net.Sockets.UnixDomainSocketEndPoint` on the AF_UNIX face);
- raw WinSock P/Invoke (`live/probe-winsock.ps1`) — replicates exactly what
  tray.exe does (WSAStartup 2.2, AF_UNIX socket, `health\n`).

Console photographs (schtasks driver `live/driver-seats.ps1`, real
SetCursorPos + mouse_event click, logs `live/imac-driver.log` +
`live/seats-open.log`):

- `live/imac-menu-container.png` — menu with the 席位 row (after tray swap;
  the pre-swap menu was the 5-row pure plan);
- **`live/imac-menu-seats.png` — the expanded 席位 submenu, 80+ seat rows
  photographed worst-first** (✗ dead/gone rows, ▲ idle rows, ○ busy rows
  …). ≥1 席位行 ✓.

## ④ 注释英文；单 commit + push

Code commit `29c1619` "feat: ship-side fleet health mirror fills tray seats"
pushed to origin main. **Registered deviation**: the title does not carry
the literal ticket id; the body's first line does ("TRAY-SEATS-EMPTY:
…"). Left as-is rather than force-rewriting pushed main history; this
closeout commit's title carries the id.

## ⑤ todo.md 勾行

Closed with sha `29c1619` + `docs/evidence/tray-seats-empty/live/imac-menu-seats.png`.
