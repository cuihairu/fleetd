# GATEWAY-FORWARD-001 · AI model requests forwarded over the mesh — acceptance

Design: `docs/design/gateway-forward.md` (实现记录 section lists what was decided while building).
Code: `crates/scheduler/src/gateway.rs` (the face), `crates/scheduler/src/iroh_face.rs`
(accept dispatch on `fleetd/gateway/1`), `crates/core/src/iroh_proto.rs` (`ALPN_GATEWAY`),
`src/main.rs` (`gateway::start_from_env()` in `run_serve_cli`).

All runs below were made on 2026-12-02 on the flagship machine (Linux, 14 cores), with the
real Bifrost (`maximhq/bifrost:v2.6.0`, `127.0.0.1:8081`) behind the face for 1 and 2, and
`gateway_sim fake-upstream` (deterministic timing) for 3 and 4. No second `fleetd serve` was
started: the two ends of the mesh hop run as separate processes from
`crates/scheduler/examples/gateway_sim.rs`, which links the same `scheduler::gateway` code
serve runs (`run_ship` on the ship side, `spawn_accept_face_full` + `serve_gateway_conn` on
the flagship side). Loopback stands in for the LAN hop; the face is tokio TCP + iroh streams
with nothing platform-specific in it.

Replay: `cargo build -p scheduler --example gateway_sim`, then
`BF_VK=<bifrost virtual key> docs/evidence/gateway-forward/run-sim.sh all`
(`models | stream | gate | degrade` run one at a time; `WORK=<dir>` keeps the logs). The
script never prints the key; nothing below contains it.

## 1. Non-streaming: `/v1/models` via the ship == direct

```
== 1 non-streaming: GET /v1/models through the ship (127.0.0.1:18081) vs direct (127.0.0.1:8081)
-- without the key:
direct  http=401 time=0.001704s
via ship http=401 time=0.033595s
-- with x-bf-vk:
direct  http=200 time=1.079379s bytes=15308
via ship http=200 time=1.260521s bytes=15308
body: identical apart from Bifrost's per-entry created second (88 models, 15308 bytes via ship)
-- models via ship: 88 models: deepseek/deepseek-flash, magpie/auto/gpt-6-luna, magpie/codex/gpt-5.6-luna, magpie/codex/gpt-5.6-sol, magpie/codex/gpt-5.6-terra, magpie/codex/gpt-6-astra, magpie/codex/gpt-6-luna, magpie/codex/gpt-6-sol ...
-- ship log:
1796144183.027 fleetd gateway: sim-ship: flagship f41234… up, listening on 127.0.0.1:18081
1796144183.148 fleetd gateway: #1 127.0.0.1:45114 <-> flagship f41234… up=88 down=837 bytes in 47 ms
1796144185.493 fleetd gateway: #2 127.0.0.1:45126 <-> flagship f41234… up=141 down=15857 bytes in 1261 ms
-- flagship log:
1796144183.147 fleetd gateway: 8a94c7… forwarded up=837 down=88 bytes in 18 ms
1796144185.492 fleetd gateway: 8a94c7… forwarded up=15857 down=141 bytes in 1252 ms
```

(Bifrost stamps every model entry with the current second in `created`, so two requests a
second apart differ in that one field; the script compares everything but it.)

## 2. Streaming: SSE chunks reach the ship one by one

`POST /v1/chat/completions` with `"stream": true`, `curl -N`, one wall-clock stamp per
SSE line as curl prints it:

```
model: deepseek/deepseek-flash
first chunk at +0.13s, last at +0.93s, 86 data lines, curl total 0.94s
inter-chunk gap: min 3 ms, median 5 ms, max 172 ms
first 3 lines:
  +0.13s data: {"id":"67dfaaef-…","choices":[{"index":0,"finish_reason":null,"logprobs":null,
  +0.31s data: {"id":"67dfaaef-…","choices":[{"index":0,"finish_reason":null,"logprobs":null,
  +0.46s data: {"id":"67dfaaef-…","choices":[{"index":0,"finish_reason":null,"logprobs":null,
last line:
  +0.93s data: [DONE]
-- ship log:
… fleetd gateway: #2 127.0.0.1:45142 <-> flagship d2df1f… up=351 down=58433 bytes in 708 ms
```

First chunk 0.13 s after the request, the stream goes on for another 0.8 s with 86 lines
landing at distinct instants: nothing is buffered whole (a buffered pipe would stamp every
line at +0.93 s).

## 3. Concurrency gate: 17 connections, the 17th refused at once, the first 16 complete

