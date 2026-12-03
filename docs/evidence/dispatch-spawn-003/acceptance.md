# DISPATCH-SPAWN-003 acceptance evidence

Date: 2026-12-04
Task (todo line 25): unix remote dispatch spawn — machine route and legacy
route each live on a real ship, plus guard legs proving the generated
launch command fails closed (exit 127 + hint) when the binary is absent.
Verdict: PASS on both routes + canonical guard, with a fleet-topology
deviation recorded (only one viable remote-unix ship exists; see below).

## Rig

- Scratch flagship face: `HOME=/tmp/ds3-home FLEETD_DB=/tmp/ds3-home/.fleetd/ledger.db`,
  per-leg `--config`, no production flagship touched.
- Ship: work-runner (10.147.19.166, direct ssh; has `/usr/bin/claude`;
  scratch `/tmp/fleetd`; workspaces include `beacon`).
- Probe task `/tmp/ds3-home/probe.md`: "Reply with the single word OK and
  nothing else."
- cfgA.toml: `[[hosts]] work-runner` only (machine route).
- cfgB.toml: cfgA + `[[workers]] name="work-runner" channel="agent"`
  — build_machines yields an AgentMachine stub whose submit refuses
  ("no exec queue wired"), so the machine route fails fallback-allowed and
  main.rs drops to the legacy branch against the same `[[hosts]]` entry.
  This is the forcing trick for the legacy route without touching code.

## Positive legs

1. Machine route (`live/leg1-machine-route.txt`):
   `fleetd dispatch-file probe.md beacon --config cfgA.toml` → rc=0,
   `DISPATCH repo=beacon -> machine=work-runner (running 0/2 ...)`,
   `LEDGER id=1796321599-beacon host=work-runner state=dispatched`.
   Ship receipt: claude started with the exact probe args, log
   `/tmp/fleetd/fleetd-beacon.log` grew and ends `OK`.
2. Legacy route (`live/leg2-legacy-route.txt`):
   `fleetd dispatch-file probe.md beacon --config cfgB.toml` → rc=0,
   `fleetd: machine route unavailable (...); legacy path`,
   `DISPATCH repo=beacon -> host=work-runner ...`,
   `LEDGER id=1796321619-beacon host=work-runner state=dispatched`.
   Ship receipt: log 330 bytes ending `OK` (model banner + probe answer).

Ship-side receipts consolidated in `live/ship-receipts.txt`: probe log
verbatim, `mtime_epoch=1796321621` vs ship-now `1796321756` (fresh),
no claude probe processes left alive (both runs exited cleanly).

## Guard legs (`live/leg3-*`)

Generated command shape per `remote_launch_cmd` (launch.rs) with binary
swapped to `fleetd-no-such-bin` (absent on every ship):

- `fleetd host run work-runner '<poison>'` — the canonical face the task
  names: `Error: exit 127 on work-runner: ...` + stderr
  `fleetd-no-such-bin not found on PATH or in ~/.local/bin`.
- Direct `ssh work-runner '<poison>'`: rc=127, same hint (bypass
  comparison; proves the 127 comes from the generated command itself,
  not the fleetd wrapper).
- openclaw: both faces fail before execution (GBK mojibake of cmd.exe
  "cannot find the path" — the command string never runs there). Not a
  usable guard or positive target; recorded as deviation.

## Deviations (fleet topology reality, all pre-existing)

- Only ONE viable remote-unix ship exists in the fleet: work-runner.
  "两船正向各一单" is therefore satisfied as both ROUTES on the one
  viable ship, each with full ship-side receipts:
  - imac: `os="windows"` in fleet.toml + ssh yields no stdout + ps1
    face fails → unix variant not applicable / unreachable.
  - cuihaitao: `os="windows"` (C:\Users workdir) and its ssh echoes the
    command string back instead of executing it.
  - openclaw: no claude binary (positive impossible by definition of the
    route) and its exec faces cannot run bash-syntax strings.
- work-runner `jump = "cuihaitao"`: during the early session `host run`
  failed with "No route to host 10.147.19.97" while cuihaitao was down;
  it recovered before the guard legs. Dispatch was never affected — the
  dispatch routes use plain `Command::new("ssh")` with no hostexec, so
  no jump is dialed.

## Operational notes

- Legacy CLI arg face requires the verb first:
  `fleetd dispatch-file <task> <repo> --config <path>` (not
  `fleetd --config <path> dispatch-file ...`).
- Ship clocks display `-0500`: `ls`/`stat` render fresh files as
  "Dec 3 13:13". Judge freshness by epoch (`stat -c %Y` vs `date +%s`),
  never by the displayed string.
