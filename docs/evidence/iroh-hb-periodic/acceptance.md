# IROH-HB-PERIODIC acceptance — serve sends periodic iroh liveness beats

Date: 2026-12-01 · Job: j1796082832fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/IROH-HB-PERIODIC.md`
Gap being closed: `hb_roundtrip` had one caller (CLI `iroh hb-send`), serve
only listened. `agent_seen` read the events table alone, a quiet host never
feeds it, so `fleetd iroh status` said `via down` for work-runner forever
(before.log: last_seen 02:43, via down) and the IROH-004 hysteresis had
nothing to hold.

Commits on main (pushed, `360ca01..3d2d9e9`):

| hash | what |
|------|------|
| a1f1854 | feat: serve sends periodic iroh liveness beats to the flagship |
| d4bdd3d | docs: describe iroh liveness beats and the discovery face |
| 3d2d9e9 | fix: ship dials the udp port of its own address family |

Binary at the end of the run: `fleetd 0.1.0+g3d2d9e9` on flagship (serve pid
1006819) and work-runner (serve pid 353494). imac untouched (see §7).

## Scope landed

1. `HbEnvelope.liveness` (serde default, not serialized when false): a
   proof-of-life beat whose inner event still carries `seat = host` so an
   old flagship ingests it the pre-ticket way.
2. `scheduler::iroh_liveness`: ship-side loop, spoke → hub. Every beat
   `GET <flagship>/v1/iroh` (new read face, 503 when the iroh face is not
   bound) for the live EndpointId + bound UDP sockets, dial only if that id
   is pinned locally, `fleetd/hb/1` byte-exact echo. Config is env only:
   `FLEETD_FLAGSHIP_URL`, `FLEETD_SELF_HOST`, `FLEETD_IROH_HB_SECS`
   (default 120, floor 15); down state retries every 15 s; first beat right
   at serve start.
3. Flagship `on_hb`: a liveness beat only stamps the exact pinned row
   (`endpoint_mark_seen`), never writes an events row; unknown claims are
   still recorded (`iroh.unknown_peer_claim`, deduped 600 s per note for
   liveness) and dropped. One journal line on a transition only.
4. `route_state::facts_with`: agent_seen = events row inside 600 s **or**
   pinned `last_seen_at` inside 600 s. `endpoint_pin` no longer fakes a
   sighting (`last_seen_at` stays 0 until the host actually calls).
5. Live finding fixed in 3d2d9e9: iroh binds v4 and v6 on different ports
   (flagship this run: 40618/42066, 52252/43020, 53312/52332). The ship
   pairs each resolved flagship address with the bound socket of its own
   family; the first port of the document would have been the wrong one
   half the time.

Not changed: `hb-send` CLI, exec face, IROH-007 pin semantics (only the
"pinning is a sighting" part), SCHEMA_VERSION, production fleet.toml.

## Tests

`cargo test --workspace --no-fail-fast` at 3d2d9e9: 25 binaries,
**471 passed / 0 failed / 1 ignored**, exit 0 (workspace-tests.log).
New: core `liveness_envelope_roundtrips_and_old_shape_decodes` (+ wire
shape without `liveness` asserted in `hb_envelope_serde_roundtrip`), store
`pin_never_claims_a_sighting_and_mark_seen_reports_the_previous_stamp`,
`a_claim_note_is_found_by_text_and_window`, scheduler
`a_quiet_host_is_seen_through_its_pinned_endpoint_stamp`,
`iroh_liveness` ×7 (env shapes, discovery document, family-aware dial hints,
`http_get` against a one-shot TcpListener incl. 503 and refused connect,
response splitting, cadence, full loopback spoke→hub tick through the real
accept face: NotPinned → Matched liveness → SelfNode).

## Live run (flagship 192.168.5.188 / ZT 10.147.19.130, work-runner ZT 10.147.19.166)

| time (flagship) | step | result |
|---|---|---|
| 08:08:14 | flagship `systemctl --user restart fleetd` | journal `iroh liveness: no FLEETD_FLAGSHIP_URL, ship-side loop idle`; `curl 127.0.0.1:3790/v1/iroh` → 200 `{"id":"a9f6…","port":40618,"addrs":["0.0.0.0:40618","[::]:42066"],"self_host":"local"}` (also via 10.147.19.130) |
| 08:08:37 | `fleetd update --host work-runner` (no `--restart`) | `pushed 3d2d9e9, remote 15fc388 -> 3d2d9e9`; ship `.bak`=15fc388 |
| 08:08:45 | drop-in `iroh-hb.conf` (`FLEETD_SELF_HOST=work-runner`, `FLEETD_FLAGSHIP_URL=http://10.147.19.130:3790`), daemon-reload, `systemctl --user restart fleetd` | ship: `liveness: work-runner -> http://10.147.19.130:3790 every 120s (retry 15s)` then `-> flagship up (60 ms)`; **3 s later** flagship `iroh_endpoints.work-runner.last_seen_at = 08:08:45`, journal `iroh hb: work-runner liveness seen (f343…)`, `iroh status` **via=direct**, `iroh peers` last_seen=1796083725 |
| 08:10:45 | second beat | last_seen 08:10:45 (exactly 120 s), no new journal line on either side, `kind like 'iroh%'` rows since the ship restart = **0** |
| 08:11:45 | flagship restart (UDP 40618 → 52252) | `via=direct` right through the restart (stamp persisted, 600 s window); ship's next beat 08:12:45 refreshed last_seen against the new port, no log line anywhere |
| 08:13:13 | flagship `stop` | — |
| 08:13:15 | ship restart while the flagship is down | ship: `-> flagship down: connect 10.147.19.130:3790: Connection refused (os error 111)` — one line, then silent 15 s retries |
| 08:13:35 | flagship `start` | — |
| 08:13:45 | ship retry | `-> flagship up (57 ms)`: **10 s after the flagship came back**; last_seen 08:13:45, `via=direct` |

The events table grew 1194 → 1234 during the run; every new row is another
seat's `op.host.*` (imac/cuihaitao sessions), my `update_applied`, or
`task.watch.dead` — classified in after.log. None from the beat.

Files: before.log, after.log, work-runner-journal.log, work-runner-drop-in.conf,
workspace-tests.log.

## Behaviour change to know

`fleetd iroh trust <host> <id>` now leaves `last_seen_at = 0`: the host is
`via down` until its serve actually calls (≤ one interval, 120 s by default;
immediately on its next restart). Before this ticket the pin itself counted
as a sighting for 600 s — on every flagship restart, for every pinned host.

## imac — feasibility only, not run

`FleetD` is a Windows service running as LocalSystem with `serve --service`;
its environment is the service's, not the ssh user's, so the drop-in path
used on work-runner does not apply. Enabling it needs: the new binary
(imac is on 936e921), service environment `FLEETD_SELF_HOST=imac` +
`FLEETD_FLAGSHIP_URL=http://10.147.19.130:3790` + `FLEETD_IROH_TRUST=flagship=a9f6…`
(service registry `Environment`, or `fleetd service install` growing an env
parameter), the flagship's own pin of imac's EndpointId, and a reachable
flagship from the imac side (it had `No route to host` on 12-01 morning for
the PROBE-SCRIPT-DEADLINE run). Left as a follow-up in todo.md (imac pin +
env), not done blind from here.
