# IROH-004 acceptance — route hysteresis state persists across processes

Date: 2026-12-01 · Job: j1796067763fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/IROH-004.md`
Known limitation being closed: IROH-001 ("hysteresis state is not persisted
in this ticket: each status call is a cold-start decision")

Commit on main (pushed):

| hash | what |
|------|------|
| 72a3fd0 | feat: route hysteresis state persists across processes; iroh status loads host config on its own |

Binary on both ships at the end of the run: `fleetd 0.1.0+g72a3fd0`
(flagship serve pid 366491 after the acceptance restart, NRestarts=0, single
`serve`; work-runner: live-run.log §5).

## Scope landed

1. The decision moved out of the bin: `scheduler::route_state` gathers the
   facts exactly as `via_for` always did (events table `agent_seen` inside
   the 600 s window, infra-watch.json, the worker's configured channel, the
   clock) and resolves through the unchanged `fleetd_core::route::resolve`.
   `src/main.rs` keeps one-line calls; `scheduler::route_state::via_for` is
   the only entry.
2. The previous decision lives in `~/.fleetd/route-state.json`
   (`{"<host>": {"route": "direct|relay", "since": <unix>}}`), same shape of
   file as infra-watch.json, written atomically (tmp + rename) — no ledger
   schema bump for a cache (a bump kills every running old `fleetd mcp`,
   see MCP-SCHEMA-STALE).
3. Semantics are `route::resolve`'s, untouched: only direct↔relay flips are
   damped for `ROUTE_HYSTERESIS_SECS` (300), a forced channel lands at once,
   Local/Down never write an entry and never drop one (a host that goes Down
   and comes back is still damped against its last flip), an unchanged
   decision never rewrites the file (mtime stays). A missing or damaged file
   is a cold start, never an error; a failed write costs only the memory on
   the next call (one stderr line).
4. Found on the way: `fleetd iroh status` answered `config required for
   route status` unless `--config` was passed — the host-config table keyed
   on the first word and `iroh` is a ledger-only face. Now
   `cmd_needs_hosts(sub, sub2)`: `iroh status` loads the config, every other
   `iroh` face stays config-free (a ship has no fleet.toml). Unit-tested.
5. `docs/design/remote-exec-route.md` §resolve: the persistence and the
   fact-source limit are stated.

## Acceptance (task book §验收) — live-run.log / workspace-tests.log

| # | item | result |
|---|------|--------|
| 1 | `tracked` unit tests | `cold_start_records_the_fact_choice` (direct, since=1000, changed), `a_flip_inside_the_window_is_held` (facts → relay at +100 s: stays direct, unchanged, since stays 1000), `a_flip_lands_after_the_window` (+300 s: relay, since=1300), `local_and_down_never_write_or_drop` (Down keeps the entry and the comeback at +200 s is still held; Local records nothing), `a_forced_channel_lands_immediately` (Channel::Relay at +50 s: relay, since=1050). |
| 2 | `decide` IO tests | `save_round_trips_and_leaves_no_tmp_behind` (nested dir created, round-trip equal, held decision leaves the loaded state alone, no tmp file left), `missing_or_damaged_file_is_a_cold_start` (missing / `{not json` / valid → Default / Default / parsed), `decide_remembers_across_calls_like_across_restarts`: in-memory ledger + scratch infra file — direct at 1000, held at 1100 with the file's mtime unchanged, relay at 1300 with since=1300. Each test its own temp root (atomic counter). |
| 3 | real binary, scratch HOME | live-run.log §3: four `fleetd iroh status` calls (one process each) against a `.backup` copy of the ledger and a scratch infra-watch.json: cold → `direct` since 1796068281; infra flipped to down the same second → still `direct`, since unchanged; since pushed back 400 s → `relay`, since 1796068283; infra back to up 2 s later → held at `relay`. Production state file byte-identical before/after (sha1 e114f1a944ed). |
| 4 | production restart | live-run.log §4: before the restart `cuihaitao → relay`, state `{"cuihaitao": {"relay", since 1796068112}}`; `systemctl --user restart fleetd.service` (pid 271229 → 366491, exe `0.1.0+g72a3fd0`, serve count 1); after: identical table, state file sha1 and mtime unchanged. `work-runner → down` both times, honestly: no `seat=work-runner` event inside the 600 s window (see Carried). |
| 5 | suite + push | `cargo test --workspace --no-fail-fast` at 72a3fd0: `binaries=25 passed=441 failed=0 ignored=1` (29 s wall — everything but the two changed crates was already built). `fleetd iroh id` still answers without a fleet.toml. |

## Bugs found while proving it

- `fleetd iroh status` needed `--config`: fixed in the same commit with a
  pure two-word table and a test; every earlier piece of evidence used
  `fleetd iroh peers` and never noticed.
- Copying the ledger with `cp` loses the newest rows (WAL not checkpointed):
  the first scratch run saw no agent events and answered `down`. Use
  `sqlite3 ledger.db ".backup copy.db"` for a scratch copy.

## Carried

- **IROH-HB-PERIODIC [P3]** (todo.md): serve never originates a periodic
  iroh heartbeat (`hb_roundtrip` has only the CLI caller), so `agent_seen`
  for a host is fed by `op.host.*` / infra events alone — a quiet host is
  `down` in `fleetd iroh status` whatever the transport. The hysteresis is
  therefore visible in production only on hosts with recent activity
  (`cuihaitao` here); the semantics are proven on the scratch run.
- `route-state.json` is a cache, not a ledger: deleting it only costs one
  cold decision.
- IROH-005 (dashboard via) can now reuse `scheduler::route_state` for the
  same decision in the summary feed.
