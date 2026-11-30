# P3-BATCH-B — acceptance

Two [P3] todo items in one ticket (`j1796080234fleetd`, task book `~/.hermes/cache/scratch/tasks/P3-BATCH-B.md`):
**A. PROFILE-TIMEOUT-NOSTORE** (profile face must not cache a timed-out script) and
**B. SELFUPDATE-001b** (fleet.toml `[update]` section + `update --all`).

Binary at acceptance: `fleetd 0.1.0+gc1ea8ac` (run 1), `0.1.0+g936e921` (run 2), `0.1.0+g8a48f9d` (run 3 CLI);
origin/main at the end: 15fc388 (the docs commit, also the hash run 3 built and shipped).

## Commits

| hash | what |
|---|---|
| dcc5e1a | fix: profile face keeps the cache when the script does not answer (A) |
| c1ea8ac | feat: update section in fleet.toml and update --all (B) |
| 6f64263 | fix: update all ships after a local rebuild, windows bak probe (found live, B) |
| 936e921 | fix: scheduler build script watches the repo refs, not a missing path (found live, B) |
| 8a48f9d | fix: update labels read the shipped binary and the artifact commit (found live, B) |

## Tests

- `cargo test -p scheduler --lib selfupdate`: 15 passed (default three / `[update] hosts` override / empty-list fallback /
  `shape_for` ×4 cases incl. legacy `imac` / `on_disk_path` / `short_sha` / windows probe shape / the P3-BATCH-A tests).
- `cargo test -p fleetd-core`: 188 passed (`update_section_overrides_the_ship_list_or_keeps_the_default`).
- `cargo test -p probe --lib discover`: collector tests incl. `collector_separates_no_answer_from_an_empty_host`.
- Full suite on the final code (8a48f9d): `workspace-tests.log` — `binaries=25 passed=460 failed=0 ignored=1`, exit 0.

## A. PROFILE-TIMEOUT-NOSTORE — live (`profile-cache.log`)

| step | command | result |
|---|---|---|
| 1 | `fleetd resources profile local --fresh` (default 120 s cap) | full profile stored, rc=0 |
| 2 | read the cache row (`resources` kind=tool host=local name=profile-cache) | `length=6337 sha256=1cba73a4…` |
| 3 | `FLEETD_PROBE_SCRIPT_TIMEOUT_SECS=1 fleetd resources profile local --fresh` | `fleetd probe: local: bash /tmp/fleetd-discover-local-0.sh timed out after 1s, killed` + `Error: profile on local: the discover script did not answer (unreachable, failed or timed out); cache left untouched`, **rc=1**, 1.0 s |
| 4 | read the cache row again | **byte-identical to step 2** (`cmp` IDENTICAL) |
| 5 | `fleetd resources profile local` (no `--fresh`) | `=== local capability profile [cached] ===`, rc=0 |
| 6 | read the cache row again | identical to step 2 |

Before the fix the same 1 s run stored an **empty** profile (PROBE-SCRIPT-DEADLINE live-probe.log); now `collect_profile`
returns `None` when the script does not answer and `profile_face` errors without touching the cache or the host caps row.

## B. SELFUPDATE-001b — live (`update-all.log`, `update-all-run1.log`, `build-idempotence.log`)

### Unit level
`update_hosts(None)` = `["local","work-runner","imac"]`; `[update] hosts=["local","dev"]` overrides wholesale; an empty
list falls back to the built-in three; `shape_for`: `local`→Local (config or not), configured `os="windows"`→Windows,
configured linux→Linux, unconfigured `imac`→Windows (legacy name kept as data), any other unconfigured name→Linux.

### Run 1 (binary c1ea8ac) — what the live run exposed (`update-all-run1.log`)
`fleetd update --all --restart` with the task-book expectation "local/work-runner succeed, imac fails (No route to host)":

1. `update on local: pushed c1ea8ac, remote c1ea8ac -> c1ea8ac (restarted)` — local step rebuilt the binary
   (3 min CPU) and restarted the flagship serve (new MainPID, serve exe c1ea8ac).
2. `update on work-runner: failed: scp binary to work-runner: … target/release/fleetd (deleted)` — the local step had
   just replaced the binary this CLI runs from, so `/proc/self/exe` carried the ` (deleted)` marker and scp got that path.
   **Fixed 6f64263**: `built_binary()` strips the marker (`on_disk_path`).
3. `update on imac: pushed 108aca8, remote ? -> 108aca8 (restarted)` with `bak ?` — imac was **reachable** this time
   (not "No route to host"), the windows path ran for the first time with the P3-BATCH-A read-back, and the `bak` probe
   never answered: by hand on the ship, `& 'C:/Users/cui/.fleetd/fleetd.exe.bak' --version` throws — PowerShell's call
   operator refuses any extension outside PATHEXT (`.bak` is a "document"); `Start-Process` (CreateProcess) runs the same
   file and answers `fleetd 0.1.0+g3ab674e` in 60 ms. **Fixed 6f64263**: both windows probes go through `Start-Process`
   with a 10 s bounded wait.
