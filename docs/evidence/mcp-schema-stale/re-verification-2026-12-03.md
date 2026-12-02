# MCP-SCHEMA-STALE re-verification — 2026-12-03

Job: j1796064588fleetd · Seat: fleetd · Re-dispatch reason: `review-stale reclaim`
(the 2026-12-01 delivery sat in review past 24h; the reclaim re-dispatched the
job. The work itself had already landed — this round re-verifies instead of
redoing.)

## State at re-verification

- HEAD `459fbc9` == `origin/main` (in sync, clean tree).
- Fix commits unchanged and reachable: `edb115e` (typed `SchemaNewer` + mcp
  exit + `fleetd mcp stale`), `2e08d18` (stale report reads the ledger version
  without migrating).
- `eeа662d..HEAD` touches neither `crates/mcp/src/mcp_server.rs`,
  `crates/mcp/src/stale.rs` nor `crates/store/src/ledger.rs` — the binary the
  live checks ran against (`target/release/fleetd 0.1.0+geea662d`,
  `fleetd schema` → 16) exercises the exact code under acceptance.

## Live checks re-run today (flagship)

1. `fleetd mcp stale` against the production ledger (v16): 34 running
   `fleetd mcp` servers listed with pid / probed schema / `--version` hash /
   age / cwd / exe — 23 STALE (v15 `g3c39ba9` builds and 24h-old v14
   `g8a1bb15` builds, all on `(deleted)` binaries), 0 unknown, exit code 1.
   Full table in `live-run-2026-12-03.log`.
2. Startup probe: scratch HOME whose ledger copy is bumped to v17 →
   `fleetd mcp < /dev/null` prints the one-line hint and exits **75**
   immediately, serves nothing:
   `fleetd mcp: ledger is schema v17 but this binary supports v16 — not serving; …`
3. Mid-session: server starts on the v16 copy, answers `initialize`, the copy
   is bumped to v17 while it runs, then `tools/call queue_list` → the tool
   response carries the reconnect hint with both versions
   (`…built for schema v16 and cannot read v17: reconnect it (`/mcp` → fleetd
   → reconnect)…`), one stderr line, process exits **75** after the response.
   Transcript in `live-run-2026-12-03.log`.
4. `cargo test --workspace --lib` at HEAD: 619 passed, 0 failed
   (incl. 16 mcp + 117 store). One `agent` crate test failed on the first
   full run and passed standalone and in the `--no-fail-fast` rerun — the
   load-flake shape already on file (`rebuild-closeout-and-queue-f1-f2-f3-f5`).

## Verification note

On a loaded flagship (load 64) the 36 MB binary's cold start can exceed 1.5 s:
a mid-session probe that bumps the schema copy 1.5 s in hits the startup probe
instead of the in-flight path. Give the server ~6 s before the bump.

No product code changed this round; nothing to commit beyond this evidence.
