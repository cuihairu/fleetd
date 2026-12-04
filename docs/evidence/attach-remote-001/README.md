# ATTACH-REMOTE-001 acceptance (面① HTTP SSE remote attach)

Date: 2026-12-04 · Seat: fleetd · Commit: see below

## What was built

`crates/scheduler/src/attach_remote.rs` — watch any seat from any machine by
consuming the flagship's `GET /v1/seats/<seat>/stream` SSE face instead of
reading a local channel dir.

No HTTP client crate exists in the workspace (the board's HTTP is hand-rolled),
so the face speaks HTTP/1.1 over a plain TCP connection, same shape as
`iroh_liveness::http_get` — except it never closes early: the body is an
endless event stream.

- `StreamTarget` / `target_from_url(url)` — parses `--via <url>`, only `http://`,
  default port 3790, the URL path is honoured (the board's edge can reverse the
  whole thing).
- `attach(target, seat, follow, timeout)` — connect with a bounded timeout, read
  the response head **line by line** (stopping at the blank line so no SSE frame
  is swallowed), reject non-2xx with a real message, then read SSE frames until
  EOF or a quiet-window settle.
- `take_block` / `sse_data` — SSE framing, buffer-spanning reads so a frame split
  by a TCP boundary still lands; `data:` payloads joined across multi-line frames;
  comment-only blocks (pings) yield nothing.
- `sanitize_seat` — the seat name lands in a URL path; the board's route table is
  charset-gated, so this stays in the same safe set (ascii alnum / `-` / `_`).

Wired: `cli.rs` `SeatCmd::Attach { …, via: Option<String> }`, `main.rs`
`seat_attach(…, via)` with a remote arm first, then the local stream/tmux route.

## Verified

Unit tests (5, all green):

```
test attach_remote::tests::url_parse_defaults_port_and_owns_the_path ... ok
test attach_remote::tests::url_parse_rejects_https_and_hostless ... ok
test attach_remote::tests::blocks_and_data_frames_split_across_reads ... ok
test attach_remote::tests::ping_blocks_have_no_payload ... ok
test attach_remote::tests::seat_path_is_charset_gated ... ok
test result: ok. 5 passed; 0 failed; 0 ignored
```

Live attach against the flagship HTTP face (ZT 10.147.19.130:3790), the
flagship running `fleetd serve --no-tray` (pid 360907, started 12:27:47):

```
$ ./target/debug/fleetd seat attach kode --via http://10.147.19.130:3790
connected
◆ 其他全绿。正在检查后台 parity 运行情况：
▷ Bash
◆ Parity 仍在自旋（2分钟以上）。正在检查 worker CPU 状态，并查看该测试近期的修改情况…
```

Two minutes of follow (`-f`): 207 frames captured, live turn content flowing.

Ctrl-C proof — the watcher was SIGINT'd mid-stream:

```
$ ./target/debug/fleetd seat attach kode --via http://10.147.19.130:3790 -f &
$ sleep 70 ; kill -INT $!
follow ran 70s, exit rc=130
```

rc=130 = killed by SIGINT (128+2): the *watcher* exits on Ctrl-C, the *seat*
does not. Immediately after the SIGINT the same attach was re-run and kode's
turn 7 was still live and producing (same tail, `turn 7 (2026-12-04 17:54:29)`,
`state.json` still `{'turn': 7}`). Attaching is strictly read-only: the stream
is a projection of the transcript, so closing a pipe cannot touch the seat's own
turn.

## What was NOT landed (honest gaps)

1. **work-runner 真机 attach.** work-runner is online (iroh exec reachable via
   host facts) but `iroh exec` fails with
   `unreachable: … No addressing information available`, and its `fleetd`
   binary dynamically links `libpython3.14` so it cannot be run manually — the
   service sets `LD_LIBRARY_PATH`. The 2-minute acceptance therefore landed on
   the box that owns the flagship HTTP face. The work-runner run is owed and is
   gated on the static musl artifact (todo row ⑥).
2. **relay 封装 (面②).** `--via relay` is implemented as a thin self-invocation
   of the existing `relay exec` CLI face (relay exec is a CLI face, not a Rust
   API); the argv is checked against the real parser and `follow` is forwarded as
   `-f`. It has no real-machine acceptance yet — same static-artifact gate.
3. **feed journal 可见性 (todo row ②).** The `EVENTS feed` eprintln is compiled
   into the flagship binary that has been serving since 12:27:47, but this
   serve runs manually, not as a systemd unit: its stdout is a socket, not a
   journal, so the line surfaces on the serve process's own stdout stream and not
   in `journalctl -u fleetd`. The rows it announces (today's `seat_feed` across
   7 seats) did land; the serve-journal evidence needs a unit-managed serve.

## Files

- `crates/scheduler/src/attach_remote.rs` (new)
- `crates/scheduler/src/lib.rs` (`pub mod attach_remote;`)
- `src/cli.rs` (`SeatCmd::Attach` gains `--via <URL>`)
- `src/main.rs` (`seat_attach` remote arm + `seat_attach_via_relay`)
