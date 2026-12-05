# FLEET-REMOTE-VIEW-001 face 1 — work-runner terminal attach, kode live stream

Schedule row ⑧ acceptance: **work-runner terminal attach kode 流式 2 分钟**.
The gate (schedule row ⑥, the self-contained runtime bundle) landed earlier
today; this is the real-machine leg that was owed since ATTACH-REMOTE-001
(2026-12-04, whose 2-minute proof ran on the flagship box itself).

## Setup

- Watcher machine: **work-runner** (Debian 13, ZeroTier 10.147.19.166).
- Binary: the row-⑥ self-contained bundle at `~/fleetd-static-probe/fleetd`,
  sha256 prefix `c7a59c4bf9afcbc9`, `fleetd 0.1.0+g6ffcee7`, run under
  `env -i HOME=$HOME` — no `LD_LIBRARY_PATH`, no system libpython (that is
  the whole point of the bundle; DT_RPATH `$ORIGIN` + bundled libpython3.14).
- Flagship: `fleetd serve --no-tray` on the flagship box, TCP face bound
  `0.0.0.0:3790`; watcher connects over the fleet ZeroTier net.
- Seat: **kode** (stream executor, channel `~/.fleetd/seats/kode` on the
  flagship box, stream.jsonl served live by the SSE face).

## What ran

A read-only probe task was fired at the kode seat
(`fleetd seat fire kode /tmp/kode-probe-task.md` → dispatch 231, runner pid
3174588) so the stream carries a live turn, then on work-runner:

```
$ cd ~/fleetd-static-probe
$ timeout 135 env -i HOME=$HOME ./fleetd seat attach kode \
    --via http://10.147.19.130:3790 -f > attach-kode.log 2>&1
attach rc=124            # 135 s elapsed — the timeout cut the watcher
$ wc -l attach-kode.log  # 205 lines, 66935 bytes
```

Full raw capture: `attach-kode-135s.log` (this directory).

## Result

- First line `connected`; the log then carries kode's real transcript as it
  grew: the tail of kode's turn 12 (parse-defect finding, Edit/Bash tool
  lines, `■ result success dur=32ms`) **and** turn 13 answering the probe
  task — `**Probe reply (dispatch /tmp/kode-probe-task.md, read-only — no
  files touched, no commit):**` with the project summary and
  `2026-12-05 14:51 CST`. Continuous streaming across the whole 135 s window.
- The `timeout` kill (rc=124 = SIGTERM to the watcher) severed only the
  attach projection: kode's turn kept running afterwards
  (`~/.fleetd/seats/kode/state.json` → turn 13 `phase:running`), same
  read-only contract ATTACH-REMOTE-001 proved with SIGINT (rc=130).
- No code changed for this face: the `--via <url>` SSE attach landed
  yesterday (ATTACH-REMOTE-001); the row-⑥ bundle was the missing leg.

## Transport note (honest scope)

This leg rides the fleet ZeroTier net straight to the flagship's HTTP SSE
face (`--via http://10.147.19.130:3790`) — the machine has an HTTP path, so
the relay arm (`--via relay`, the no-HTTP-path fallback, ATTACH-REMOTE-001
face 2) was not exercised. Its real-machine acceptance stays owed, unchanged
(schedule row ⑤ wording: "work-runner 无直达路径同验").

## Side effects recorded honestly

- The first fire attempt went out as `fleetd dispatch-file ... kode --force`,
  whose machine-route pick sent it to **imac** (row `1796453363-kode`,
  host=imac) — a read-only probe task on a wrong host. It runs bounded and
  its row joins the known leak backlog (the backfill sweep reports **95
  dispatched rows past the window across 44 host/repo groups, closes 0 —
  "no signal stays open"**; that backlog is a pre-existing board item, this
  adds one row to it). The stream-seat face `fleetd seat fire kode` is the
  correct fire path for stream seats and is what the acceptance used.
- An earlier queue dispatch (`j1796453167kode`, MCP `fleet_dispatch`) stays
  queued/unclaimed — queue jobs are claim-based and kode's idle runner does
  not poll; the serve dispatcher did not hand it to kode during this window.
  Harmless (same read-only text) and left as found.
