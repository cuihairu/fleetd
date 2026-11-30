# MCP-SCHEMA-STALE acceptance — stale `fleetd mcp` servers fail visibly; `fleetd mcp stale` lists them

Date: 2026-12-01 · Job: j1796064588fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/MCP-SCHEMA-STALE.md`
Found by: IROH-007 acceptance (`docs/evidence/iroh-007/acceptance.md`, bug 2)

Commits on main (all pushed together):

| hash | what |
|------|------|
| edb115e | feat: stale mcp server exits with a hint, fleetd mcp stale lists servers older than the ledger |
| 2e08d18 | fix: mcp stale report reads the ledger version without migrating |

Binary on both ships at the end of the run: `fleetd 0.1.0+g2e08d18`
(work-runner serve pid 214373 under `fleetd.service`, NRestarts=0;
flagship serve pid 213316, single `serve`).

## Scope landed

1. `store::ledger::SchemaNewer { current, supported }` replaces the formatted
   `ensure!` in `run_migrations` (message text unchanged) plus
   `ledger::schema_newer(&err) -> Option<SchemaNewer>` — downcastable
   through the `with_context` wrapper `open()` adds. The refusal semantics
   of `migrate` are untouched.
2. `mcp_server::open_ledger()` wraps every ledger open in the MCP crate
   (18 call sites): on `SchemaNewer` it logs one stderr line, schedules the
   process exit (code 75, 500 ms after the call so the response is written)
   and the call sites answer `ledger_error_text(&e)` — the error plus
   "this MCP server was built for schema vN and cannot read vM: reconnect it
   (`/mcp` → fleetd → reconnect) so it restarts on the current binary".
   `cfg!(test)` never exits.
3. `fleetd mcp` startup probe `stale_at_startup()`: a newer ledger → one
   stderr hint, exit 75, nothing served. Every other open outcome (fresh
   host, other error) serves as before.
4. `fleetd schema` prints the integer this binary supports.
5. `fleetd mcp stale` (Linux, `/proc`): every `fleetd mcp` process — pid,
   schema probed through `/proc/<pid>/exe schema`, `--version` hash, age,
   cwd, exe link (replaced binaries show the kernel's `(deleted)`), verdict
   `STALE` / `current` / `unknown` (built before `fleetd schema`); stale
   rows first; exit 1 when any is stale. Probes run with `env_clear`, an
   empty `HOME` (no fleet.toml → an old build's unknown-subcommand fallback
   is usage + `status`, which bails "config required" before touching a
   host), an empty cwd, no stdin and a 3 s kill deadline. The report reads
   the ledger version through a raw connection (`db_schema_info`, no
   migrate) so it still describes a ledger that is newer than itself.

## Acceptance (task book §验收) — live-run.log

| # | item | result |
|---|------|--------|
| 1 | typed error | store test `downgrade_is_refused`: `schema_newer` hits through the context wrapper, message identical to the old text, `anyhow!("boom")` → `None`. |
| 2 | mcp exit paths | driven by `/tmp/mcp-stale-driver.py` against a **copy** of the ledger (`FLEETD_DB`) stamped v14: startup probe → exit 75, one hint line, 0 bytes on stdout; tool-call path (server started on the v13 copy, copy bumped to v14 after `initialize`, `tools/call seat_status`) → the tool answers the reconnect hint, process exits 75 after 0.5 s, stderr carries the exit line. |
| 3 | `fleetd mcp stale` live | real ledger v13: 27 running servers listed with `(deleted)` exe links, ages 3h–58h, cwds naming the seats; all `unknown` (pre-`schema` builds), exit 0; a server built from this change shows `13 … current`. Same scan against the v14 copy: that server is `STALE`, `1 stale, 27 unknown`, exit 1. Cross-check by git at the printed hashes: 37ba2dc (pre-meta), f6330fc v4, 542f783/f15bf71 v6, 1b216f1/975e256 v12 — the IROH-007 finding, now dated by the tool's own output. 0.57 s for 28 servers. |
| 4 | newer ledger, binary-side | covered by 2 (the copy stamped v14 is the only way to be "older than the ledger" with a current binary); the report's own newer-ledger case is item 3's second run. |
| 5 | tests + push | full workspace at head 2e08d18: `binaries=25 passed=427 failed=1 ignored=1` — the one failure is the pre-existing parallel-test race in `queue_snapshot::snapshot_tick_gates_on_time_and_writes` (process-wide write counter, documented in the test itself; 1 fail in 4 store runs tonight, passes alone and in the two earlier full runs tonight). Not touched by this change; logged as todo QUEUE-SNAPSHOT-TEST-FLAKE. |

## Not done / carried

- The 27 servers running now predate the exit behavior; they will keep
  answering `ledger error` until their sessions reconnect. Notified seats
  kode and falcon during IROH-007; the others have been dead for days.
- No auto-reconnect: a dead server is the host session's reconnect to do.
  Re-exec of the current binary was considered and dropped (loses the
  `initialize` state; depends on host behavior).
- `unknown` verdict is honest, not guessed: a binary without `fleetd schema`
  cannot say. The cross-check column is git, by hand.
- Work-runner deploy stalled ~6 min: CI load 72 on the host (see live-run.log
  "deploy stall"). Not a fleetd fault; recorded so the next reader does not
  chase it.
