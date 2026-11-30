# IROH-001 acceptance — iroh transport switch (first increment)

Date: 2026-11-30 · Job: j1796025905fleetd · Seat: fleetd

## Scope landed

1. `iroh` dependency, minor-locked `>=1.5.0, <1.6.0` (workspace root
   `Cargo.toml`, comment documents the full-CI-regression bump rule);
   consumed by `crates/core`, `crates/scheduler`, root bin.
2. Endpoint wiring:
   - flagship: `fleetd serve` starts the iroh accept face
     (`start_iroh_face`, src/main.rs) — dedicated OS thread + current-thread
     tokio runtime building the endpoint INSIDE the driven runtime
     (`scheduler::iroh_face::spawn_accept_face`; an endpoint built on a
     runtime nobody drives is a corpse — see lessons).
   - identity: node secret key at `~/.fleetd/iroh_secret.key` (0600, local
     file, never the ledger); EndpointId = its public half.
   - EndpointId↔host map: NEW ledger table `iroh_endpoints` (schema v12).
     Chose a dedicated table over reusing `resources`: resources is a
     sampling surface (volatile probe rows with freshness lifecycle) while
     an EndpointId is stable identity — mixing lifecycles couples them.
     Public ids only; secrets never enter the ledger.
3. ALPN channels `fleetd/hb/1`, `fleetd/exec/1` (reserved) — consts +
   length-prefixed frame format + HbEnvelope in `fleetd_core::iroh_proto`.
   This ticket: echo PoC + heartbeat migration on hb only.
4. Route decision `fleetd_core::route::resolve()` — pure function,
   decision table per design §2 (local/direct/relay/down), forced channel
   overrides, 5-min hysteresis on direct↔relay flips in Auto mode.
5. HTTP fallback untouched: `/v1/agent/heartbeat` path, parse and ingest
   code unmodified; iroh hb reuses the same ledger ingest
   (`events::ingest_and_dispatch`).

## Acceptance evidence

### 1. flagship↔work-runner iroh direct echo roundtrip — LIVE

(Cross-machine run recorded after serve restart; see run log below.)

- Machine-local half: unit test `hb_echo_roundtrip_over_loopback`
  (crates/scheduler/src/iroh_face.rs) — full QUIC handshake, hb frame out,
  byte-exact echo back, envelope + TLS-verified remote id observed by the
  accept side. Green in ~0.1 s.

### 2. heartbeat via iroh ALPN reaches flagship ledger — LIVE

`events` table row written by the accept-side ingest; `iroh_endpoints` row
upserted with the TLS-verified EndpointId.

### 3. route tests ≥6 green

`cargo test -p fleetd-core route` — 10 tests:
self_is_always_local, unseen_agent_means_down, facts_choose_direct_or_relay,
channel_config_forces_transport, channel_off_is_down_even_when_alive,
degrade_to_relay_respects_hysteresis, recovery_to_direct_is_damped_too,
down_and_local_apply_immediately_without_hysteresis,
deterministic_for_same_input, channel_parse_is_lenient.

### 4. HTTP fallback regression

Full workspace suite green (25 test binaries, 0 failed; core 178,
scheduler 77, store 99, probe 35); no changes to events parse/ingest or
the HTTP handler. The probe suite's `adb_absence_is_honest_zero` spawned
`adb -s emulator-5556 shell getprop` with no timeout and hung for ~42 min
on the unresponsive emulator; killing that stray adb child let the suite
finish green. Pre-existing environment debt, unrelated to iroh.

### 5. status `via:` field

`fleetd status` prints a VIA column (route::resolve output:
local/direct/relay/down; per-host facts = events-table freshness +
infra-watch state + workers.channel override). `fleetd iroh status` prints
the route view with registered EndpointIds.

## Environment note (honest record)

flagship (192.168.5.188) and work-runner (172.25.88.71) have no direct LAN
path today; the only existing inter-machine path is the ZT overlay
(10.147.19.x) which is already up on both boxes. The PoC dialer therefore
passes `--addr 10.147.19.130:<port>` as the operator hint — the transport
is iroh QUIC direct (no relay, no SSH); ZT is only the underlay carrying
the UDP packets. No meshlet process was started, no network config was
touched (both are task red lines). The dev iroh-relay (next ticket) removes
the ZT dependency for path discovery.

## Pre-existing test debt fixed en route

`store::queue_snapshot::tests::snapshot_tick_gates_on_time_and_writes`
failed in isolation on clean HEAD (verified via stash before touching
anything): the write gate reads the process-wide mutation counter and the
test assumed a parallel test had already bumped it (base = v−1 with v = 0
yields delta 0 → skip). Fix: `queue::bump_writes()` floor before the base
marker (crates/store/src/queue_snapshot.rs, bump_writes made pub(crate)).

### Live run log (2026-11-30 17:14 UTC+8)

Serve restart onto the iroh-enabled binary (the existing systemd unit, NOT
a second serve):
```
Nov 30 17:14:04 coding fleetd[3464463]: fleetd iroh face: listening as
  a9f645a40f7955baab13a25eeeb1d33b3da74d5528707c50352012d377aa5ffd
  bound=[0.0.0.0:54894, [::]:37132]
```

work-runner dialer (binary + libpython 3.14 shipped to ~/bin and
~/.fleetd/runtime/lib; no network config touched):
```
$ LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib ~/bin/fleetd iroh hb-send \
    a9f645a40f7955baab13a25eeeb1d33b3da74d5528707c50352012d377aa5ffd \
    --addr 10.147.19.130:54894 --host work-runner
dialer id=f343033dd1114a03d95223b1a5cc9376e9e9c29b15dafd21342ef5c80a34a1dc
dialer addr=[0.0.0.0:57372, [::]:56992]
echo: matched (work-runner -> a9f645a4...)
```

flagship ledger reads:
```
iroh_endpoints: [('work-runner',
  'f343033dd1114a03d95223b1a5cc9376e9e9c29b15dafd21342ef5c80a34a1dc',
   1796030061)]
recent events: [(1796030061, 'fleetd', 'heartbeat', 'untracked')]
```
serve log:
```
Nov 30 17:14:21 coding fleetd[3464463]: fleetd iroh hb: work-runner -> untracked
```

`fleetd status` VIA column (live):
```
HOST          RUNNING      MAX     GATE      VIA
local              29        4   PAUSED    local
imac                -        4 UNREACHABLE     down
dev                 0        2   FROZEN    relay
work-runner         0        2     OPEN   direct
cuihaitao           0        2     OPEN    relay
openclaw            -        2 UNREACHABLE     down
istoreos            0        1   PAUSED     down
```

`fleetd iroh peers`:
```
work-runner      f343033dd1114a03d95223b1a5cc9376e9e9c29b15dafd21342ef5c80a34a1dc  last_seen=1796030061
```
