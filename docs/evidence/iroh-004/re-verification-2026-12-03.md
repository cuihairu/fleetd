# IROH-004 acceptance — re-verification (2026-12-03)

Re-run of the 2026-12-01 acceptance for the stranded dispatch j1796067763fleetd
(the work landed, evidence committed, dispatch never closed). Same pattern as
the srcqueue-001 re-verification (e92f62a). Nothing in the acceptance ran
again from zero: the committed evidence stands, and each item was re-proved
against today's tree and today's production state.

Tree under test: `main` @ e92f62a (clean, 0 commits behind origin/main,
contains 72a3fd0). Production serve binary: `fleetd 0.1.0+geea662d`
(pid 2192432, started 2026-12-03 06:24:31 CST, NRestarts=0) — the acceptance
commit is in it.

## §1 tracked unit tests — re-run green

`cargo test --workspace --no-fail-fast`: rc=0, 27 test targets, **627 passed,
0 failed, 1 ignored**. Includes route_state's five `tracked` cases
(cold start, flip held inside the window, flip lands after it,
Local/Down never write or drop, forced channel lands immediately) and the IO
`decide` cases (round-trip + no tmp, damaged file = cold start,
cross-call memory). First invocation hit a stale `extern location for
scheduler … .rlib` doctest abort (an incremental-build artifact of the
parallel release build I ran alongside; re-run identical and fully cached:
0 "Compiling" lines, rc=0). Suite note: `cargo build --workspace` does not
compile test code — a workspace-wide rc=0 is the acceptance bar (KB).

## §2 decide IO tests — re-run green (same suite, same counts).

## §3 scratch live run — re-run today (scratch HOME + scratch ledger
(sqlite3 .backup) + scratch infra-watch.json; production state file sha1
5b74aec9… unchanged through the whole run)

This re-run had to navigate a fact source that did not exist at the original
acceptance: **a fresh pinned `iroh_endpoints.last_seen_at` is itself an
`agent_seen` fact and forces `infra_watch` up** (IROH-HB-PERIODIC, a1f1854).
So a relay-facts run needs fresh events rows (the events-table leg of
agent_seen) with the pinned row aged out. Sequence, one process per call:

1. cold start → `work-runner … direct`, state written
   `{"hosts": {..., "work-runner": {"route":"direct","since":…}}}`.
2. facts flipped to relay (events fresh at now-60, pinned row stale at
   now-4000, infra-watch down), state's since inside the window
   (now-50) → **still `direct`, state file byte-identical**
   (sha1 a536ab60… before = after, mtime untouched).
3. since pushed back 400 s → **`relay`**, entry
   `{"route":"relay","since":<now of the call>}` (1796251605).
4. earlier negative legs from this same scratch root: Down facts
   (both agent_seen legs aged) → `down`, entry **retained** (not dropped);
   corrupted state file (`not json {`) → cold start, rc=0, no error line.

## §4 production persistence — re-proved without a new restart

The strongest restart-survival proof available without touching the fleet:
the serve **running right now** (pid 2192432, started 06:24:31 today)
inherits state written by earlier processes. Current file:
`~/.fleetd/route-state.json` mtime 2026-12-02 21:57:20, sha1
5b74aec9a3d21778404e8f75b220f3a914fb7e3c, 540 bytes, 7 hosts. The state it
carries is from before the current serve started; `fleetd iroh status`
today resolves through it (e.g. `imac direct since 1796083738` — a stamp
from 12-01) and the held decisions match the file's routes for every host
whose facts would otherwise point elsewhere. Two processes (the original
writer, 12-02 21:57) and today's serve read the same file: persistence
across processes is what is being observed, live.
The 12-01 record's explicit restart chain (pid 271229 → 366491, state file
sha1 and mtime unchanged) stands in docs/evidence/iroh-004/live-run.log §4.

## §5 suite + commit

Tests: rc=0 / 627 passed / 0 failed (above). Commit: 72a3fd0, on main,
pushed (`git rev-list HEAD..origin/main` = 0). No code changed in this
re-verification: working tree had only unrelated scratch evidence files
(evidence/2026-12-03-imac-tools-live-*.txt, left untracked).

## Note for the record (not a defect of this ticket)

A newer iteration of this file's format exists (the state shape here already
had the `"hosts"` wrapper before IROH-004's committed evidence; the original
scratch run shows the wrapperless form). Loading is versionless and
defensive: missing or damaged → cold start. No schema bump was made for it
(intentionally — a schema bump kills every running old `fleetd mcp`).
