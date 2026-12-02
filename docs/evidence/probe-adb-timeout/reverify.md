# PROBE-ADB-TIMEOUT re-verification — the cap still holds

Date: 2026-12-03 · Job: j1796066145fleetd (re-dispatch) · Seat: fleetd

The original fix (ec2010e + 90f0d47) landed on 2026-12-01 and was already
checked off todo.md. This run is a fresh re-verification of PROBE-ADB-TIMEOUT
against main as it stands, following the srcqueue-001 pattern: re-run every
acceptance item, record the numbers, no code change.

Commits on main (pushed, unchanged by this run):

| hash | what |
|------|------|
| ec2010e | fix: probe commands run under a deadline so a wedged adb cannot hang the sweep |
| 90f0d47 | fix: probe script faces run under a deadline |

## Acceptance re-run (task book §验收)

| # | item | result |
|---|------|--------|
| 1 | `run_with_deadline` unit tests | `cargo test -p probe --lib`: **43 passed, 0 failed, 15.03 s**. The real `adb_absence_is_honest_zero` (runs the real `probe_adb_devices` wrapper) finished in 15.03 s = exactly the 15 s deadline — the wedged seep emulator is still wedged (`adb -s emulator-5556 shell getprop` still hangs) and the cap, not forever, is what ends it. `deadline_kills_a_wedged_command_and_its_children` (anchored orphan detector + positive control) and `deadline_runner_drains_large_output_without_deadlock` (300 KB stdout / 200 KB stderr exact lengths) both ok. |
| 2 | fake adb + 1 s deadline | `wedged_adb_getprop_costs_the_deadline_not_the_sweep` ok — the fake adb reports `emulator-5554 device`, its `shell getprop` execs `sleep 31.417`; `probe_adb_devices_with` returns in 1.10 s with `found = 1`, row state=online detail=`android (device, getprop failed)`, no `sleep` left (anchored count 0 after a positive control saw it live). |
| 3 | full suite without the watchdog | `cargo test --workspace --no-fail-fast` at main (ec2010e tree), **no watchdog**: rc=0, 28 test-result lines, **627 passed, 0 failed**, wall 44 s. The `pgrep -af "adb -s"` sweep during the run saw the in-flight probe processes and a follow-up sweep saw none — no orphans. |
| 4 | real machine + type gate | `fleetd resources probe local` → stderr `… getprop … timed out after 15s, killed`, then `local: tools=10 devices=1`, rc=0, no adb wedge left behind. `fleetd resources query local emulator-5556` → `state=online caps=["android","android-emu","android-x86_64"] detail=android (device, getprop failed)` — the old wording, unchanged. Windows build not broken: `cargo check --target x86_64-pc-windows-gnu -p probe` clean (46.9 s; the first attempt only timed out on the cold target fetch, re-run passed). |

## State assessment

- Nothing regressed. All four acceptance items pass with the same numbers as
  2026-12-01 (the original run: 432 passed / 4:09 wall then; this tree now
  carries 454+ tests from later commits, so the workspace count is higher).
- The seep `seep-demo` emulator (a different seat's asset) is still wedged on
  `getprop` — every `resources probe local` pays the 15 s cap. That is the
  design working as intended; left alone.
- The two carried items are unchanged and still open: PROBE-SCRIPT-DEADLINE
  is [x] (90f0d47); the ps1 face live run was never exercised (Windows ships
  unreachable then) and remains the only un-live-covered path.

## No new lessons

No new traps hit on this re-run — the only hiccup was the cold
windows-gnu target check timing out once and passing on re-run, already
covered by the KB's timeout guidance.
