# Incident 2026-12-01/02 — flagship serve down 3 h 53 m (production ledger at schema v14, every binary at v13)

Not a dispatched job: written by the `fleetd` seat while closing GATEWAY-FORWARD-001, because the
flagship it depends on was found down. Nothing in git changed to cause or to fix it; the fix was a
binary swap plus the usual `systemctl --user restart fleetd`.

## What happened

| time (CST) | event |
|---|---|
| 12-01 20:08–20:14 | TOOLENV-001 WIP in the main checkout, uncommitted: `m14_tool_env` migration + `SCHEMA_VERSION` 14 in `crates/store/src/ledger.rs`, `crates/store/src/toolenv.rs`, `crates/toolenv/`. |
| 12-01 21:24:16 | a binary built from that tree runs against the default ledger (`~/.fleetd/ledger.db`) and migrates it to v14 (`meta.schema_history`: `{"version":14,"description":"tool_env: recorded toolchain scans per host (TOOLENV-001)","applied_at":1796131456}`). The `tool_env` table exists from here on. |
| 12-01 21:24:32 | the running serve (image `gc27a052`, schema 13) fails every ledger open from now on: scheduler, presence, load tick, iroh liveness, dashboard (`/v1/fleet`, `/v1/queue` → 500). `/v1/iroh` (discovery, no ledger) keeps answering, so ships never noticed. |
| 12-01 22:49:05 | the serve's 6-hourly self-update tick: `fleetd selfupdate: update failed, rolled back: cannot reach origin: fatal: 'origin' does not appear to be a git repository` — `check()` ran `git ls-remote` in the unit's cwd (no `WorkingDirectory`, so `$HOME`), and `auto_tick()` treats that as a failed update and copies `fleetd.bak` over the active binary. Result: `target/release/fleetd` = the 07:44 v13 build (`g8a48f9d`); the serve kept running its old image. The same tick had logged "update failed AND rollback failed" on 11-30 04:13 and 23:14 (no `.bak` then): it has never succeeded. |
| 12-02 00:5x | found during GATEWAY-FORWARD-001: `cargo test --workspace` red on `webhook::tests::foreign_repo_answers_403_even_when_signed` (500 "ledger unavailable"), then `/v1/fleet` 500 and the journal wall of "schema version 14 is newer than this fleetd supports (13)". |
| 12-02 01:14:53–01:17:04 | `cargo build --release --locked -p fleetd` in `/tmp/i18n/fleetd-14` (= `1f2318a` + the TOOLENV-001 working-tree files, the only v14 there is) → `fleetd 0.1.0+g1f2318a`, `schema` 14 (`build.log`). |
| 12-02 01:17:38 | `restore.sh`: every old binary copied to `~/.cache/fleetd-incident-20261202/` (nothing deleted), the v14 build installed as `target/release/fleetd` **and** `target/release/fleetd.bak` (a v13 `.bak` would have come back at the next tick, 04:49), `systemctl --user restart fleetd` (`restore.log`). |
| 12-02 01:17:39–01:19:14 | serve up: `fleetd serve: config /home/cui/.fleetd/fleet.toml`, 30 seats reconciled, 30 scheduler jobs run, zero errors; `/v1/fleet`, `/v1/queue`, `/v1/routes`, `/v1/iroh`, `/v1/host/work-runner` all 200; liveness from work-runner (01:17:51), openclaw (01:18:39), cuihaitao (01:19:14), `via=direct` (`journal-excerpt.txt`). |

Outage: 21:24:16 → 01:17:38 = 3 h 53 m 22 s. No ledger row was edited by hand; the ledger stayed at
v14 throughout (`ledger-meta.txt`).

## Why the restore was done with an uncommitted tree

The production ledger was already at the sibling's v14 (the migration is `CREATE TABLE IF NOT EXISTS
tool_env (...)`, idempotent, no data in it yet). A v13 binary cannot open it and rolling a ledger
back is not supported (and not allowed by hand), so the only way to bring the hub back was a binary
that accepts v14 — which, until TOOLENV-001 is committed, only exists as that working tree. `1f2318a`
is one docs commit behind the `main` of the time and behaviourally identical to the previous image
(`c27a052`): the commits in between are docs, CI, tray and the windows service install branch. The
GATEWAY-FORWARD-001 face (`c689dd8`, in review) is therefore **not** on the flagship yet.

## Follow-ups (todo.md)

- `SELFUPDATE-TICK-ROLLBACK [P1]` — the tick must find the repo and must not roll back on a failed
  check; a rollback must never install a binary older than the running image.
- `SCHEMA-V14-TOOLENV [P1]` — TOOLENV-001 has to land; tests and CLI probes must stop opening the
  production ledger by default (the webhook test does; `FLEETD_DB` was the workaround).
- 27 of the 28 running `fleetd mcp` processes are v13 images: each exits with code 75 and the
  "newer than this fleetd supports" line on its next ledger open (MCP-SCHEMA-STALE); the seat's
  session has to reconnect the server to pick up the v14 binary now on the path.