4. `Error: 1 of 3 ship(s) failed to update`, rc=1 — the failure branch of `--all` (per-host `failed:` line + non-zero exit)
   is proven by this run.
5. The local step's rebuild turned out unconditional: `cargo build --release` twice = two full recompiles of
   `scheduler` + `fleetd` (26 s wall / ~3 min CPU each). `cargo -v` said why: `Dirty scheduler … the file
   crates/scheduler/.git/HEAD is missing` — the crate's build.rs watched `.git/HEAD` relative to its own crate dir, and
   cargo treats a missing watched file as always-dirty. **Fixed 936e921** (`../../.git/HEAD` + `../../.git/refs/heads`);
   `build-idempotence.log`: back-to-back release builds are now 0.2 s no-ops, also after `git pull --ff-only`.

### Run 2 (binary 936e921, origin/main 936e921)
```
update on work-runner: pushed 936e921, remote c1ea8ac -> 936e921 (restarted)        # --host work-runner --restart
update on local:       pushed 936e921, remote 936e921 -> 936e921 (restarted)        # --all --restart
update on work-runner: pushed 936e921, remote 936e921 -> 936e921 (restarted)
stop_window_ms=114 / Running / bak fleetd 0.1.0+g108aca8 / new fleetd 0.1.0+g108aca8
update on imac:        pushed 936e921, remote 108aca8 -> 108aca8 (restarted)
rc=0
```
- `--host work-runner` is routed by `shape_for` (config row `os = "linux"`), no hardcoded match left in main.rs.
- work-runner after: exe 936e921, `.bak` c1ea8ac (run 1 of this log) then 936e921, new MainPID, `NRestarts=0`, one
  serve, no leftover `fleetd.new`.
- flagship after: serve exe 936e921, new MainPID 869089, `NRestarts=0`, restarted only via `systemctl --user restart fleetd`.
- imac after (ps1 probe files): service `Running`, process restarted 07:38, `fleetd.exe.bak` = the previous exe
  (108aca8), live exe 108aca8. **The `bak` read-back now answers** (`bak fleetd 0.1.0+g108aca8`) where run 1 said `bak ?`.
- The windows `pushed` label read `936e921` (origin tip) while the artifact was still the 108aca8 build — the windows CI
  for 936e921 was `in_progress`. **Fixed 8a48f9d**: `pushed` is the newest artifact's `head_sha` (artifacts API), origin
  tip only as the fallback; and the linux path's `pushed` is read off the shipped file instead of the CLI's build hash
  (which `--all` has just replaced on the local step).
- fleet.toml was **not** changed (no `[update]` section: default list = status quo). Config override is unit-tested only.

### Run 3 (CLI binary 8a48f9d, HEAD = docs commit 15fc388 not yet built) — the rebuild-then-ship path
Run after the evidence commit so the local step really rebuilds (HEAD moved) and replaces the running CLI's binary before
the linux ship is served from `built_binary()` — the exact case run 1 failed on:
```
update on local:       pushed 15fc388, remote 8a48f9d -> 15fc388 (restarted)
update on work-runner: pushed 15fc388, remote 936e921 -> 15fc388 (restarted)
stop_window_ms=115 / Running / bak fleetd 0.1.0+g108aca8 / new fleetd 0.1.0+g936e921
update on imac:        pushed 936e921, remote 108aca8 -> 936e921 (restarted)
rc=0   (48 s wall, of which ~26 s the local release build)
```
- local: `fleetd.bak` = 8a48f9d (the binary the CLI was running from), binary on disk and serve exe = 15fc388, new MainPID,
  `NRestarts=0`.
- work-runner: received the **freshly rebuilt** 15fc388 binary through the de-marked path (no `(deleted)` failure);
  `pushed` = 15fc388 read off the shipped file, not the CLI's stale 8a48f9d; `.bak` = 936e921; one serve, `NRestarts=0`.
- imac: `pushed 936e921` = the newest `fleetd-windows-msvc` artifact's `head_sha` (the 936e921 CI had finished; the 15fc388
  run was still queued) — the label now says what was really installed: `remote 108aca8 -> 936e921`; live exe 936e921,
  `fleetd.exe.bak` 108aca8, service `Running`, process restarted 07:46.
- Ledger events 1188–1190 carry the same three-part lines.

## Not done / notes
- imac carries a leftover `C:/Users/cui/.fleetd/fleetd.exe.new` (16 MB, 2026-11-29 10:05) from an older staging name;
  today's path stages `fleetd.new.exe` and removes it after the swap. Left in place (outside this ticket).
- The `fleetd.exe.bak` on imac is the previous exe **as of this swap**; run 2 re-installed the same 108aca8 artifact, so
  bak == live there until the 936e921+ artifact lands.
- `auto_tick` (nightly self-update) stays local-only, per the task book.