Cap 16 (`--max 16`, default), upstream holds every request 12 s:

```
-- 16 requests in flight (held by the upstream); the 17th now:
17th: curl exit 56 (reset by peer) after 0.03s, http 000
-- the 16 held requests, after the upstream let go (http codes):
200 200 200 200 200 200 200 200 200 200 200 200 200 200 200 200
of the 16: 16 answered 200 with the models body, took 10.42s from the 17th attempt (the upstream holds 12 s)
-- flagship log: 1 refused, 16 forwarded
1796144398.787 fleetd gateway: refused stream from 4e28d0…: 16 stream(s) already forwarded, cap 16
-- ship log for the 17th:
1796144398.787 fleetd gateway: #17 127.0.0.1:38792 <-> flagship 30e993… up=0 down=0 bytes in 9 ms (cut)
```

The 17th is reset 30 ms after it connects (not parked); the 16 keep their slots and all
complete with the body once the upstream answers. `gate_resets_the_stream_past_the_cap_and_recycles_slots`
covers the same at unit level (17th reset, slot freed when one of the 16 ends, next one in).

## 4. Degrade: flagship killed → refused well inside 30 s; restarted → listener back

Upstream holds every request 60 s; three requests in flight (the first one's client already
gave up at its own 2 s timeout); the flagship process gets SIGTERM at t=0 (a `systemctl
restart fleetd` in the small: same key, same id, a new UDP port when it comes back).

```
-- new connections, one per second (curl -m 2; exit 7 = refused, 56 = reset, 28 = hung):
   +2.02s  exit 28 http 000
   +5.05s  exit 28 http 000
   +6.08s  exit 7 http 000
   refused after 6.10s (bound: 30 s)
   in-flight request 1: curl exit 56 (reset by peer) at +5.02s after the kill
   in-flight request 2: curl exit 56 (reset by peer) at +5.02s after the kill
-- ship log, relative to the kill:
   +5.02s  fleetd gateway: #4 …: not forwarded: dial ba6cce… timed out after 5000 ms (1 consecutive dial failure(s))
   +5.02s  fleetd gateway: sim-ship: flagship unreachable (connect 127.0.0.1:18555: Connection refused (os error 111)); listener 127.0.0.1:18081 closed, new connections are refused until it is back
   +5.03s  fleetd gateway: sim-ship: 3 in-flight connection(s) cut, their clients are reset
   +5.03s  fleetd gateway: #3 … up=0 down=0 bytes in 6017 ms (cut)
   +5.04s  fleetd gateway: #1 … up=88 down=0 bytes in 8027 ms (cut)
   +5.04s  fleetd gateway: #2 … up=0 down=0 bytes in 6018 ms (cut)
-- restarting the flagship serve: same key (same id), new UDP port, a fresh upstream
   flagship iroh bound [0.0.0.0:39924, [::]:46896]      (was [0.0.0.0:38519, [::]:33950])
-- new connections, one per second until the listener is back:
   +0.01s  exit 7 http 000
   +1.05s  exit 7 http 000
   +2.09s  exit 7 http 000
   +3.13s  exit 7 http 000
   +4.20s  exit 0 http 200
   listener back after 4.22s; body: {"object":"list","data":[{"id":"sim-model",…
   kill -> refused 6.10s, refused -> back 4.71s, kill -> back 10.82s
-- ship log, the way back (relative to the kill):
   +8.05s  fleetd gateway: #5 …: not forwarded: dial … timed out after 5000 ms (3 consecutive dial failures)
   +10.06s  fleetd gateway: sim-ship: flagship ba6cce… up, listening on 127.0.0.1:18081
   +10.80s  fleetd gateway: #6 127.0.0.1:51490 <-> flagship ba6cce… up=88 down=184 bytes in 40 ms
```

| t (s) | what |
|---|---|
| 0 | flagship killed. Nobody is told: the ship keeps its listener until something fails. |
| +0.03, +3.1 | two new connections are accepted; their dial to the dead port is bounded by the 5 s dial timeout, their clients hit curl's own 2 s limit first (exit 28). |
| +5.02 | the first dial times out → the loop probes at once: discovery HTTP refused → listener closed, **3 in-flight connections closed explicitly** → their clients get RST (curl 56), not a 30 s hang at the QUIC idle timeout. |
| +6.10 | the next new connection is **refused** (RST on connect, curl 7) — 6.1 s after the kill, bound 30 s. |
| +9.6 | flagship restarted (same id, new UDP port). |
| +10.06 | the ship's retry probe finds it (the old port is dead; the discovery document carries the new one) → listener back without restarting the ship; +10.80 a request is forwarded to the new port in 40 ms. |

