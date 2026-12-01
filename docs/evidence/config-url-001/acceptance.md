# CONFIG-URL-001 acceptance — fleet address and port leave the source

Date: 2026-12-01 · Job: j1796084257fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/CONFIG-URL-001.md`
Trigger: user, mid IROH-HB-PERIODIC run — "为啥把这些url都写死在代码啊？这么脏吗".

Commit on main (pushed, `1908280..57e75cc`):

| hash | what |
|------|------|
| 57e75cc | refactor: one default port constant, flagship address leaves the source |

Binary at the end of the run: `fleetd 0.1.0+g57e75cc` on the flagship
(serve pid 1071161). work-runner not restarted — the only ship-facing
change is the relaunch script's no-unit branch, and work-runner has a unit.

## What was dirty

- `crates/tray/src/board.rs` spelled one machine's LAN address as the
  default flagship board (`DEFAULT_FLAGSHIP = "http://192.168.5.188:3790"`).
- `3790` was spelled in five production places: serve's default port and
  the Windows service args (`src/main.rs`), the infra self-probe
  (`scheduler/src/infra.rs`), the relaunch script for ships without a
  unit (`scheduler/src/selfupdate.rs`), and the tray's port.
- Tests copied the real LAN address as a sample.

## What landed

1. `fleetd_core::config::DEFAULT_PORT` names the port once; `parse_bind`
   (`"host:port"`) moved out of a closure in `src/main.rs` so the bind
   format is parsed in one place. Serve, the service args, the relaunch
   script template (`--port {port}`) and the infra probe read the constant.
2. infra self-probe reads the configured port: `local_face_port([serve]
   bind)`, default when absent or unparsable. Limit recorded: `infra-check`
   is its own process, so a `--port` given only on serve's command line is
   invisible to it.
3. The tray is dependency-free by design (core would drag iroh, tokio and
   rusqlite into a Windows tray), so it keeps a hand-mirrored
   `DEFAULT_PORT`; the bin crate pins `tray == core` at compile time via
   `include_str!` (relative to the source file, no cwd) and asserts
   `DEFAULT_FLAGSHIP` never comes back.
4. The tray's flagship address is resolved, not spelled: `FLEETD_FLAGSHIP_URL`
   (same variable the ship-side iroh liveness loop dials) →
   `%USERPROFILE%\.fleetd\dashboard.conf` `flagship=` → loopback
   `http://127.0.0.1:<DEFAULT_PORT>` (the architecture's default deployment
   is the flagship itself; a ship's tray says so in config). Only http(s)
   values are accepted; trailing slashes fold.
5. Tests use RFC 5737 addresses (`192.0.2.10`); the agent's first-run hint
   says `<flagship>:<port>`.

Not changed: serve's loopback bind default, dashboard.conf format, the
agent's `--flagship` persistence, SCHEMA_VERSION, production fleet.toml,
tray.exe on imac.

## Acceptance

| check | result |
|---|---|
| fleet address literals in `*.rs` | none (source-grep.log) |
| `3790` in production code | exactly two definitions: `core/src/config.rs:74`, `tray/src/board.rs:9`; every other hit is test code or a comment (source-grep.log, each hit classified) |
| `cargo test --workspace --no-fail-fast` | 25 binaries, **475 passed / 0 failed / 1 ignored**, exit 0 (workspace-tests.log; ran on the tree that became 57e75cc) |
| new tests | core `parse_bind_reads_host_port_and_refuses_the_rest`; scheduler `local_face_port_follows_the_config_and_falls_back_to_the_default`; tray `flagship_comes_from_env_then_conf_then_loopback` (+ `death_hook_carries_seat_placeholder_and_kind` now proves the hook carries the port it was given, 4000); bin `tray_default_port_mirrors_the_core_constant` |
| `fleetd infra-check` with the new CLI, old serve still running | `all hosts unchanged`; state `{"work-runner":"up","local":"up","imac":"up"}` (live-run.log) |
| flagship `systemctl --user restart fleetd` on 57e75cc | serve pid 1071161 reports `fleetd 0.1.0+g57e75cc`; `curl 127.0.0.1:3790/v1/iroh` → 200 with the live id and ports; tmux `pane-died` hook re-ensured with `127.0.0.1:3790/v1/events` (the port serve was given); work-runner beat landed 9 s after the restart against the new UDP port, `via=direct` (live-run.log) |
| imac tray keeps its board | `C:\Users\cui\.fleetd\dashboard.conf` written through `fleetd host ps1` (`flagship=http://192.168.5.188:3790`), read back; the file did not exist before; `FLEETD_FLAGSHIP_URL` unset there (imac-dashboard-conf.log). The running tray.exe is untouched and already reads this file |

Files: source-grep.log, workspace-tests.log, live-run.log, imac-dashboard-conf.log.

## Notes

- Direct `ssh imac 'powershell -File …'` printed only the PowerShell banner
  twice (cmd.exe is the ssh default shell there today, and the arguments
  did not reach it); `fleetd host ps1 imac <file>` ran the same script in
  586 ms — the host face is the path, not raw ssh one-liners.
- `dashboard.conf` on imac lives under the ssh user's profile
  (`C:\Users\cui`), which is also where the tray runs; the LocalSystem
  service's own profile is a different home and irrelevant to the tray.
