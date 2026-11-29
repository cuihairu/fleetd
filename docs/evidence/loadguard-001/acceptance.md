# LOADGUARD-001 acceptance evidence

Date: 2026-11-30. Machine-written live log from this seat.

## Gates

- `cargo test --workspace` all green (new tests: gate ladder 10, parsers,
  config defaults/overrides, store retention/rollup, dispatch-gate shape,
  remote fragment shape — the gsub-slash regression guard included).

## Live acceptance (production ledger, sampling faces)

1. **Sampling x3 + df cross-check** — `LOAD cpu=2.8/8.1/3.2 mem=25.2
   disk=61.0 gate=OPEN`; `df -Pm /` says use%=61 — matches.
2. **cpu gate + hysteresis** (override windows 60s/120s for speed;
   defaults are unit-tested at 300/600):
   - 14/14 cores `yes` burn: cpu 100% → gate PAUSED (`>=95%`), event
     `load_frozen cpu 100.0% >= 95%`.
   - burn off: cpu 8-11% but gate HELD PAUSED for 3 samples (~90s) —
     hysteresis window not yet satisfied — then OPEN + `load_recovered
     all metrics below recovery line sustained`.
   - SLOW band: 12/14 cores burn (86-95% band) → `cpu=93.6` OPEN, then
     **gate=SLOW** + event `load_slow cpu >= 85% for 41s`; samples
     straddling 95 flipped to PAUSED (boundary exact).
   - logs: cpu-gate.log, slow-gate.log (same dir).
3. **disk FROZEN + ntfy** — `fallocate -l 20G` on root: 61% -> 62%;
   `load sample --disk-frozen 62 --disk-alert 62` -> **gate=FROZEN**,
   event `load_frozen disk 62.0% >= 62%`, and the ntfy topic poll shows
   the real push: `"local: disk 62.0% >= alert 62%"`. File deleted,
   disk back to 61%, local gate recovered OPEN.
4. **remote sampling** — windows ship **cuihaitao**: `LOAD cpu=4.0
   mem=81.8 disk=48.6` (PowerShell sampler through the scp'd file).
   linux ship **dev**: `LOAD cpu=4.9 mem=69.3 disk=99.0`. imac was
   offline during the run (`No route to host 192.168.5.117`) — the
   windows face was proven on the other windows host instead.
   - **live bug caught & fixed**: the first dev run returned disk=0.0 —
     the Rust-escaped awk had eaten the regex's closing slash
     (`gsub(/%,"")` -> "unterminated regexp"). Fixed to `gsub(/%/,\"\")`
     + regression assertions in the fragment-shape test.
   - **real find**: dev root disk is 99% full (675 MB free) — the gate
     marked dev FROZEN on its first real sample. Needs attention.
5. **tests** — see Gates above.
6. **commit + push + DECISIONS D-12** — done in this head.

## Wired faces

- serve tick thread: local sample every 60s, remote ships every 300s;
  `load-sample` cron job (every 1m) as the serve-down fallback.
- queue_tick: paused/frozen hosts gate out of the slot budget and the
  dispatch candidate list; SLOW hosts count half capacity.
- `fleetd load [host]` table face; `fleetd status` LOAD column now shows
  the gate word; MCP `queue_list` carries the local gate line.
- fleet.toml `[loadguard]` section (absent = spec defaults); CLI flags
  `--cpu-sustain-secs/--recover-secs/--disk-frozen/--disk-alert/
  --sample-max-age` are acceptance hooks, not production config.
- mem >= 92% pause signal: Esc to interactive seats (tmux sessions named
  by seat) — wired in code, not fired live (needs a real memory squeeze;
  unit + code-path covered, event chain proven by the disk/cpu runs).
