# FLEETD-DASHBOARD-002 acceptance evidence

Date: 2026-11-30. Live run on this seat, isolated env (`/tmp/srcq-live`,
its own ledger seeded by the SRCQUEUE-001 live pass), serve on
127.0.0.1:3791 (`--no-scheduler --http`), debug binary rebuilt from this
head (include_str! picks up the new page only after `cargo build` —
first curl after an edit served the stale page; rebuild before judging).

## ① `curl /` returns 200 with the five blocks

- `curl -s -o index.html -w "%{http_code} %{size_download}B"` →
  **200, 17383B**.
- grep over the served body: 机器 · 在线矩阵 / 任务队列 · 管道 /
  派单（in-flight / 仓库 · 批次进度 / 异常区（死信 / REFRESH_MS = 30000 /
  viewport meta — all present.
- New read faces live: `GET /v1/queue` → counts {delivered 8, review 2,
  done 1, failed 12} + active rows + dead rows + summary; `GET /v1/load`
 → per-host latest sample + gate word.

## ② Browser screenshots, both breakpoints

- `dashboard-1280.png` (1280×800) and `dashboard-375.png` (375×812),
  playwright chromium headless against the live serve.
- 1280px: header shows 每 30s 轮询 · 数据时间 …; machine matrix row
  `local` with the OPEN gate chip; queue pipeline chips delivered 8 /
  review 2 / done 1 / failed 12 + the active table; seat grid.
- 375px: machine row collapses to dot|name|gate (fact cells hidden by
  the ≤640px rule); pipe chips wrap; tables stay inside the viewport.

## ③ Data consistency vs CLI (3 spot checks, same ledger)

1. load meters: CLI `fleetd load` → `local 8.6 24.9 61.0 OPEN` ==
   `/v1/load` → 8.6 / 24.9 / 61.0 open == dashboard chip OPEN.
2. queue counts: CLI `fleetd queue list` (active face) delivered=8
   review=2; sqlite `SELECT status,count(*) FROM task_queue GROUP BY
   status` → delivered 8 / done 1 / failed 12 / review 2; `/v1/queue`
   counts identical; dashboard chips identical.
3. gate words: CLI `fleetd status` GATE column (`local OPEN`) ==
   `/v1/load` gate word == dashboard gate chip.

## ④ Tests + commit

- `cargo test --workspace` all green (0 failed across every crate).
- Live bug the screenshots caught: the first render() destructured six
  slots but tick() fetched five endpoints (/v1/load missing) — slots
  misaligned, events=undefined threw, header stuck at "connecting…",
  and the machine matrix lost its gate data. Fixed by fetching
  /v1/load and destructuring one slot per endpoint.
- Committed with explicit paths (sibling seats have dirty .rs files —
  never `git add -A`) and pushed; DECISIONS D-13 records the design.
