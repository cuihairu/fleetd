# TRAY-HEALTH-001 acceptance (job j1796249938fleetd, 2026-12-03)

Scope: H1 seat health model + `/v1/health`, H2 board Health tab, H3 tray
seat list with detail + attach, two-level seat queue. HEAD = 7be7926
(b41d773 → b09bc36 → 63ba636 → 7be7926), branch worktree-health-batch,
all pushed to origin.

## Test gates

- workspace: `cargo test --workspace` → **676 passed, 0 failed**
  (workspace-tests.log); scheduler crate alone: 178 passed.
- tray under wine64 (windows-gnu build, real win32 menu APIs):
  **21/21** (wine-test-tray.log), incl. `build_menu_with_seats_nests_
  detail_and_attach` asserting the HMENU tree (seat rows → per-seat
  submenu with 查看详情 / attach ids).
- i18n gate: 0 CJK comment hits (i18n-gate.log); tray label strings
  stay Chinese per convention.

## H1 — health model (production flagship)

Deploy: worktree release build at clean HEAD, snapshot → atomic swap →
systemctl --user restart (deploy.log). Ledger schema 17 → **18**
(seat_queue). Post-restart, over ~/.fleetd/flagship.sock:

- `GET /v1/health` → HTTP 200, HEALTH-VOCAB-001 words only:
  dead=12 busy=6 idle=57 across 75 seats; alerts seat.dead=12,
  seat.idle.blocked=27 (full body: health-live.json).
- socket line `seat fleetd` → detail JSON with presence-gated live
  tmux pane capture (seat-fleetd.json).
- board / html carries the Health tab markers.

Vocabulary note: commits b41d773..63ba636 initially used
healthy/degraded/stale; user's same-day HEALTH-VOCAB-001 decision
mandates ALIVE/IDLE/BUSY/STUCK/DEAD — commit 7be7926 remaps the model,
board and tray (gate red is a reason/banner, never a seat word).

## H3 — tray live fire (imac, real Windows)

- tray.exe (windows-gnu release, HEAD) installed at
  C:\Users\cui\.fleetd\tray.exe; sha256 (tray-exe-sha256.txt)
  matched on both ends before start; running in interactive
  session 5 (PID 5892).
- UIA driver (driver-menu.ps1, run via schtasks /IT — host_ps1 lands
  session 0 and cannot see interactive windows): found FleetdTrayHost
  hwnd 855350 in session 5; PostMessage(WM_APP+1, RBUTTONUP) reached
  the tray and a #32768 menu window was created anchored to the tray
  corner (rect 2342,18→2560,108, tray-host taskbar is at top).
- Menu pixel crop came back blank: a synthetic PostMessage menu opens
  and dismisses instantly (no input focus); the lingering hidden
  #32768 keeps a stale rect. The rect size (~4 rows) is itself
  evidence: the menu was the base menu, because imac's local flagship
  predated the health face — its `health` line answered
  `unknown command (status|summary|seats|dispatches|events|board)`
  (imac-livefire.log), i.e. the designed graceful degradation. Full
  desktop shot: tray-health-full.png.
- Serve upgrade on imac: fleetd.exe (windows-gnu release, HEAD,
  sha256 f6c45d39162d…) transferred over LAN HTTP, hash-verified,
  FleetD service restarted → `health` line now answers
  `{"alerts":[],"generated_at":…,"seats":[],"self_host":"local"}`.
  seats=[] is correct: imac runs no local seat agents, its own ledger
  has no seats — the 75-seat live data lives on flagship. imac's
  ledger is now schema v18, so the new serve is forward-pinned (the
  .bak binaries remain for emergency rollback only).
- driver-shot.ps1 (second screenshot pass) did not land (task push
  returned no output) — first driver's full-desktop PNG is used.

## Honest residuals

- No pixel screenshot of the open seat menu on real hardware: the
  synthetic-input menu dismisses before capture (see KB lesson
  tray-uia-click-acceptance.md). Menu structure is pinned by wine
  HMENU tests; the live machine proves the message path and window
  creation; the data path is proven against flagship's live
  /v1/health with 75 real seats.
- Seat detail panel and attach were exercised at test level (wine +
  unit); not clicked live on imac (empty local seat list by design).
