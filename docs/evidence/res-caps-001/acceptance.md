# RES-CAPS-001 acceptance — 2026-11-30

All live checks run with an isolated `HOME=/tmp/res-caps-live` (the production
ledger carries v9 while this build moves it to v10; schema upgrades to prod
happen only via the normal serve self-update path).

## 1. emulator-5556 structured profile vs manual getprop

Probe command: `fleetd resources probe local` → 1 device discovered.

Resource row (`resources.detail`, emitted by the adb probe):

```json
{"serial":"EMULATOR37X3X10X0","type":"emulator","model":"sdk_gphone64_x86_64","vendor":"Google","hardware":"ranchu","abi":"x86_64","android":"13","abilist":"x86_64","status":"online"}
```

Manual baseline (`/home/cui/Android/sdk/platform-tools/adb -s emulator-5556 shell getprop <key>`):

| key | value |
| --- | --- |
| ro.serialno | EMULATOR37X3X10X0 |
| ro.kernel.qemu | 1 |
| ro.hardware | ranchu |
| ro.product.model | sdk_gphone64_x86_64 |
| ro.product.manufacturer | Google |
| ro.product.cpu.abi | x86_64 |
| ro.product.cpu.abilist | x86_64 |
| ro.build.version.release | 13 |

Every field matches: `type=emulator` from qemu=1/ranchu, real serialno
(EMULATOR… not the adb id emulator-5556), model/vendor/hardware/abi/abilist/
android all identical. Row caps: `["android","android-emu","android-x86_64"]`
(from `ro.product.cpu.abi`).

## 2. requires=[android-real] routing — blocked phase

Task `caps-test.md` with header `[requires: android-real]` submitted:

```
QUEUED id=j1796001663fleetd repo=fleetd priority=1 preemptible=true
task_queue: j1796001663fleetd|queued||["android-real"]   (requires parsed at submit)
```

With no real device registered, three `serve --no-tray` ticks each logged:

```
QUEUE waiting-caps: j1796001663fleetd (requires: android-real)
```

Final row: `queued | note=waiting-caps: android-real | attempt=0` — no
attempt increment, no dead-letter, never claimed by a seat.

### Covered phase

After `fleetd resources register --kind device --host caps-test-box --name
rig-pixel --caps android-real,test:openwrt --detail '{"serial":"FAKE-RIG-001","type":"real"}'`:

```
$ fleetd resources query --caps android-real
caps-test-box/rig-pixel device: state=online holder= caps=["android-real","test:openwrt"] detail={"serial":"FAKE-RIG-001","type":"real"}
```

The next tick passed the capability gate and reached the launch face:

```
DISPATCH repo=fleetd -> machine=caps-test-box ...
```

The dispatch then failed for infrastructure reasons (synthetic unreachable ssh
host in the scratch fleet.toml) and the job went back to queued with
`attempt=0` — capability routing was proven independent of the fake host.

### Probe-chain phase (android-emu from the real probe)

A second task `[requires: android-emu]` submitted after the live adb probe:

```
DISPATCH repo=fleetd -> machine=caps-test-box ...
```

So a task requiring a capability discovered by the probe — not a manual
registration — is routed by the gate. Device occupancy stayed clean
(`emulator-5556|online|` holder empty): the gate only checks availability;
the seat-side claim/release protocol owns actual occupancy.

## 3. register + query hit

`fleetd resources register --kind device --host imac --name ios-rig --caps
ios-sign --detail 'iOS signing machine'` then `fleetd resources query --caps
ios-sign` lists the row; `resources list device` renders the caps column.
MCP exposes the same data via `ops.caps-query` (same `query_by_caps` store
function). Registration of an existing row preserves `state`/`holder`
(covered by store unit test `register_upserts_caps_without_touching_occupancy`).

## 4. workspace tests + commits

`cargo test --workspace` — **338 passed, 0 failed** (probe-side 8 type
classification tests: qemu=1, ranchu/goldfish/vbox/emulator/QEMU, real abi,
real serial preserved, fallback serial, offline merge, arch caps, JSON shape;
plus core requires parsing/gap/JSON tests, store requires-storage/migration
tests, resources caps/register/query tests).

`cargo build --release` green; `fleetd --version` from the new binary.
Commit: see git log for `feat: capability profiles and caps routing`.

## Live-caught defects fixed during acceptance

1. **Drain livelock**: on a blocked capability gate `continue` re-claimed the
   same head job, producing 185k log lines in 22 s; changed to `break`
   (one blocked head pauses the drain for that tick only).
2. **Reservation leak**: claiming a device inside the gate leaked its holder
   whenever dispatch failed (subsequent ticks reported waiting-caps even
   though a device was present). Removed — occupancy stays with the existing
   seat claim/release protocol.
3. **Companion schema surfaces**: `task_archive`, queue snapshot DDL/insert
   and the v10 migration all gained the `requires` column; without these,
   archive and corruption recovery broke (both were caught by the full
   workspace suite).
