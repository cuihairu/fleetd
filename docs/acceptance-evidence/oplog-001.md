# FLEETD-OPLOG-001 acceptance evidence

Date: 2026-11-29
Head at evidence: `925eaa9` (binary `fleetd 0.2.0+g925eaa9`, built AFTER
commit, deployed via `fleetd.service` restart; feature commit `3c48235`,
pipe-drain fix `925eaa9`)
Task: capture every host operation (run/ps1/shot/log/put/get) twice — an
events row (kind `op.host.<op>`, payload JSON in note: host/cmd/exit/ms/
output_ref) and the full output text at `~/.fleetd/oplog/<event id>.log`
— plus serve read faces and a CLI `--log` copy.

## Deliverables

- `crates/store/src/oplog.rs` — capture core: `record` (events row →
  learn the id → write the .log → payload JSON with a truncated cmd copy;
  big text never enters the db), `list` (host/kind filters), `read_log`
  (integer id by construction, no path escape), 5 unit tests.
- `src/main.rs` — every host CLI op calls `capture` (best effort: a
  capture failure warns, never fails the op); `--log PATH` saves a plain
  output copy; `--timeout` parsing gained a sibling.
- `crates/mcp/src/mcp_server.rs` — host_run/host_ps1/host_shot record the
  same rows.
- `crates/scheduler/src/events.rs` — `GET /v1/oplog?n=&host=&kind=` (JSON
  list, clamp 1..500) and `GET /v1/oplog/<id>.log` (text/plain via a
  Cell flag in the response writer); admission per `token_ok` (read-face
  policy; exposure decided by the bind address, same as the board faces).
- Storage dir is `~/.fleetd/oplog/`, NOT a host scratch: serve hands out
  these files, so they live on the flagship disk and survive reboots
  (/tmp scratch would not).

## Acceptance results (live, 2026-11-29 07:1x–07:2x, real imac + flagship)

| # | check | result |
|---|-------|--------|
| 1 | `host run imac "echo OPLOG-TEST-MARK"` → `/v1/oplog?n=1` | row present: cmd=`echo OPLOG-TEST-MARK`, exit=0, ms=281, ref=`161.log` |
| 2 | big output via ps1 face (2000 lines) | stdout 120,893 B complete (`LINE-2000` tail), exit=0 |
| 3 | >10KB row discipline | db note = **79 B** (ref only, `166.log`), endpoint `/v1/oplog/166.log` = **120,972 B** full text |
| 4 | content type | `.log` endpoint answers `text/plain; charset=utf-8` |
| 5 | filters | `?host=imac` → only imac ops; `?kind=op.host.shot` → correct empty |
| 6 | cross-machine (real second computer: imac over ZT) | `Invoke-WebRequest http://10.147.19.130:3790/v1/oplog?n=1` → same JSON; `/v1/oplog/161.log` → same full text |
| 7 | `--log` copy | `host run imac hostname --log /tmp/oplog-copy.txt` → file holds `imac` + stderr line `log copy -> …` |
| 8 | MCP face capture | stdio JSON-RPC host_run → events row 172 with exit/ms/ref |
| 9 | multi-caller capture | sibling session's imac ops (dotnet/FlaUI install) captured by the same face — every caller on the ship records |
| 10 | timeout capture | a timed-out op recorded exit=124, ms=60023 (capture works for failures too) |
| 11 | tests | workspace 25 test binaries ok (store 65 incl. 5 new; core 111 incl. 1 new regression) |

## Bug found and fixed during acceptance

The big-output check (item 2) exposed a **pre-existing HOSTRUN bug**
(`3c48235`'s own suite landed it in HOSTRUN-001): `hostexec::run` polled
`try_wait` without ever reading the pipes, so any child writing more than
the ~64KB pipe buffer blocked on write forever and the timeout killed
healthy work (earlier Godot replays survived only because outputs were
filtered to tiny tails). Fixed in `925eaa9`: pump threads drain stdout/
stderr to EOF concurrently (EOF the moment the child exits or is killed;
timeout path joins both pumps), regression test
`run_drains_output_larger_than_pipe_buffer` (128KB through `head|tr`).

## Known limitations (honest deviations)

- Only ops launched from this ship are captured (CLI/MCP on the flagship
  land in the flagship ledger). A ship running `fleetd host …` locally
  records into its own ledger/serve — coherent, but there is no
  ship→flagship oplog forwarding (R1 scope).
- tier-2 note: oplog rows use the events table's `note` column for the
  payload JSON, so `note` is no longer free-form for `op.host.*` rows
  (they are the only writers of that kind).
- Windows cmd-builtin codepage mojibake limitation inherited from
  HOSTRUN-001 applies to captured output too (use the ps1 face).
