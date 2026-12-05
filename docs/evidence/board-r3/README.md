# BOARD-R3 evidence — orphan order close-out (job-done callback + reconcile reaper + backfill)

Taskbook: `/tmp/board-r3.md`. Field problem: `tasks` rows stopped at
`state='dispatched'` forever — production census found 334 dispatched rows,
only 1 done — so every later "what is actually running" question inherited a
lying ledger. The fix closes a dispatched row the moment the turn ends, with
a slow-path reaper and a one-shot backfill for the mountain already there.

## 0. The table correction (read this before the rest)

The taskbook said "回填现 ledger active 单" and named `dispatches.state=done`.
The census proved the orphans are NOT there:

| table | rows | role |
|---|---|---|
| `tasks` | 334 `dispatched`, 1 `done` | one row per dispatched order — the real mountain; BOARD-R1's evidence already flagged `tasks.state` stuck at `dispatched` |
| `dispatches` | 4 active (3 live turns + 1 croupier orphan) | seat turn records, closed by the stop-hook ingest |

So the root fix targets `tasks`. `dispatches` already has a lifecycle and was
left alone. Nothing else in the taskbook changed meaning.

## 1. What was built

- **Unified job id** (`{epoch}-{repo}`, pre-generated in `dispatch()` /
  `dispatch_legacy()`): one id now names the `tasks` row, the machine Job
  (was `j{epoch}`), the shipped watcher's `-JobId` argument, and the
  job-done callback body. One id closes both the tasks row and the adopt
  registry row.
- **Fast path — completion callback**: windows headless launches now ship a
  second script (`fleetd-<repo>-done.ps1`) next to the launcher. The
  launcher WMI-creates it with `-ClaudePid <pid> -JobId <id>` right after
  creating claude; the watcher polls the pid (10 s, 24 h deadline) and POSTs
  `{job_id, seat, exit: null}` to `/v1/machines/job-done`. Flagship URL from
  `$env:FLEETD_FLAGSHIP_URL`, falling back to the FleetD service registry
  env (`HKLM:\...\Services\FleetD\Environment`) — production imac reads
  `http://192.168.5.188:3790` from there. No URL → watcher exits 0, the
  reaper owns the close. Exit is null because a WMI-created process's exit
  code is not retrievable after exit; the signal is the disappearance.
  POST failure is swallowed — the reaper fallback owns it.
- **Endpoint** `POST /v1/machines/job-done` (scheduler/events.rs): closes
  exactly the row `tasks.id == job_id` whose state is `dispatched`
  (`close_task_done` — review/done/active untouchable, exactly-once),
  releases the adopt registry entry, stamps a `job-done` audit event.
