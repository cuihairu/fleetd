# EXECUTOR-002 · workspaces build-artifact cleanup under the three rules — acceptance

Todo item: apply DESIGN §3.5 (只删自己的 / 活跃不删 / 幂等对账) to the cargo `target/` dirs under
the workspaces root. Acceptance in the todo: ≥50 G freed on the real machine and the active
seats' targets untouched.

Code: `crates/core/src/targets.rs` (scan / decide / apply / report, pure over explicit process
signals), `src/main.rs` (`fleetd cleanup targets`, routed before the per-host scratch sweep).

## The rules as implemented

| §3.5 | `targets.rs` |
|------|--------------|
| 只删自己的 | a candidate is a directory named `target` directly under a workspace that has a `Cargo.toml`; nothing else under the root is read. No age sweep. |
| 活跃不删 | `/proc/<pid>/cwd` and `/proc/<pid>/exe` (the `(deleted)` marker dropped) under the workspace → `live process`; newest mtime of `<profile>/{deps,.fingerprint,build,incremental}`, `.cargo-lock`, `.rustc_info.json` inside the idle window → `recent build`; no marker at all reads as recent. The flagship checkout and the checkout the running binary was built from → `protected checkout`, always. |
| 幂等对账 | dry run by default, one line per target with size, last build age and the reason; `--apply` removes exactly the `DELETE` lines, prints the freed bytes, records `cleanup.targets freed_bytes=… failed=…` in the events table (best effort). A second run finds `0 to delete`. |

Flags: `--idle-hours N` (default 72), `--min-gb F` (default 1), `--root DIR` (default
`~/workspaces`), `--apply`. The scan is read-only and takes under a second on 200 GiB of
targets (it stats, it does not read).

## Acceptance on the flagship, 2026-12-02 02:13–02:14 (`01-before.txt`, `02-apply.txt`)

Survey first (`du -sh ~/workspaces/*/target`, 02:0x): kode 101G (8 processes with cwd there),
sandtable 27G (5), fleetd 21G (the unit's binary), kode-golden-fix 17–20G (0 processes, last
build 37 h earlier, clean worktree), fleetd-gw 6G (this binary's checkout), kode-i18n 5–8G
(built 2.6 h earlier), meshlet 4.5G, meshio 2.7G (4 processes), boundless 2.7G.

```
$ fleetd cleanup targets                      # default 72 h idle window
keep       105.3  built         1.3h ago  …/kode/target  (live process)
keep        27.2  built        14.7h ago  …/sandtable/target  (live process)
keep        21.3  built         4.8h ago  …/fleetd/target  (protected checkout)
keep        20.0  built        37.0h ago  …/kode-golden-fix/target  (recent build)
…
0 to delete (0.0 GiB), 9 kept (200.0 GiB)
$ fleetd cleanup targets --idle-hours 24 --apply
DELETE      20.0  built        37.0h ago  /home/cui/workspaces/kode-golden-fix/target
1 to delete (20.0 GiB), 8 kept (180.1 GiB)
freed 20.0 GiB
$ fleetd cleanup targets --idle-hours 24      # again
0 to delete (0.0 GiB), 8 kept (180.1 GiB)
```

- disk `342G` free → `358G` free (77 % → 76 %); the deletion took about a second.
- active seats untouched: kode 101G, sandtable 27G, meshio 2.7G before and after; fleetd
  (protected) 21G; this worktree (protected) 7.2G.
- ledger line (scratch ledger under `FLEETD_DB`, the binary is a dev build): `cleanup.targets |
  freed_bytes=21422964993 failed=0`.

Unit tests (`cargo test -p fleetd-core --lib targets::`, 5): candidates/size/order, live
process + protected checkouts, no-marker and small targets, apply removes only the delete set
and the second scan is empty, `/proc` signals see the test process itself.

Whole workspace after the change (`unit-tests.txt`): 523 passed, 0 failed, 1 ignored (the
`csp_dual_machine_demo` two-machine test, ignored by design), rc=0, run against a scratch
ledger (`FLEETD_DB=/tmp/gw-test-ledger-3.db`; this tree is v13 and must not touch the v14
production ledger).

## The 50 G figure (decided while building, 已代决)

Not reached: 20.0 GiB in the first real run. The todo's number came from the 11-28 survey
(486 G, seep's target 118 G); by 12-02 seep's target was already gone and what remains is
either live (kode 105 G, 8 processes), protected (the flagship's 21 G), or built inside the
idle window. Widening the rules to reach 50 G would mean deleting what a live seat is using,
which is the one thing the item forbids. The window is a flag: the default 72 h freed nothing
today; `--idle-hours 24` freed the idle worktree.

## Follow-ups

- A weekly `fleetd cleanup targets --apply` (default window) via `fleetd job add`, once the
  flagship runs a build that has this face (the current flagship binary predates it: see
  SCHEMA-V14-TOOLENV).
- kode's 105 G target with 8 live processes is the real disk consumer; pruning inside a live
  seat's target is out of scope by the item's own rule.
