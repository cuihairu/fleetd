# FLEET-FLEETVIEW-001: seat-to-machine map (2026-12-04)

Ticket todo.md line 172. Acceptance (verbatim): 任一时刻跑 `fleetd fleet map`，3 秒内出全机器任务分布，与 ledger.db 实况一致。

## What was built

1. **Schema v22** (`store::ledger`): `seats.machine TEXT` added with a
   backfill of the ledger-owning host name (every row of a ledger was
   written there, so the local host is the only fact the migration can
   assert). `ledger::set_machine(seat, machine)` stamps ownership;
   bootstrap (both tmux and stream channels) and every fire path
   (`seat fire` tmux, `seatstream::fire`, `seatstream::fire_queued`) call
   it with the local registered host name.
2. **`fleetd fleet map`** (`report::map`): machine → seats / in-flight
   (open dispatches) / queue (claimed|delivered|review rows) / load
   (latest LOADGUARD sample + gate + age). Aggregates the self ledger plus
   every pulled ship snapshot under `~/.fleetd/ships/*.db` (same set
   `fleet status` reads), merged by machine name — same machine from two
   ledgers sums, the self ledger's load sample wins.
3. **`GET /v1/fleet/map`** (scheduler events face): the same answer as
   JSON for the board, gated by `read_face_peer` like `/v1/fleet`; the
   generic `/v1/fleet` arm now excludes the path (summary's pattern).

Legacy ship snapshots (pre-v22, no machine column / no task_queue) degrade
per query instead of failing the map: `from_snapshot` counts their seats
under the ledger owner, skips metrics the snapshot cannot answer (the real
`~/.fleetd/ships/work-runner.db` is exactly this shape — an empty v1-era
pull — and surfaces as a 0/0/0 row, honestly).

## Acceptance (live, prod-copy rig)

Production ledger untouched throughout: the v22 open happens on a
`.backup` copy (`sqlite3 -readonly ~/.fleetd/ledger.db ".backup ..."`);
production serve (release binary, pid 360907) stayed on v21 and running
(`cli-map.txt`, `serve.log` are the raw outputs).

- `FLEETD_DB=prod-copy.db fleetd fleet map`:
  ```
  MACHINE  SEATS INFLIGHT QUEUE  CPU%  MEM% DISK% GATE AGE
  coding       9       64     1  53.0  21.0  89.0 open 13s
  work-runner  0        0     0     -     -     -    -   -
  ```
  **0.017 s** wall (acceptance: < 3 s). The copy migrated v21 → v22 on
  open and all 9 seats read `machine=coding`.
- Consistency vs direct SQL on the same copy: seats `SELECT machine,
  COUNT(*)` = 9 ✓; open dispatches `finished_at IS NULL` joined through
  `seats.machine` = 64 ✓; held queue rows (`claimed|delivered|review`) =
  1 review ✓.
- `GET /v1/fleet/map` on a scratch serve (scratch HOME + DB copy,
  `--http --port 3817 --no-agent --no-iroh --no-tmux-hooks`, tmux PATH-
  wrapper isolated): `{"machines":[{"machine":"coding","seats":9,
  "inflight":64,"queued":1,"load":{...,"gate":"open","age_secs":38}}], ...}`
  — isomorphic to the CLI. `/v1/fleet` and `/v1/fleet/summary` unchanged
  (the exclusion keeps the generic arm from swallowing the new path).

## Gates

- Workspace 822 passed / 0 failed with a scratch `FLEETD_DB`.
- New tests: migration v22 backfill + `set_machine` no-invent (store),
  from_ledger grouping / merge sums / JSON shape / legacy-snapshot
  degradation (report).
- i18n gate rc=0 (run after `git add`).
- Deployment note: any binary with this commit bumps its ledger to v22 on
  first open; the flagship serve restart window must land together with it
  (same window as AUTO-DISPATCH-001 in-serve wiring), until then the
  running v21 serve keeps refusing nothing — the v22 write happens only
  when the new binary opens the ledger.
