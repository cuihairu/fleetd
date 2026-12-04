# incident 2026-12-02: flagship binary swept by the 03:00 cleanup job

recorded 2026-12-02 03:15:44 CST by seat fleetd; facts below are read off the box at record time

## timeline (CST)
- 01:17:38  serve restored from the v14 tree; unit ExecStart = /home/cui/workspaces/fleetd/target/release/fleetd (image copied from ~/.cache/fleetd-v14-target)
- 03:00:13  fleetd job cleanup-build-dirs (/home/cui/scripts/cleanup-build-dirs.sh, '0 3 * * *') removed 7 stale build dirs under workspaces — /home/cui/workspaces/fleetd/target among them (log ~/.cache/cleanup-build-dirs.log: '[2026-12-02 03:00:13] removing 7 stale build dirs'); the restore build ran in ~/.cache so the directory's mtime was > 24h old
- 03:00-03:14  every fleetd job whose command names that path failed (queue-snapshot: runs 1670 / ok 1655 = 15 misses; load-sample, taskwatch x27, infra-watch, queue-archive, resources probe the same); serve kept running on the (deleted) image
- 03:15:02  binary put back from ~/.cache/fleetd-v14-target/release/fleetd — sha256 520e9f2c52e8f7bc0624a6f6bd862d944f7150489e5ed0862c4ef972f2b719cf, identical to /proc/<serve pid>/exe; fleetd 0.1.0+g1f2318a; no restart
- 03:17  cleanup-build-dirs.sh: fleetd checkout pruned from both find walks; disk-sweep.sh (03:30): fleetd added to PROTECTED_REPOS; originals kept as *.bak-20261202; scratch-tree dry run lists other/target and third/node_modules only

## proof
```
$ readlink /proc/2901809/exe  (before the restore)
/home/cui/workspaces/fleetd/target/release/fleetd (deleted)
$ sha256sum /proc/2901809/exe ~/.cache/fleetd-v14-target/release/fleetd
520e9f2c…  /proc/2901809/exe
520e9f2c…  /home/cui/.cache/fleetd-v14-target/release/fleetd
$ job_stats queue-snapshot
queue-snapshot | 1670 | 1655 | 0 | 12-02 03:14
```

## open
- root fix is FLAGSHIP-PATH-001 in todo.md: move the unit's ExecStart and built_binary() out of workspaces (needs the user's call: unit file + daemon-reload).
- the same job ran on 2026-12-01 03:00:12 (15 dirs) — the directory only came back because the TOOLENV-001 seat rebuilt there later that day.

## Stable service executable

The local updater can now publish a Cargo release artifact directly to the
running executable's installed path. It checks the artifact revision before
publication, stages beside the installed binary and retains the previous image
as `.bak`. Use `FLEETD_UPDATE_REPO` in the unit and in interactive update
invocations when the source checkout is outside the default location. Cargo's
reported artifact path also supports a separate `CARGO_TARGET_DIR`.

The isolated acceptance run invoked the updater from a copied
`~/.fleetd/bin/fleetd`, built a fixture against a local Git origin, and checked
the stable binary and its backup with `--version`. Both the checkout path and
Cargo target path contained spaces. The existing service was left running.

For the production cutover, stage a verified copy at the stable path, preserve
the installed unit's existing arguments and environment when changing
`ExecStart`, and update scheduled commands that still point into the checkout.
Restart after the running work drains. Verify `/v1/status` reports the expected
build and normal schema, and verify a scheduled job launches from the new
path before retiring the old executable path.
