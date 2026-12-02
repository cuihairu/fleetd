# PROBE-SCRIPT-DEADLINE acceptance — the probe script faces run under a deadline

Date: 2026-12-01 · Job: j1796079526fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/PROBE-SCRIPT-DEADLINE.md`

Commit on main (pushed):

| hash | what |
|------|------|
| 90f0d47 | fix: probe script faces run under a deadline |

## What landed

- `SCRIPT_TIMEOUT` = 120 s (env `FLEETD_PROBE_SCRIPT_TIMEOUT_SECS` overrides
  it; same parser as the probe timeout, now `timeout_from_secs(secs, default)`).
  The script faces get the wide cap because they run discovery scripts that are
  legitimately slow (`docker info`, `wsl --status`, a compiler `--version`
  sweep); the transport steps around them (scp, the cleanup ssh) stay on
  `PROBE_TIMEOUT` (15 s).
- All 7 bare `Command::output()` calls in `run_bash_script` /
  `run_ps1_script` go through `run_capped(cmd, deadline, what)` →
  `run_with_deadline` (process group + pump threads + group kill, the
  PROBE-ADB-TIMEOUT runner). A timeout is one stderr line
  (`fleetd probe: <host>: <step> timed out after Ns, killed`) and `None` —
  that host reads as not probed, exactly like an unreachable host. No new
  state, no parsing change, no script change.
- `run_bash_script_with` / `run_ps1_script_with` take the deadline explicitly;
  the production entries read `script_timeout()` once and delegate (tests
  never touch the environment).
- The local temp script name carries a per-call sequence
  (`fleetd-discover-<host>-<n>.sh`): two probes of the same host in one
  process (parallel tests, a profile run next to a sweep) no longer write
  over each other's file. The remote names (`fleetd-discover.sh`,
  `fleetd-probe.ps1`) are unchanged.
- The cleanup step now also runs after a timed-out script, so the script file
  does not stay on the ship.

## Acceptance (task book §验收)

| # | item | result |
|---|------|--------|
| 1 | unit tests | `wedged_script_costs_the_deadline_not_the_sweep`: `run_bash_script_with("local", "sleep 31.418; echo late", 1 s)` → `None` well under 5 s; `pgrep_exact` sees the live positive control first and no marker process afterwards (no orphan: the forked sleep died with the group). `script_face_returns_stdout_under_the_cap`: `echo ok` → `Some("ok")`; empty output → `None`; the local face still judges by stdout, not exit code (`echo x; exit 3` → `Some("x")`); the production entry `run_bash_script("local", "printf 'a\\nb\\n'")` → `Some("a\nb")`. `script_timeout_parsing_keeps_the_wide_cap`: 120 s default, `"7"`/`" 7 "` → 7 s, `0`/`-3`/`soon`/`""`/None → default; the probe default still 15 s through the same parser. |
| 2 | suites | `cargo test -p probe`: 42 passed, 0 failed (39 before + 3 new). `cargo test --workspace --no-fail-fast` at 90f0d47: `binaries=25 passed=454 failed=0 ignored=1`, rc=0 (workspace-tests.log). Windows target type-check: `cargo check --target x86_64-pc-windows-gnu -p probe` clean. |
| 3 | live, bash face | `fleetd resources probe local` → `tools=12 devices=1` in 16.0 s (the 15 s is the adb getprop cap from PROBE-ADB-TIMEOUT firing on a wedged emulator — logged on stderr, sweep not blocked). `fleetd resources profile local --fresh` → full profile in 9.1 s (default cap). Then the cap in the production entry: `FLEETD_PROBE_SCRIPT_TIMEOUT_SECS=1 fleetd resources profile local --fresh` → `fleetd probe: local: bash /tmp/fleetd-discover-local-0.sh timed out after 1s, killed`, empty profile, back in 1.05 s; the default run afterwards restored the stored profile (8.0 s). live-probe.log. |
| 4 | live, ps1 face | **closed 2026-12-03** (ships were down 12-01, up again): `fleetd resources probe imac` → `tools=11 devices=0` in 2.75 s (ps1 file channel, well under the cap). The deadline in the production entry: `FLEETD_PROBE_SCRIPT_TIMEOUT_SECS=1 fleetd resources probe imac` → `fleetd probe: imac: powershell fleetd-probe.ps1 timed out after 1s, killed`, `tools=0 devices=0`, back in 1.67 s (probe writes no profile cache, nothing to restore). After the timed-out run, `Get-ChildItem $env:TEMP -Filter fleetd-*` on imac came back empty — the cleanup step runs after the kill, so no script file is left on the ship. live-probe.log. |

## Bugs found while proving it

- None in the change. Two things worth knowing from the run: (1) a 1 s cap
  on the profile face stores an *empty* profile as the cache — expected
  (a killed script is "not probed"), re-run with the default to restore;
  (2) the emulator is wedged again, so every `resources probe local` pays
  the 15 s adb cap — that is PROBE-ADB-TIMEOUT working as designed.

## Carried

- A timed-out remote script may keep running on the ship after its ssh is
  killed (SIGHUP usually ends it); the cap protects the sweep, not the ship.