- **Slow path — reconcile reaper**: the serve tick (after BOARD-R2's
  `adopt::reap_quiet`) runs `close_stale_tasks`: rows dispatched older than
  `STALE_DONE_SECS` (900 s; taskbook's 15 minutes — deliberately wider than
  R1's 180 s idle rule because a wrong done buries a row) grouped by
  (host, repo); one log probe per group; a quiet group log closes all its
  rows. No signal (unknown host, unreachable, missing log, unreadable
  mtime) never closes. `kind='exec'` rows are exempt.
- **One-shot backfill** `fleetd job backfill [--dry-run]`: same rule over
  the whole ledger (limit 5000), prints what it would close or closes and
  prints each id, then stamps one `job-backfill` audit event.
- **Admission decision** (recorded in the seat KB
  `decisions/board-r3-job-done-admission.md`): capability-by-knowledge.
  With `FLEETD_RELAY_TOKEN` configured the Authorization header must carry
  it; production flagship has no token configured (verified via
  `/proc/<pid>/environ`), so callbacks are admitted and the write's own
  narrowness is the guard — it can only flip an exact existing
  `dispatched` tasks row to `done`.

## 2. Tests (local cargo test, post-final code state)

- `fleetd-core` lib: **300 passed, 0 failed** (R3 adds
  `close_stale_tasks`/reaper constants tests through core's watchers and
  `watcher_ps1_carries_the_id_the_uri_and_no_cmd_expansion`).
- `store` lib: **164 passed, 0 failed** (R3 adds exactly-once close guard,
  grace/state/limit filtering, and the grouped quiet-close test with a warm
  and a ghost group kept open).
- `scheduler` lib: **245 passed, 0 failed** (see §6 for the TMPDIR caveat).
- Workspace `cargo test`: **30 suites, 863 passed, 0 failed, 0 compile
  errors**.

## 3. Rig end-to-end (scratch HOME + scratch DB, port 3899)

Seeded two dispatched rows and an aged log (`touch -d @NOW-1500`), then:

- Serve tick closed the quiet row: `tasks: stale-completed closed:
  100-stale-a` in serve output; ledger row flipped to `done` with
  `finished_at` stamped; the warm log's row stayed `dispatched`; a row
  whose host log is missing stayed `dispatched`.
- `POST /v1/machines/job-done` with the second row's id:
  `{"ok":true,"closed":true}`; replay returned `closed:false` (exactly-once
  visible on the wire); an unknown id returned `closed:false`. Adopt
  registry `running` count dropped 1 → 0 on the callback. `events` table
  carries the `job-done` rows with `closed=` in the note.

## 4. Live fire on imac (real windows machine route)

`/tmp/b3probe.md` dispatched to imac after gating `dev` out of the pick
(dev has no claude, 127s every attempt; route hysteresis does not apply in
CLI dispatch — `seat disable dev` → dispatch → `seat enable dev`, gate
restored to ALLOWED afterwards):

- Ledger row `1796434671-kode` created (the unified id, both faces show it).
- Launcher receipt: `LAUNCH-OK 44164`; watcher shipped alongside at
  09:38:26 (`fleetd-kode-done.ps1` in the imac scratch).
- ADOPTED with `running=8` (pre-existing seats included).
- The probe turn answered `B3-PROBE-001 ok` in the seat log.
- After the turn: watcher gone (`WATCHER-NOT-RUNNING`), claude pid gone
  (`CLAUDE-GONE`) — the watcher fired its POST or died trying; with the
  production flagship still on the old binary the POST 404s (§5) and the
  row closes via the reaper/backfill once the log ages past 900 s.
- `fleetd job status 1796434671-kode` read the fresh log as running before
  the turn ended — the R1 face and the R3 fast path tell one coherent
  story about the same row.

## 5. Production backfill (read-only census + sanctioned CLI write)

- Dry run: **334 rows scanned, 93 (host, repo) groups**.
- Real run: **CLOSED 206** (imac + work-runner groups whose logs read
  quiet past 900 s), one `job-backfill` audit event stamped.
- **128 left open, honestly**: groups whose host is not a known machine
  (seats-as-hosts like coding/cuihaitao/openclaw), logs already cleaned by
  the 24 h scratch cleanup (no signal → never close), and the kode group
  still warm behind the live probe.
- Post census (read-only `sqlite3 file:...?mode=ro`):
  `dispatched 334 → 130`, `done 1 → 207`, `finished_at` stamps verified.

## 6. Honest notes

- **Go-live gate**: the production flagship serve still runs the pre-R3
  binary, so watcher POSTs 404 until the next sanctioned flagship update
  (user window) — same precedent as VAULT-004 / AUTO-DISPATCH / BOARD-R2.
  The serve-tick reaper (also new, also go-live-gated) plus the executed
  backfill close the gap meanwhile. The "probe done within 5 minutes"
  acceptance leg is therefore go-live-gated, not failed.
- **TMPDIR hazard found while testing**: `cargo test -p scheduler --lib`
  failed 244+1 with `Text file busy` in
  `the_runner_reports_its_attempt_on_the_real_path` — this session's
  `TMPDIR` points into the shared hermes scratch, where the scratch pruner
  and other seats' turns churn while the suite execs its fake-claude
  scripts. With a private `TMPDIR` the same suite is 245/0. Not caused by
  R3's diff; recorded as a seat KB lesson (pin TMPDIR for suite runs).
- **pkill self-match hazard, 3rd bite**: tearing down the rig, a
  /proc cmdline scan killed its own shell (exit 144) because the pattern
  matched the scan loop's own command line. The rig serve was already
  dead; no damage. Rule restated in the KB: match `/proc/<pid>/exe` or
  exclude the current shell pid.
- The backfill audit for THIS run is the captured CLI transcript above +
  the stamped `job-backfill` event; the transcript is conversation
  evidence, the event row is in the production ledger.