The window between the kill and the first failure is inherent (silence looks like a slow
flagship); it is bounded by one probe period (10 s) or the first dial failure (5 s),
whichever comes first — never by the client's patience. "Flagship moved" (restart under the
probe cadence, i.e. the old port dead while a connection is still open) is covered by
`ship_face_cuts_inflight_connections_when_the_flagship_moved`: the next dial fails within
the dial bound, the probe sees the new address, the stale connections are cut, the request
after that lands on the new port.

## 5. Build and tests

Final tree, worktree `fleetd-gw` (513 tests, 0 failed; the `fleetd-core` run is slow by
design — `reviewer::tests::empty_chain_defaults_to_testgate` runs `cargo test` in the kode
repo):

```
== cargo build --release 2026-12-02T01:02:25+08:00 (final tree)
    Finished `release` profile [optimized] target(s) in 24.39s

real	0m24.440s
user	3m2.853s
sys	0m4.435s
build rc=0
== cargo test --workspace --no-fail-fast, FLEETD_DB=/tmp/gw-test-ledger.db 2026-12-02T01:02:50+08:00
     Running unittests src/lib.rs (agent)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/main.rs (fleetd)
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/lib.rs (fleetd-core)
test result: ok. 209 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 176.40s
     Running tests/csp_dual_machine_demo.rs (fleetd-core)
test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/lib.rs (mcp)
test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/lib.rs (probe)
test result: ok. 43 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 15.04s
     Running unittests src/lib.rs (register)
     Running unittests src/lib.rs (relay)
     Running unittests src/lib.rs (report)
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/lib.rs (scheduler)
test result: ok. 132 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.04s
     Running unittests src/lib.rs (service)
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/lib.rs (store)
test result: ok. 105 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.68s
     Running unittests src/lib.rs (tray)
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/main.rs (tray)

real	3m21.612s
user	5m59.841s
sys	0m27.794s
test rc=0
```

New unit tests in `crates/scheduler/src/gateway.rs` (all green, repeated runs):

| test | covers |
|---|---|
| `cfg_reads_defaults_overrides_and_refuses_garbage` | `FLEETD_GATEWAY_LISTEN/UPSTREAM/MAX_CONNS`: defaults, overrides, bad values named |
| `gate_admits_max_then_refuses_and_frees_on_drop` | the cap counts, refuses at cap+1, frees on drop |
| `gate_holds_the_cap_under_contention` | 200 contenders from 8 tasks never exceed the cap |
| `gate_resets_the_stream_past_the_cap_and_recycles_slots` | over a real iroh stream: the 17th is reset, a freed slot admits the next |
| `degrade_follows_dials_and_probes` | state machine: N dial failures → Down, a probe ok → Up, probe fail keeps Down |
| `relay_pumps_both_ways_over_loopback` | both directions to EOF, half-close propagated |
| `ship_face_follows_the_flagship_down_and_back` | listener closes when the flagship goes, reopens when it is back |
| `ship_face_reprobes_at_once_when_the_flagship_changed_port` | a dial failure probes immediately, follows the new port |
| `ship_face_cuts_inflight_connections_when_the_flagship_is_killed` | killed flagship: in-flight client reset < 10 s, refused not hung, back < 30 s |
| `ship_face_cuts_inflight_connections_when_the_flagship_moved` | restart under the cadence: refused within the dial bound, stale cut, next lands |
| `peer_gate_trusts_pins_and_asks_the_ledger_once` | pinned peers admitted, others refused without a ledger hit per stream |

## 6. Commit

Branch `gateway-forward`, pushed to `main` as a fast-forward right after this file was
written; the hash is in the fleetd job record for `j1796108133fleetd` and in
`git log --oneline -1 -- crates/scheduler/src/gateway.rs`.

## Notes

- `webhook::tests::foreign_repo_answers_403_even_when_signed` is not this job's, but it
  fails on this machine when run without `FLEETD_DB`: it calls `store::ledger::open()` on
  the default ledger, and the production `~/.fleetd/ledger.db` is at schema v14 while
  `SCHEMA_VERSION` on main is 13 → "ledger unavailable" (500 instead of 403). That is the
  serve outage of 2026-12-01 21:24 (the binary that wrote v14 is newer than main); the
  workspace run below sets `FLEETD_DB` to a scratch file.
- Windows/macOS ships were not exercised; the face has no platform code, the ship side is
  plain `TcpListener` + the same `iroh_face::build_endpoint` the liveness face already runs
  on those machines.
