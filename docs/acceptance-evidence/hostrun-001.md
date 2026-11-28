# FLEETD-HOSTRUN-001 acceptance evidence

Date: 2026-11-29
Head at evidence: `927565f` (binary `fleetd 0.2.0+g927565f`, built AFTER
commit, deployed via `fleetd.service` restart)
Task: fleetd-native remote execution five-piece — `host run/ps1/shot/log/
put/get` replaces the hand-rolled one-off ps1/scp sessions agents used on
imac. R1 scope: run/put/get over the existing `Host` config, output
cleaner (ANSI/OSC/banner/progress noise), timeout kill with process-tree
handle, exit-code verification (failures never silent).

## Deliverables

- `crates/core/src/hostexec.rs` — std-only core: decode (UTF-8/UTF-16LE
  BOM + bare-UTF-16LE heuristic), cleaner (ANSI CSI/OSC, CR/LF repair for
  UTF-16-misread pairs, blank-tail trim), `run` (local `sh -c`/`cmd /c`
  or ssh with `ConnectTimeout=8/BatchMode`, process-group kill on unix,
  40 ms poll, TIMEOUT outcome + exit 124), `run_checked`, `put`/`get`
  (scp), `ps1` (push-execute-delete, hashed name,
  `$ProgressPreference` silenced), `shot` (windows via schtasks
  Interactive; macos `screencapture -x`; linux
  gnome-screenshot/scrot/import), `log_tail` (windows
  `Get-Content -LiteralPath -Tail`, unix `tail -n`), 13 unit tests.
- `src/main.rs` — `fleetd host {hosts,run,ps1,shot,log,put,get}` with
  `--timeout`; stdout = cleaned output only, `[host] exit N in Xms`
  status line on stderr; child exit code propagates, timeout = 124.
- `crates/mcp/src/mcp_server.rs` — `host_run` / `host_ps1` / `host_shot`
  MCP tools (blocking work on a worker thread; shot saved to
  `~/.fleetd/shots/<host>-<ts>.png`; errors returned as text, never
  panic).

## Acceptance: imac Godot chain replay (live, 2026-11-29)

The whole chain the hand-rolled session did on imac, replayed through
fleetd faces only — zero manual ssh/ps1/scp:

| # | step | face | result |
|---|------|------|--------|
| 1 | diagnostics | `host run imac` | ver/system/dir in one line, 0.28 s round trip |
| 2 | file push | `host put imac <local> <remote>` | ROUNDTRIP-IDENTICAL (put → get → byte-compare) |
| 3 | import+export | `host ps1 imac <replay script>` | presets found, import-exit=0, export-exit=0, `BUILT C:\Users\cui\ikunism_build\ikunism.exe 104.5MB`, ~9.2 s |
| 4 | interactive launch | `host run imac` + schtasks /IT bat | ikunism.exe running (PID 12088, session 2, logged-on desktop) |
| 5 | screenshot | `host shot imac` | real desktop 6293×2560 PNG (836 KB), ~3.0 s round trip |
| 6 | log tail | `host log imac <godot log>` | clean UTF-8 tail, no mojibake |
| 7 | output paste-ability | all faces | ANSI/OSC stripped, CRLF repaired, no `\r` noise; windows cmd-builtin codepage mojibake remains a known gap (below) |
| 8 | timeout kill | unit tests + local forced | TIMEOUT outcome, process-group kill, exit 124 |
| 9 | exit-code verify | all faces | non-zero remote exit → error surfaced, never silent |
| 10 | MCP face | stdio JSON-RPC | `tools/list` shows host_run/host_ps1/host_shot; host_run live round trip to imac OK |
| 11 | tests | `cargo test --workspace` | 25 test binaries ok; core 101 passed incl. 13 new hostexec tests |
| 12 | latency budget | steps 1–5 | round trip < 10 s per call (9.2 s worst = Godot export itself) |
| 13 | residue | `host ps1` cleanup check | zero `fleetd-*` files left in `C:\Users\cui` (删除后复核 = 找不到文件) |

Replay chain script kept at `~/.fleetd/replay/ikunism-export.ps1`.

## Known limitations (honest deviations)

- `chcp 65001` prefix cannot fix cmd *builtin* output on a console-less
  ssh session (OEM/GBK mojibake for `dir` etc.). PowerShell faces set
  `[Console]::OutputEncoding = UTF8` and are clean. Prefer `host ps1`
  over `host run` with cmd builtins on windows.
- `host shot` on windows requires a logged-on interactive session;
  ssh-spawned `CopyFromScreen` runs in session 0 and yields "handle is
  invalid" (black). The schtasks `/IT` channel is the only route — the
  implementation enforces single-token `/TR` via a .bat wrapper (schtasks
  tasks start in system32, so the bat uses `%USERPROFILE%` absolute
  paths inside).
- Full-screen capture only; `--window` targeting not implemented (R1).
- Bare-UTF-16LE detection is a heuristic (NUL-count based); BOM-bearing
  output (PowerShell `>>`) is exact.
