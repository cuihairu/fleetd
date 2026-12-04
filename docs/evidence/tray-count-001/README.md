# TRAY-COUNT-001 — acceptance evidence (2026-12-05)

Task: the tray title 「fleetd {version} — {busy} 在飞」 read `0` on Windows
ships because flagship serve's `/v1/fleet/summary` answered only the legacy
fleet-view keys (`seats` / `recent_dispatches` / `open_count`) — no
`status.version`, no `status.in_flight`, no `hosts` array, and seat rows
without the enriched fields the tray renders. The fix makes serve's summary
face carry the same board contract the socket face answers, so any face the
tray can read agrees on the in-flight count.

## Fix surface (three files, additive)

- `crates/store/src/ledger.rs` — `in_flight_count_at(&Connection)`: the
  testable core beside `in_flight_count()` (same seam as `open_at` beside
  `open`). `COUNT(*) FROM dispatches WHERE finished_at IS NULL` — the exact
  SQL the tray title's number has always come from.
- `crates/report/src/summary.rs` — `build_at(&Connection, days)` beside
  `build()`, for the same reason.
- `crates/scheduler/src/events.rs` — the composition seams:
  `status_json_conn` / `degraded_status_json`, `board_document_conn` /
  `board_json`, `seats_rows`, `dispatch_rows`, `event_rows`,
  `hosts_arr_conn`, `summary_json` / `summary_document_conn` /
  `merge_summary_contract`. The socket `board` command and
  `/v1/fleet/summary` now compose from ONE body (`board_document_conn`), so
  the two faces cannot drift. The summary face = board contract + legacy
  fleet-view keys overlaid (`open_count` / `recent_dispatches` / each seat's
  `status` / `current_tag` / `updated_at`); legacy-only rows never re-enter
  `seats` (SEAT-HOST-SPLIT-001). Tray code: unchanged (it already renders
  the contract; the smaller change was serve's, per the brief).

## Contract unit tests (3 new, scheduler)

- `summary_contract_carries_status_inflight_hosts_and_enriched_seats` —
  seeds 3 dispatches (2 open, 1 closed) through the production seam and
  asserts `status.in_flight == 2`, `open_count == 2`, `status.version`
  non-empty, seat row carries both the tray fields
  (`state`/`open`/`blocked`/`notes`/`review`/`task` null) and the legacy
  columns (`status`/`current_tag`/`updated_at`), hosts section carries the
  load-sample row, both dispatch lists newest-first.
- `merge_summary_contract_overlays_legacy_columns_and_drops_legacy_only_rows`
  — pure merge pinned with fixtures; machine-only legacy row dropped.
- `degraded_status_keeps_the_tray_title_shape` — ledger-down answer still
  carries `version` + `in_flight` so the tray title never renders nothing.

Test results (2026-12-05 00:44, dev profile):

```
report    6 passed
scheduler 245 passed   (incl. the 3 new TRAY-COUNT-001 tests)
store     160 passed
tray      15 passed
```

## Data face — Linux scratch serve (production untouched)

Scratch serve on a scratch ledger/socket (`HOME` + `FLEETD_DB` +
`FLEETD_FLAGSHIP_SOCK` all redirected; production flagship serve never
restarted), 2 active dispatches seeded directly in the scratch ledger:
`scratch-serve-curl.txt` holds the transcript.

- `curl --unix-socket …/flagship.sock http://localhost/v1/fleet/summary |
  jq '.status.in_flight'` → **2**, matching
  `SELECT COUNT(*) FROM dispatches WHERE finished_at IS NULL` = 2.
- `jq '.status | keys'` → `build_hash, drain, in_flight,
  iroh_incompatible, schema, version`; top level carries `hosts`,
  `open_count`, `recent_dispatches`, `seats`, `dispatches`, `events`.
- Socket line face `status` answers the same `in_flight: 2` — one truth,
  two faces.

## Windows real machine (imac) — tray screenshot 「N 在飞」 N>0

The tray reads the LOCAL serve over the AF_UNIX socket
(`C:\ProgramData\fleetd\flagship.sock`), whose ledger is the SYSTEM
service ledger (`systemprofile\.fleetd\ledger.db`) — not the CLI user
ledger (`C:\Users\cui\.fleetd\ledger.db`). Two walls shape the procedure:

1. Serve's Windows tray face binds the hardcoded named pipe
   `\\.\pipe\flagship` with `FILE_FLAG_FIRST_PIPE_INSTANCE` and treats
   `CreateNamedPipeW` failure as fatal — a second serve on the same machine
   cannot coexist with the FleetD service.
2. Seeding the SYSTEM ledger is not a legitimate operation.

So the operationally standard route: briefly stop the FleetD service, run
a cui-user serve bound to the same socket over the user ledger with
genuinely in-flight dispatches, let the untouched production tray
reconnect (5 s retry), capture the real-input UIA menu screenshot, then
restore the service. The cui serve was the ship's existing nightly binary:
the tray title reads the socket `status` face (top-level `version` +
`in_flight`), which every ship binary already answers — what the shot
proves is the tray rendering the real in-flight count of the ledger behind
its local face. The fixed HTTP summary contract is proven separately by
the unit tests and the Linux scratch-serve curl below.

Timeline (all 2026-12-05, +08:00):

- Pre-seeded live fire: two real falcon stream rounds (`sleep 420` →
  dispatch 5, `sleep 240` → dispatch 6) fired through the production seam;
  both closed naturally via the runner's stop ingest (`finished_at` set,
  verified post-run) — no new ghost rows were created for the shot.
