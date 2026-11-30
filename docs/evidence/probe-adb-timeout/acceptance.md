# PROBE-ADB-TIMEOUT acceptance — every probe command runs under a deadline

Date: 2026-12-01 · Job: j1796066145fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/PROBE-ADB-TIMEOUT.md`
Found by: IROH-001 acceptance (`cargo test --workspace` stalled 42 minutes on a
wedged emulator; every later suite run needed the kill-adb watchdog)

Commit on main (pushed):

| hash | what |
|------|------|
| ec2010e | fix: probe commands run under a deadline so a wedged adb cannot hang the sweep |

Binary on both ships at the end of the run: `fleetd 0.1.0+gec2010e`
(flagship serve pid 271229 under `fleetd.service`, NRestarts=0, single `serve`;
work-runner see live-run.log §6).

## Scope landed

1. `probe::run_with_deadline(&mut Command, Duration) -> io::Result<Output>`:
   spawn with stdin null / stdout+stderr piped, own process group on Unix
   (`cfg(unix)`, so the Windows build is untouched), one pump thread per pipe
   draining while the child runs (the >64 KB pipe lesson), `try_wait` polled
   every 20 ms, and on the deadline `kill -KILL -- -<pid>` for the whole group
   followed by `child.kill()` + `wait()`. Timeout → `ErrorKind::TimedOut`.
   Same shape as `fleetd_core::hostexec`; kept in step by hand rather than
   by a dependency — the probe crate stays free of the mesh transport
   (decision `decisions/PROBE-ADB-TIMEOUT-deadline-in-probe.md`).
2. `PROBE_TIMEOUT = 15 s` (ssh ConnectTimeout=8 + remote-command margin),
   `probe_timeout()` honours `FLEETD_PROBE_TIMEOUT_SECS` (positive integer
   seconds only; parsing lives in `timeout_from(Option<&str>)` so the test
   does not touch the env).
3. `probe()` → `probe_with(host, cmd, deadline)`: all list-style probes
   (tools / daemons / carrier / adb / pve / host) go through it. On timeout:
   one stderr line (`fleetd probe: <host>: \`<cmd>\` timed out after Ns, killed`)
   and `None` — the same as a failed command, so the upper layers keep
   recording offline / "getprop failed". No new state, probe semantics
   unchanged.
4. adb face parameterised: `probe_adb_devices_with(c, host, adb_bin, deadline)`;
   `probe_adb_devices` keeps its signature as a thin wrapper. Tests drive the
   fake adb through the parameters, never through `FLEETD_ADB` / the timeout
   env.
5. `docs/architecture.md` crate table: the probe row states the 15 s cap and
   the env override.

Not done, by decision: `run_bash_script` / `run_ps1_script` / scp (the script
face, 7 remaining `.output()` calls) — remote scripts may be legitimately
slow; logged as todo PROBE-SCRIPT-DEADLINE [P3].

## Acceptance (task book §验收) — live-run.log / workspace-tests.log

| # | item | result |
|---|------|--------|
| 1 | `run_with_deadline` unit tests | `deadline_kills_a_wedged_command_and_its_children`: `bash -c "sleep 31.416; echo late"` (two commands, so bash forks the sleep) + 300 ms → `Err(TimedOut)`, whole test 0.43 s incl. the control; the orphan detector is anchored (`^<marker>$`) and proven live first by a positive control (a marked sleep it must see, then cleaned up). `deadline_runner_drains_large_output_without_deadlock`: 300 KB stdout + 200 KB stderr, exact lengths, 0.02 s. `probe_timeout_override_needs_a_positive_integer`: 7 / " 7 " → 7 s; 0, -3, "soon", "" → 15 s. |
| 2 | fake adb + 1 s deadline | `wedged_adb_getprop_costs_the_deadline_not_the_sweep`: fake adb reports `emulator-5554 device`, its `shell getprop` execs `sleep 31.417`; positive control sees that sleep first; `probe_adb_devices_with` returns in 1.10 s with `found = 1`, row `emulator-5554` state=online detail=`android (device, getprop failed)`, and no `sleep 31.417` left. |
| 3 | full suite without the watchdog | `cargo test --workspace --no-fail-fast` at ec2010e, **no watchdog**: `binaries=25 passed=432 failed=0 ignored=1`, wall 4:09 (summed per-binary 242.3 s vs 248.0 s for the MCP-SCHEMA-STALE run). The known `queue_snapshot` flake did not fire. No adb process left afterwards (anchored count 0; the unanchored "adb procs left: 2" line in the log is the shell that ran the pattern — its own command line contains the text). |
| 4 | real machine | The flagship has the real thing: seep's `seep-demo` emulator (pid 1802705, up 2.5 days) is listed `device` by `adb devices -l`, and `adb -s emulator-5556 shell getprop` never returns (rc 124 at `timeout 10`). The pre-existing test `adb_absence_is_honest_zero`, which runs the real wrapper, took **15.04 s = the deadline** instead of forever. After deploy: `fleetd resources probe local` → stderr `… getprop … timed out after 15s, killed`, `local: tools=12 devices=1`, 15.86 s wall; `fleetd resources query local emulator-5556` → `state=online caps=["android","android-emu","android-x86_64"] detail=android (device, getprop failed)` — the old "present but getprop failed" wording, unchanged. Windows type gate: `cargo check --target x86_64-pc-windows-gnu -p probe --tests` and `--workspace` both clean. |

## Bugs found while proving it

- The first run of the orphan tests was red for the wrong reason: the
  unanchored `pgrep -f "sleep 31.417"` matched the Bash tool's own wrapper
  shell (the heredoc that wrote the test contains the marker text, and the
  whole command is that shell's argv). Anchored pattern + positive control
  now make the check sound in both directions (a broken pattern cannot pass).
- `yes x | head -c 300000` is not 300000 x's (it emits `x\n` lines) — the
  large-output test uses `tr '\0' x` on `/dev/zero` for an exact byte count.

## Carried

- PROBE-SCRIPT-DEADLINE [P3] (todo.md): the script face still has no cap.
- A healthy emulator costs the suite ~1 s for the same test; the 15 s is the
  wedged one. The emulator is the seep seat's — left alone.
- Windows: no process group, so `run_with_deadline` kills the child only; the
  three process tests are `cfg(unix)` and the Windows build is unaffected.
