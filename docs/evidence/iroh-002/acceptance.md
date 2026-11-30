# IROH-002 acceptance — exec.req/exec.res over ALPN `fleetd/exec/1`

Date: 2026-12-01 · Job: j1796059123fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/IROH-002.md` · Design:
`docs/design/remote-exec-frame.md` + `remote-exec-route.md`

Commits on main (all pushed together):

| hash | what |
|------|------|
| b55b656 | feat: exec channel over iroh with local path, peer gate and audit |
| b9c0eec | fix: keep remote serve log in fleetd home on update restart |
| bd7cdf2 | fix: keep dialer endpoint alive through exec stream, restart unit on remote update |
| 2bd3c9e | fix: newline after exec stdout without trailing newline |
| 03ffcdb | fix: back off the hostexec exit poll so elapsed time is not a flat 40 ms |
| 1286c00 | fix: never map a peer endpoint to the ship's own host name |
| 1585b18 | feat: carry exec streams base64-encoded per the protocol spec |

Binary on both ships at the end of the run: `fleetd 0.1.0+g1585b18`
(work-runner serve pid 172784 under `fleetd.service`, single process;
flagship serve pid 93579 under `fleetd.service`, see §Flagship).

## Scope landed

1. `fleetd_core::iroh_proto`: `ExecRequest {cmd, timeout_ms?, workdir?}`,
   `ExecResult {exit, stdout_b64, stderr_b64, elapsed_ms, truncated, error?}`
   (streams base64-encoded as the task book specifies; `stdout()`/`stderr()`
   decode for readers), `ExecResult::to_frame()` — 4-byte BE length cap +
   JSON, `MAX_FRAME_LEN` 256 KiB; an oversize result halves the decoded
   streams on char boundaries (re-encoding) until the JSON fits and sets
   `truncated=true`. Exit conventions: 124 timeout, 126 refused, 1 spawn
   failure. CLI `--json` and the MCP tool return the decoded streams plus
   `via` and `endpoint`.
2. Accept side (`scheduler::iroh_face`): `accept_loop_with` branches on
   `conn.alpn()`; `handle_exec_conn` reads the frame, parses, runs the
   handler under `spawn_blocking`, writes the result frame. The default
   handler is the **known-peer gate**: the caller's EndpointId must be in the
   ledger table `iroh_endpoints` (registered by `hb-send`), otherwise
   `ExecResult::refused("unknown peer …")` — nothing is spawned, the refusal
   is still audited.
3. Local path: `dst == self` or `--local` → `exec_local` (same `hostexec`
   runner, `via=local`, audited as `[peer local] <cmd>`), no connection.
4. Dial side: `exec_remote` builds the endpoint, dials (bounded by
   `EXEC_DIAL_TIMEOUT` 10 s) and runs the round trip inside ONE `block_on`
   — an iroh `Connection` does not outlive its `Endpoint` (see bugs below).
5. CLI `fleetd iroh exec <endpoint-id|host|--local> <cmd> [--addr ip:port]
   [--timeout-ms N] [--workdir dir] [--json]`; remote exit code is the CLI's
   exit code; unreachable → non-zero with `unreachable: <id>: …`.
6. Audit: every exec (success, failure, timeout, refusal, local) goes through
   `store::oplog::record("local", "iroh_exec", "[peer <id>] <cmd>", …)`
   (called, not modified) → events row `kind=op.host.iroh_exec` + full text in
   `<oplog dir>/<id>.log`.
7. MCP tool `iroh_exec` (`host`, `command`, `addr?`, `timeout_ms?`,
   `workdir?`) → decoded streams + `via` + `endpoint` as JSON.
8. `hostexec`: `run_dur_in(host, cmd, timeout, cwd)`; the timeout branch now
   kills the whole process group (`kill -KILL -- -<pid>`), not just the
   `sh -c` child; the exit poll backs off 1→40 ms so elapsed is real.
9. `selfupdate`: `--restart` on a linux ship restarts `fleetd.service`
   (user unit) when present, else bounces a bare serve and keeps its log in
   `~/.fleetd/serve.log` (it went to `/dev/null` before).

## Acceptance items — live run (`live-run.log`, `workspace-tests.log`)

| # | required | observed |
|---|----------|----------|
| 1 | `--local 'hostname'` exit 0, via=local | `exit=0 elapsed_ms=40 via=local` → `coding`; audit rows 1022–1024 in the flagship ledger (`[peer local] hostname`, `exit 3` → exit=3) |
| 2 | flagship → work-runner `hostname` over iroh, direct | `exit=0 elapsed_ms=1 via=direct truncated=false` → `work-runner` (first pass 40 ms before the poll backoff); also by host name `exec work-runner 'hostname'`; `--json` carries stdout/stderr/elapsed; `exit 7` + stderr propagate as exit=7; `--workdir /tmp` → `/tmp` |
| 3 | unregistered peer rejected, no execution, event recorded | fresh identity `80f3c59b…` (HOME override, never hb'd) → `exit=126`, `error: unknown peer: endpoint id not registered by any heartbeat`; `/tmp/iroh002-stranger-pwned` absent on the ship; events row 207 + `oplog/207.log` carry the refusal |
| 4 | unreachable → explicit non-zero | wrong port: `Error: unreachable: f343033…: dial timed out after 10000ms (no --addr hint, relay disabled)` exit=1; no hint: `No addressing information available: No address lookup configured` exit=1 |
| 5 | `sleep 5 --timeout-ms 500` killed, exit≠0, elapsed≈500 | `exit=124 elapsed_ms=505`, stderr `TIMEOUT after 500ms: sleep 5`, `error: timeout`; marker test `sleep 5; touch /tmp/iroh002-leak` → `no-leak`, no children left under the serve |
| 6 | events row per exec | work-runner rows 201–214, one per exec, `kind=op.host.iroh_exec`, note carries exit/ms/`[peer <id>] cmd`; `~/.fleetd/oplog/<id>.log` holds the full text |
| 7 | unit tests + workspace green | iroh_proto 15, iroh_face 10, hostexec 15 (2 new), selfupdate 4, store 100 (endpoint lookups incl.) — `cargo test --workspace --no-fail-fast` at 1585b18: 25 binaries, **416 passed, 0 failed, 1 ignored** (`workspace-tests.log`) |
| 8 | English commit + push | table above; pushed to origin main |

Extra: oversize payload — `head -c 300000 /dev/zero | tr '\0' x` → `exit 0
truncated True stdout_len 150000` (one halving fits under 256 KiB).

## Bugs found live while proving the acceptance (all fixed in the commits)

1. **Timeout did not kill the command.** `sh -c` (dash) forks the command;
   `child.kill()` only killed the shell, the orphan `sleep` kept the pipe
   write ends and the pump-thread join blocked until it exited by itself
   (`sleep 5` at a 300 ms deadline reported 5006 ms). Fix: process-group
   kill; regression test `deadline_kills_the_forked_grandchild_too` asserts
   elapsed in 300..1000 ms.
2. **`endpoint driver future was dropped`** on the first live dial: the CLI
   built the endpoint in one `block_on` and read the stream in another; the
   `Connection` does not keep the `Endpoint` alive. Fix: one `block_on` for
   build + dial + round trip; regression test
   `exec_remote_keeps_the_endpoint_alive_through_the_stream` (also asserts
   unreachable → `Err` containing `timed out`).
3. **Second serve on work-runner** after the first redeploy: the old restart
   recipe was `pkill -x fleetd` + bare relaunch next to a `Restart=always`
   user unit → two serves on one ledger/flagship.sock. Stray pid killed by
   hand; recipe now restarts the unit when present (verified twice live:
   single pid, `NRestarts=0`, new UDP port in journald).
4. **Elapsed was a flat 40 ms** (the exit-poll sleep) — acceptance #5 read
   538 ms; with the backoff it reads 505 ms, a fast `hostname` reads 1 ms.
5. Tests writing audit rows through a temp ledger but the production oplog
   dir overwrote `~/.fleetd/oplog/1.log` — tests now set `FLEETD_OPLOG_DIR`
   (documented in the seat KB).
6. **A peer's heartbeat remapped the ship's own name to the peer's
   EndpointId** (`local -> <peer id>` on both ships) — see the host-name
   note below; 1286c00 + `exec local` fix, verified live on both serves.

## Honest notes

- **Transport**: iroh/QUIC over ZeroTier IPs as the UDP underlay only
  (`--addr 10.147.19.166:<port>`). No network config was touched. Relay is
  still `RelayMode::Disabled`; deploying one (IROH-003) is what removes the
  `--addr` hint. SSH was used only to deploy the binary (selfupdate recipe)
  and to read the ship's ledger — never as the exec channel.
- **Streams are base64 on the wire (`stdout_b64`/`stderr_b64`, per the task
  book; landed in 1585b18 after a first cut shipped plain strings)** — the
  frame can carry non-UTF-8 bytes (unit test
  `exec_result_wire_carries_bytes_that_are_not_utf8`), but the runner side
  still decodes with `host run`'s lossy `clean_text` before encoding, so
  raw-byte output end to end, fragmentation and gzip remain todo IROH-006.
  Oversize output is **truncated**, not fragmented. Reconciled in the design
  doc header.
- **Known-peer gate is existence-only**: an EndpointId stays admitted once
  hb-registered; `last_seen_at` is not enforced as freshness. Acceptable for
  the current fleet (identities are public keys, hb is the only writer);
  tightening it belongs with IROH-003/IROH-004 route state.
- **Host-name resolution trusts the heartbeat claim (open, IROH-007, P1)**:
  the accept side writes the peer's self-reported `host` into
  `iroh_endpoints`, so a peer that can reach the hb port can park its own
  EndpointId under any name and redirect `fleetd iroh exec <host>` on this
  ship to itself. Exec by EndpointId is not affected (the gate is by id).
  Found live while reading the flagship ledger after the reverse-direction
  test: my own `hb-send` without `--host` had written `local -> <peer id>`
  on BOTH ships (`local` is the placeholder every unconfigured ship sends).
  1286c00 stops registering a claim of the ship's own name (`local` or
  `FLEETD_SELF_HOST`) and makes `exec local` take the local path without
  consulting the ledger; the two bad rows were removed by hand. An allowlist
  against the configured hosts is the open follow-up.
- `fleetd update --host … --restart` prints `shipped-hash -> remote-now`
  (`from` is the builder's `BUILD_HASH`, not a probe of the ship) — pre-
  existing convention across local/windows/linux paths, left as is.
- The two `sleep` processes seen on work-runner during §5b belong to other
  jobs (ppid 161743/160197, not the serve); the marker test is the
  authoritative check.

## Flagship

The production flagship serve (`fleetd.service`, ExecStart
`target/release/fleetd serve --no-tray`) was restarted with
`systemctl --user restart fleetd.service` on the final binary so the accept
side (exec + known-peer gate) is live on the flagship too; reverse direction
work-runner → flagship `hostname` over iroh (`coding`, 3 ms, audited with the
ship's peer id) is in `live-run.log`.

Not modified (sibling seats' dirty files, untouched): `crates/core/src/planner.rs`,
`reviewer.rs`, `singleinstance.rs`, `crates/scheduler/src/afunix_win.rs`,
`crates/store/src/oplog.rs`; untracked `.test-run.log`, `dashboard/dist/`
not staged.
