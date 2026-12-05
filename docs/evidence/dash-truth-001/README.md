# DASH-TRUTH-001 — dashboard truth fixes (2026-12-05)

User order: "dashboard 需要花时间对状态，很多状态都是错的，不可用". Four
measured lies, four fixes, curl before/after per face. Code on `main`:
3bf2eb1 (①), 9d24f0a (②), eb94ea9 + 915d035 + 89921eb (③),
ee604e2 (④). Deployed 16:24–16:29 via `install` + `systemctl --user
restart fleetd.service` (health 200, ~5–9 ms).

## ① routes probe semantics — commit 3bf2eb1

**Before.** `/v1/routes`: dev `down`, istoreos `down`, work-runner `down`,
while `ssh dev echo ok` answered `ok` and dev had no fleetd process
(worker machine — `pgrep fleetd` = 0 by design). Root causes, both in the
liveness plumbing:

- the infra roster was hard-coded `{local, work-runner, imac}` —
  dev / istoreos / cuihaitao / openclaw had no probe row at all;
- work-runner was probed with `pgrep fleetd`, a serve-host semantic
  applied to worker machines;
- `route::resolve` requires `agent_seen`, and worker machines (no agent
  events, no iroh endpoint) can never produce it.

`infra-watch.json` before: `{"flagship-binary":"up","local":"up","imac":"up","work-runner":"down"}`.

**Fix.** Roster = fleet.toml hosts minus self (pure `roster_from`, test
pinned), probed by plain ssh echo (reachability, not process lists);
`route_state::facts_with` counts a fresh probe as a sighting for hosts
no agent talks about. `SshProcess`/`WindowsService` probe kinds and
`parse_sc_query` removed (the only consumer was this roster).

**After.** `fleetd infra-check` (new roster) then `/v1/routes`:

```json
{"coding":"local","cuihaitao":"direct","dev":"direct","imac":"direct",
 "istoreos":"direct","openclaw":"direct","work-runner":"relay"}
```

dev and istoreos read `direct` (ssh alive), work-runner reads `relay`
(its ssh genuinely times out — the old `down` was right for the wrong
reason). cuihaitao's first probe raced a transient failure and wrote
`infra_down`; the immediate re-probe answered `ok` and the next 5-min
round flips it back. `flagship-binary` reported "running a replaced
image" — true: six old fleetd processes still hold pre-deploy images.

## ② seats double truth — commit 9d24f0a

**Before.** `/v1/fleet` (and its alias `/v1/seats`) rows carry presence
states (active/queued/thinking — the same source the health face
classifies). But the `/v1/fleet/summary` overlay
(`merge_summary_contract`) collapsed each row's state to
`running = current_task.is_some() || row.state == "busy"` — and the
presence vocabulary never emits `busy`. Every stream seat mid-turn
collapsed to idle: the board's seat histogram read
`{idle:67, gone:12, dead:6, active:2}` with zero running while turns
were actually flying.

**Fix.** The merge counts the presence run words
(`active|queued|thinking`, plus `busy` kept for safety); gate stays its
own column from the seats table. One truth per column: run state from
the presence table, gate from the seat-control gate.

**After.** `/v1/fleet/summary` seat states: `{idle:72, gone:12,
running:3}`, including:

```
seep | state running | gate disabled | task /tmp/next2-seep.md
```

— a disabled gate and a live turn rendered independently, the exact
separation the task book asked for.

## ③ dead rows counted as in-flight — commits eb94ea9, 915d035, 89921eb

**Before.** Two piles:

- `tasks` table: 95 rows `dispatched`, 76 of them over 24 h (coding 37,
  cuihaitao 13, imac 15, openclaw 30). The BOARD-R3 reaper
  (`close_stale_tasks`) existed, but its only resident driver was the
  machine-pool tick, which idles when no machine jobs flow.
- `dispatches` table: 32 rows with `finished_at IS NULL` — 1 genuinely
  active plus **31 `state='done'` rows whose finish stamp never landed**
  (oldest 2026-11-27). Both `in_flight_count_at` and the per-seat
  current_task lookup key on `finished_at IS NULL`, so the board read
  "32 在飞" while one row flew.

**Fix.** Serve runs a resident reap pass every 15 min
(`scheduler::reap::watch_forever`): quiet-log rows (>6 h, the task
book's horizon) and unsignalled rows past a 48 h hard age stamp
**skipped** (the reaper never saw a finish report — it must not write
`done`), and a normalize pass stamps finished dispatch rows missing
their `finished_at`. Commit 89921eb adds the field-discovered third
no-signal shape: every zombie group's repo log had been deleted by
scratch cleanup, the probe answered without an age, and no-signal never
closed — a missing/unreadable log now follows the same hard-age rule as
an unreachable host.

**After.**

```
tasks:      dispatched 95 → 30 (0 of them over 48 h), skipped 13 → 78
journal:    "reap: closed 36 dead task row(s), stamped 31 missing finish(es)"
in_flight:  32 → 1
```

The 30 remaining dispatched rows are all inside the 48 h hard age with
fresh or unknown signals — they close as their logs age past 6 h. That
is the reaper working, not a residue.

## ④ /v1/host drilldown — commit ee604e2

**Before.** App.jsx line 166 polled `/v1/host/<name>` for the per-host
drilldown (HostView). Measured reality recorded honestly: on loopback
the drilldown answered 200 and only bare `/v1/host` 404'd — but the
user hit it as a broken 404 face on their board path, and the machines
tab already carries the same facts from `/v1/load` + `/v1/machines` +
`/v1/resources` + `/v1/routes`. Deleted per order.

**After.** HostView removed, machine cards stop pretending to be
clickable, the machines tab always renders the overview grid. Served
page grep: `v1/host refs: 0` (before: 1).

## Deploy note

Production binary lives at `target/release/fleetd` (the unit's
ExecStart). Rebuilt in the scratch target dir
(`CARGO_TARGET_DIR=target-dashtruth`), installed with `install -m 755`
(a plain `cp` over the running binary fails with "Text file busy"),
then one `systemctl --user restart fleetd.service`. Backups:
`/tmp/fleetd.bak-dashtruth` (pre-task binary).
