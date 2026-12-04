# FLEET-DASH-002 acceptance — web board completion

Commit `26ae57b` (branch `gateway-forward`, pushed to `main`).
CI: windows build run `47295630332` success, dist/linux-gnu `47295630411` success.
Local gate: `cargo test --workspace` 822 passed / 0 failed,
`python scripts/ci/check_no_cjk_comments.py` clean after `git add`.

## Ticket scope, where it landed

| # | ask | state |
|---|-----|-------|
| ① | seat attach read-only stream panel (desktop wide + phone narrow) | already present — `SeatStreamView` (SSE tail 200 + follow), landed with SEAT-CHANNEL-STREAM slice 3 |
| ② | queue / task view (list, claim, evidence link) | already present — `TaskTable` (active + filters + evidence chain) |
| ③ | write ops behind DASH-AUTH-001 (read-only until decided) | red line held: board issues no write face; all views read-only |
| ④ | public face keeps basic auth + limit_req | configured (nginx), untouched here |

This ticket's own contribution is the board consuming
**FLEET-FLEETVIEW-001**: a `Machines · task distribution` table at the top
of the machines view — one row per machine (seats / in flight / queue /
cpu / mem / disk / gate / sampled) plus a fleet totals row, fed by
`GET /v1/fleet/map` (same shape as `fleetd fleet map`). Row greyed when
the load sample is >600 s old, `-` instead of a fake zero when a machine
has no sample. Phone cut (<=480 px) drops the load columns.

Side fix found while instrumenting the render: every page load 404'd on
`/favicon.ico` (the serve has no static face for it). `dashboard/index.html`
now carries an inline data-URI SVG favicon; the board renders with 0
console errors.

## Asset pipeline (verified, then changed)

`dashboard/` is Vite + React + `vite-plugin-singlefile`;
`npm run build` -> `dist/index.html` -> copied to
`crates/scheduler/src/dashboard.html` (embedded via `include_str!`).

1. Before touching source: `npm ci && npm run build` reproduced the
   committed `dashboard.html` **byte-identical** — the toolchain that
   produced the committed artifact is trusted.
2. Feature change made in `dashboard/src/*`, rebuilt, bundle copied over.

## Live render verification

Headless Chromium (`playwright-core` + cached chromium-1255), board served
by a **scratch** `fleetd serve` on port 3818 pointing at a read-only
`.backup` copy of the production ledger — the live ledger and the live
serve were never opened by this work. See `render-check.mjs`, `reqlog.mjs`,
`render-panel.txt`, `reqlog.txt`, `serve.log`.

- desktop 1280: panel renders the `coding` row
  (`9 / 64 / 1 / 4.3% / 19.9% / 89.0% / open / 41s`) + totals row,
  `rows=2 errors=0`.
- phone 390: visible columns are exactly
  `["machine","seats","in flight","queue"]`.
- faces: `/`, `/v1/fleet/map`, `/v1/fleet/summary`, `/v1/load`,
  `/v1/machines`, `/v1/queue`, `/v1/resources`, `/v1/routes` all 200.
- console: 0 errors / 0 pageerrors (after the favicon fix).

Numbers cross-checked against direct SQL on the ledger copy:
seats=9, open dispatches=64, review queue rows=1 — matches the panel.

## Notes carried forward

- Schema v22 is a serve-restart coordination event: the running production
  serve predates it and keeps working (migrations are additive); the new
  column simply stays unbackfilled there until it is restarted.
  See `~/.claude/kb/fleetd-gw/lessons/schema-bump-needs-serve-restart-window.md`.
