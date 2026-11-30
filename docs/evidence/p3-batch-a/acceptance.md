# P3-BATCH-A acceptance — update reads the target's versions; the snapshot test owns its counter

Date: 2026-12-01 · Job: j1796078367fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/P3-BATCH-A.md`

Commits on main (pushed):

| hash | what |
|------|------|
| 1ce523f | fix: queue snapshot test owns its write counter |
| bb41d79 | fix: update reports the versions read off the target |
| a7ace00 | fix: bak version probe puts the env assignment before timeout |

## A. UPDATE-FACE-LABEL — what landed

- The three update functions return `Swap { pushed, remote_before,
  remote_after }`; the CLI prints one line
  `update on <host>: pushed <p>, remote <before> -> <after>( (restarted))`,
  the misleading `before: <local version>` line is gone, `auto_tick` reports
  `updated <same line>` and the ledger note is `<host> <same line> restart=<r>`.
- Both versions are read off the target's binaries, never this CLI's build
  hash: linux remote — the swap script prints `bak`/`new` lines after the
  rename (the new binary's `--version` stays a real `set -e` step; the `.bak`
  probe carries `|| echo ?` and a 10 s timeout); windows — the ps1 appends
  `bak`/`new` `Write-Output` lines after `Start-Service` (try/catch → `?`,
  only `fleetd.exe --version` is probed, never `tray.exe`); local —
  `fleetd.bak --version` / `fleetd --version` run with a cleared env and an
  empty HOME (the `.bak` may be an older build).
- `pushed` per shape: local = HEAD after the pull (what was built); linux
  remote = the scp'd CLI binary's hash; windows = origin/main's tip (the
  artifact's own commit is built by CI and is not readable from here —
  labelled as such on the struct).
- The swap and restart steps themselves are unchanged.

### Acceptance (task book §A)

| # | item | result |
|---|------|--------|
| 1 | `cargo test -p scheduler --lib selfupdate` | 11 passed (work-runner-update.log / workspace-tests.log): `hash_after_plus_g_reads_the_short_hash`, `swap_versions_reads_the_linux_swap_output`, `swap_versions_keeps_unknown_when_a_probe_did_not_answer`, `swap_line_names_pushed_and_both_remote_versions`, `remote_swap_script_probes_after_the_rename_and_never_aborts_on_the_bak`, `bak_probe_runs_the_backup_with_its_env_and_never_aborts` (executes the probe shape under `bash -c` with a fake `.bak` whose marker only shows when the env assignment reaches it; missing `.bak` → `bak ?` and the chain continues), `windows_swap_script_probes_only_the_version_face`, plus the 4 existing. |
| 2 | live, work-runner, run 2 (a7ace00) | `update on work-runner: pushed a7ace00, remote bb41d79 -> a7ace00 (restarted)` in 27 s, rc=0. Ship read back to back: `.bak --version` = `0.1.0+gbb41d79` (= remote_before), `/proc/<MainPID>/exe --version` = `0.1.0+ga7ace00` (= remote_after), MainPID 286097 → 286549, `NRestarts=0`, one `fleetd` process, unit active. |
| 3 | ledger note | events 1141 `work-runner pushed a7ace00, remote bb41d79 -> a7ace00 restart=true` — against the old-format row 1088 `work-runner 72a3fd0->72a3fd0 restart=true` (same hash both sides while the ship's `.bak` was `ec2010e`: the todo's complaint). |

Pre-state before run 1 (work-runner-pre.log): active file and service exe
`72a3fd0`, the previous `.bak` `ec2010e`, MainPID 221591, `NRestarts=0`.

### Bugs found while proving it

Run 1 (bb41d79) printed `remote ? -> bb41d79` with a perfectly runnable
`.bak`: the probe was `timeout 10 LD_LIBRARY_PATH=… .fleetd/fleetd.bak
--version` — an env assignment is a shell prefix, not a program, so
`timeout` exec'd `LD_LIBRARY_PATH=…` as the command name (rc=127, confirmed
by hand on the ship) and `|| echo ?` swallowed it; `2>/dev/null` hid the one
line that explained it. The swap and the restart succeeded (ship on
`bb41d79`, `.bak` = `72a3fd0`, ledger row 1140 keeps the `?`). Fixed in
a7ace00: assignment before `timeout`, stderr left visible, and the substring
test replaced by the executing `bak_probe` test. Run 1 stays in the log as
the record of the `?` path.

## B. QUEUE-SNAPSHOT-TEST-FLAKE — what landed

- `snapshot_tick_counting(c, out, interval_secs, write_trigger, cur_writes)`
  holds the gate's decision (meta marks + now + the write count as input);
  `snapshot_tick_with` reads `queue::queue_writes()` once and delegates —
  the production path is unchanged. No schema change.
- The test owns its counter: base=5, cur=6 → dump (base lands 6); cur=6 →
  skip; cur=1 → skip. No `bump_writes()`, nothing shared with the other
  tests in the process.

### Acceptance (task book §B)

| # | item | result |
|---|------|--------|
| 4 | `cargo test -p store --lib` ×20 | 20 consecutive runs, each `test result: ok. 103 passed; 0 failed`, `rc=0` ×20 (store-lib-20x.log). |

## Suite

| # | item | result |
|---|------|--------|
| 5 | `cargo test --workspace --no-fail-fast` at a7ace00 | `binaries=25 passed=451 failed=0 ignored=1`, rc=0 (444 before + the 7 new selfupdate tests; workspace-tests.log). |

## Carried

- The windows `bak`/`new` lines are unit-tested only (no imac run in this
  ticket); the next `fleetd update --host imac` shows them live.
- `pushed` for windows is origin/main's tip, not the artifact's own commit.
- The local probe has no timeout (`--version` returns before any config on
  every build since the first commit); the linux `.bak` probe has 10 s.
