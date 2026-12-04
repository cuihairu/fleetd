# FLAGSHIP-PATH-001 acceptance (定路径常量化 + 文档化 + 漂移防护)

Date: 2026-12-04 · Seat: fleetd

## What was built

The todo line's own root fix (moving the binary out of workspaces to e.g.
`~/.fleetd/bin`) stays **blocked on the user** (unit edit + daemon-reload).
This order delivers the three sub-items the line names that are code-side:

1. **常量化** — `crates/scheduler/src/selfupdate.rs` gains
   `pub const FLAGSHIP_BINARY: &str = "/home/cui/workspaces/fleetd/target/release/fleetd"`
   next to `LOCAL_REPO`, with the incident and the blocked migration in its
   doc comment. One literal in the repo; the `on_disk_path` deleted-marker
   test now derives its fixture from the constant.
2. **漂移防护** — `crates/scheduler/src/infra.rs`: the `infra-check` round
   (the `fleetd-infra-watch` job, every 5 min in production) carries the
   flagship binary as a pseudo-host `flagship-binary`:
   - canonical path missing → `infra_down`, note names the path (the unit
     cannot restart; every job naming the path fails — the 12-02 class);
   - a fleetd process on a `(deleted)` image → `infra_down`, note lists the
     pids (still running, next restart dies);
   - healthy → `up`, note `ok`.
   Transitions ride the same up↔down dedup as the real hosts, so a
   persistently-broken binary does not spam the events chain.
3. **文档化** — `docs/flagship-binary.md`: who depends on the path (unit
   ExecStart, ~35 job command strings in the ledger, per-seat MCP
   registrations), the 12-02 incident, the three guards, the guard's known
   blind spots (`rename` does not set the `(deleted)` marker; an on-disk !=
   in-memory mismatch without unlink needs hashing, left to the update
   face), and the ops snippets.

## Tests

```
cargo test -p scheduler --lib infra      -> 11 passed (6 new)
cargo test -p scheduler --lib selfupdate -> 28 passed (const-relation test new)
cargo test --workspace                   -> 30 suites ok / 0 failed, 837 passed
```

New tests:

- `flagship_binary_is_the_local_repo_build_output` — the two path constants
  cannot drift apart;
- `flagship_drift_*` (5) — the decision core: quiet-when-healthy, missing
  names the path, replaced images reported by pid, missing outranks
  replaced;
- `flagship_drift_facts_only_match_fleetd_named_replaced_images` — pins the
  basename-marker shape (`/bin/fleetd (deleted)`) that the first cut got
  wrong (see the live rig below: the shipped predicate compared the whole
  `"fleetd (deleted)"` string as a basename and never matched);
- `flagship_drift_facts_see_the_live_flagship_path` — the /proc walk runs
  on the flagship and finds the canonical file.

## Live rig (scratch HOME + scratch FLEETD_DB, production untouched)

A scratch copy of the freshly built binary ran as `serve --http --port 3899
--no-iroh --no-tmux-hooks --no-agent` with `HOME=/tmp/fp001/home
FLEETD_DB=/tmp/fp001/db/ledger.db`; the binary file was then `rm`'d under the
running process — the same unlink the 12-02 sweep performed.

```
$ readlink /proc/366494/exe
/tmp/fp001/bin/fleetd (deleted)

$ fleetd infra-check                       # round 1 after the rm
infra-watch: flagship-binary down (infra_down) — running a replaced image: pid 366494

$ sqlite3 ... "SELECT seat,kind,note FROM events WHERE seat='flagship-binary'"
flagship-binary|infra_down|running a replaced image: pid 366494

$ fleetd infra-check                       # round 2, still down
(no new row: 1 before, 1 after — the transition dedup holds)

$ kill -9 366494 && cp <fresh> bin/fleetd && fleetd infra-check
infra-watch: flagship-binary up (infra_up) — ok
```

First observation while healthy wrote **no** event (up-on-first-see is quiet
by design) and the state file carried `flagship-binary: up`.

Production check (events diverted to a scratch DB, real state file):

```
$ FLEETD_DB=/tmp/fp001-live.db fleetd infra-check
infra-check: all hosts unchanged            # round 2
$ grep flagship-binary ~/.fleetd/infra-watch.json
"flagship-binary":"up"
```

41 running fleetd processes on this box all resolve to the live canonical
path — zero `(deleted)` markers — which is exactly what the guard reports.

## Release build

`cargo build --release --target-dir /tmp/fp001-release` — an isolated target
dir, so the main checkout's `target/release/fleetd` (the deployed production
binary the unit runs) is not touched; see
lessons/gateway-reverify-clobbered-deployed-binary for why the shared
checkout's release dir must not be rebuilt in place.

## Not done (honest)

- The migration itself (unit ExecStart → `~/.fleetd/bin`) remains blocked on
  the user's call, per the todo line. The guard makes the interim state
  observable, not safe.
- The "missing path" down-arm is unit-test proven only: proving it live
  would require hiding the production binary, which is exactly the incident
  being guarded against. The replaced-image arm is live-proven above and
  shares the same event path.