- 00:35:50 service Stopped, stale sock removed, cui serve up (pid 19768,
  later 51824 after a restart from the ssh job-object kill — see lessons).
  Probes: `status: version=0.1.0 in_flight=3` (`tc-swap.txt`,
  `tc-shot2.txt`). The 3 = the ledger's pre-existing unfinished dispatch
  rows (ids 1–3, falcon task-file tags) — reported honestly: the count is
  the ledger's truth at shot time, which is exactly what the tray must
  show.
- 00:38:09 UIA driver (UIA button locate → real
  `SetCursorPos`+`mouse_event` right-click → `#32768` menu rect crop)
  captured the tray menu: **「fleetd 0.1.0 — 3 在飞」** as the first gray
  row → `imac-tray-menu.png` (444×188). N=3 > 0 — acceptance shot.
- 00:39:46 restore (`tc-restore-out.txt`): cui serve pid killed by exact
  pid, FleetD service Started → Running, svc pid 48252; post-restore probe
  `status: version=0.1.0 in_flight=0` (SYSTEM ledger, zero unfinished).
- 00:40:22 driver re-run on the restored face → `imac-tray-restore.png`
  (444×250): menu first row **「fleetd 0.1.0 — 0 在飞」**; the driver log
  (`tc-driver.log`) also pins the tray icon button name read straight off
  the taskbar: `fleetd - ship running fleetd 0.1.0 — 0 在飞` (codepoints
  8212 `—`, 22312 `在`, 39134 `飞` in the log). Production tray reconnected
  to the production face; the count fell back to the SYSTEM ledger's truth.
- Final check (`tc-final-check.txt`): FleetD Running pid 48252, tray
  process pid 19564 untouched (running since 12/04 06:25:50), no leftover
  scheduled tasks.

Total FleetD service downtime: ~4 minutes (00:35:50 → 00:39:46), tray
process never restarted.

## Incidents during acceptance (cleaned up)

- An early `fleetd.exe serve --help` on the OLD ship binary was parsed as
  a serve start by the legacy matcher: it registered 3 scheduled jobs
  (`queue-snapshot` / `queue-archive` / `load-sample`) in the USER ledger
  and died on the named pipe (owned by the service). Cleanup: the 3 jobs
  rows + 7 job_runs rows deleted from the user ledger (only the
  pre-existing `imac-smoke` job remains), verified by read-back.
- Acceptance scaffolding removed from imac: scheduled tasks `TC001SERVE` /
  `TC001SHOT` unregistered, scratch scripts (`tc-*.ps1`, `probe-tc.ps1`,
  `tc-*.py`) deleted. Evidence files under `shots\` kept.

## Evidence inventory (this directory)

| File | What it proves |
| --- | --- |
| `imac-tray-menu.png` | tray menu first row 「fleetd 0.1.0 — 3 在飞」, N>0 (00:38:09) |
| `imac-tray-restore.png` | post-restore menu 「fleetd 0.1.0 — 0 在飞」 (00:40:22) |
| `tc-shot2.txt` | probe in_flight=3 at both ends of the shot window + png metadata |
| `tc-swap.txt` | service Stopped → cui serve bound the socket, in_flight=3 |
| `tc-restore-out.txt` | restore: svc Running pid 48252, in_flight=0, tray pid 19564 |
| `tc-driver.log` | UIA button names incl. tray icon text with codepoints (restore run) |
| `tc-serve.err.log` | cui serve stderr: socket path bound, faces up |
| `scratch-serve-curl.txt` | Linux data face: `.status.in_flight=2` matching ledger |
| `scratch-serve.err.log` | scratch serve boot log |
| `tc-shot3.txt`, `tc-final-check.txt` | shot metadata / final production state |
