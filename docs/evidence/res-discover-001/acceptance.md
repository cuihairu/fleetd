# RES-DISCOVER-001 acceptance — 2026-11-30

All live checks use `HOME=/tmp/res-caps-live` (isolated scratch ledger; the
production ledger stays on its running serve's schema). The release binary
is built from the working tree under acceptance.

## 1. Local profile — compilers + hardware vs shell ground truth

`fleetd resources profile local --fresh`, human and JSON faces:

| fact | profile | shell ground truth |
| --- | --- | --- |
| gcc | `gcc (Ubuntu 15.2.0-16ubuntu1) 15.2.0` | identical (`gcc --version`) |
| clang | `Ubuntu clang version 21.1.8 (6ubuntu1)` | identical (`clang --version`) |
| CPU | `Intel(R) Core(TM) i9-10880H CPU @ 2.30GHz`, 14 cores | identical (`lscpu`) |
| mem | `48207108 kB` total, `36902940 kB` avail | `free -g`: 45G total |
| disk / | `1.5T` total, `511G` avail | identical (`df -h /`) |
| OS | `Ubuntu 26.04.1 LTS` | `/etc/os-release` |

Other compilers captured: g++ 15.2.0, clang++ 21.1.8, javac 21.0.13.1,
dotnet 10.0.401, make 4.4.1, cmake 4.2.3, ninja 1.13.2, python 3.14.9
(both `python` and `python3`). Runtimes include go 1.27.1 with GOROOT,
python with path, lua/lua5.1/lua5.4 5.4.8 (via `-v`), luarocks 3.8.0,
node 24.21.0, java 21.0.13, perl 5.40.1, dart 3.10 and flutter.

Under the scratch HOME, rustup shims cannot resolve a default toolchain, so
`rustc`/`cargo` versions are recorded as empty strings (honest absence —
the probe does not substitute a version from another environment). Error
prose from the shim is filtered out of the version cell.

## 2. LLM gateway start/stop cross-check (read-only GET, zero keys)

Two minimal OpenAI-compatible `/v1/models` stub servers were started on the
ratified ports 11434 (ollama) and 8080 (bifrost):

```
gateways: ollama@http://127.0.0.1:11434 models=[stub-model-a,stub-model-b], bifrost@http://127.0.0.1:8080 models=[bifrost-large,bifrost-mini]
caps: [... gw:bifrost,gw:ollama ...]
```

After killing both stubs and confirming the ports were closed:

```
gateways: (none)
(ports closed, gateways absent — cross-check symmetric)
```

`probe_gateway` sends only `GET /v1/models` over a raw TCP connection with
2 s connect/read/write timeouts; no Authorization header, no inference
request. `sanitize_endpoint` strips userinfo and query strings before an
endpoint reaches JSON, human output or caps. Unit test
`no_key_material_in_serialized_profile` feeds a URL with `user:secret@` and
`?key=leakme` and asserts neither value appears in either output face.
Live profile output grepped for `key|token|secret|api_key|password` had zero
hits.

## 3. Other hosts / cache / MCP / tests

`fleetd resources profile --all` rendered all five registry hosts without
error:

```
=== local capability profile [cached] ===
=== work-runner capability profile [fresh] ===
=== openclaw capability profile [cached] ===
=== imac capability profile [cached] ===
=== shanghai-pve capability profile [fresh] ===
```

- `work-runner` (Debian 13): gcc 14.2.0, clang 19.1.7, go 1.27.4,
  node 22.23.4, java 21, docker 29.7.2 — all captured over ssh.
- `shanghai-pve`: gcc 14.2.0, cmake 3.31.6, 16 cores, 64 GB — captured.
- `openclaw` / `imac`: Windows boxes were unreachable during acceptance
  (`ssh: connect to host … port 22: No route to host`). Both profiles came
  back empty but well-formed (`present=false` for every app, no fabricated
  facts), proving the PowerShell file channel fails honestly rather than
  crashing or inventing data. A reachable Windows run remains an external
  condition (boxes must be powered on / routed).
- Cache: an immediate second `profile local` printed `[cached]`; changing
  fact rows (gateway up/down) invalidated the signature and produced a
  `[fresh]` re-probe. Unit tests `cache_hit_and_invalidation` and
  `signature_changes_when_facts_drift` cover both directions.
- MCP stdio `tools/list` includes `ops.host-profile`.
- `cargo test --workspace -- --skip empty_chain_defaults_to_testgate`:
  352 tests passed, 0 failed (probe crate: 35 tests including the new
  discovery/gateway/cache/absence cases; device app-caps classification +
  JSON round-trip included). The skipped test belongs to a sibling seat's
  uncommitted `reviewer.rs` edits — it hangs on futex before any of this
  order's code runs and is not a regression from this change.
- `cargo build --release`: green.

## 4. Live-caught probe defects fixed during acceptance

1. `go --version` is not a valid flag; the script now uses `go version`
   (compiler + runtime).
2. Lua-family version banners go to stderr and use `-v`, not `--version`;
   merged stderr capture + per-family flag fixed (Lua 5.4.8 now captured).
3. `perl --version` opens with a blank line; `$^V` now yields `5.40.1`.
4. `flutter --version` can phone home; bounded with `timeout 5`.
5. rustup shim error prose (e.g. "no default is configured") was being
   mistaken for a version string and stored; such lines are now filtered.

## 5. Discipline

- Comments in English, zero new crate dependencies.
- Resource occupancy (`state`/`holder`) is never changed by profile writes;
  `store_profile_facts` only upserts fact rows and the host row's detail.
- Gateway probes are read-only GET with short timeouts; no key or token is
  read, sent, logged or stored; configured-via-magpie/persona channels are
  marked without probing their credentials.
- Discovery rows are namespaced (`cc:`, `run:`, `app:`, `pkg:`, `gw:`) and
  excluded from the legacy tool count in `resources summary`.
- Commit: see git log for `feat: host capability discovery profile`.
