# IROH-007 acceptance — iroh peer trust = identity pinning

Date: 2026-12-01 · Job: j1796063141fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/IROH-007.md`
Decision: `~/.claude/kb/fleetd/decisions/IROH-007-peer-pinning.md`

Commits on main (all pushed together):

| hash | what |
|------|------|
| 15fa928 | feat: pin iroh peer trust, heartbeat claims no longer register or open the exec gate |
| d0adf29 | fix: iroh trust read the endpoint id from the wrong argv index |
| 8e4d93d | fix: hb-send echo line says roundtrip, trust verdict stays with the receiver |

Binary on both ships at the end of the run: `fleetd 0.1.0+g8e4d93d`
(work-runner serve pid 191096 under `fleetd.service`, single process;
flagship serve pid 142494 under `fleetd.service`, single `serve`).

## Why pinning, not a name allowlist

The todo line asked for a host-name allowlist. Analysis (task book, decision
record): a name list only filters *claims*; the `exec <host>` dialer resolves
the name from the ledger, so anyone who can reach the hb port and claims an
allowed name becomes the name's endpoint — IROH-002's `1286c00` only stopped
the self-name case. Trust has to be about the **key**, not the name:

- `iroh_endpoints.pinned` (schema v13, upgrade-only). A row counts only with
  `pinned = 1`.
- Pin sources (the only writers of the flag): fleet.toml `[[hosts]] iroh_id`,
  env `FLEETD_IROH_TRUST="host=<id>,…"`, CLI `fleetd iroh trust <host> <id>`
  (`--unpin <host>` withdraws).
- A heartbeat refreshes `last_seen_at` only for an exact `(host, id)` pin
  match; anything else is an `iroh.unknown_peer_claim` event and is dropped —
  it can never create a row or move a mapping.
- Exec gate admits only pinned ids; `exec <host>` resolves pinned rows only;
  `iroh peers` shows the flag.
- No new freshness rule: a pin without a heartbeat keeps resolving (pinned
  trust is the operator's statement, not a liveness sample). The todo's
  "stale registration >24h" clause is subsumed — an unpinned row is never
  trusted, whatever its age.

## Acceptance (task book §验收) — live-run.log

| # | item | result |
|---|------|--------|
| 1 | stranger hb (fresh key `80f3c59b…`, `--host work-runner`) → flagship | dropped; `events` row `iroh.unknown_peer_claim` note `host="work-runner" endpoint=80f3…`; `iroh peers` still `work-runner → f343…`; row count stays 1. Unknown name (`brand-new-box`) → same event, nothing registered. |
| 1b | the same stranger execs the flagship | exit 126 `unknown peer: endpoint id not pinned by any fleet host`; audited on the flagship as `op.host.iroh_exec` exit 126 with the peer id in the cmd note. |
| 2 | legacy unpinned row | caller side: an unpinned row is not resolved, nothing is dialed (`unknown host "work-runner": no pinned EndpointId`). Receiver side: flagship pins work-runner (`fleetd iroh trust`), dials; work-runner still has flagship at `pinned=0` → **126**, audited on work-runner. |
| 2c | after the pin | work-runner unit gains `Environment=FLEETD_IROH_TRUST=flagship=a9f6…` → `1 pinned peer(s) from config/env`, the legacy row is re-pinned in place (same host key). |
| 3 | both directions | flagship → work-runner `hostname; id -un; date +%z` → `work-runner\n cui\n -0500`, exit 0, via=direct, 63 ms; `sleep 5` at `--timeout-ms 500` → 124 in 535 ms (process-group kill still works through the gate). work-runner → flagship `hostname; uptime -p` → `coding`, exit 0, via=direct. Pinned hb from work-runner refreshes `last_seen` 1796064001 → 1796064025 → 1796064217. |
| 4 | pinned name claimed by another id | after the stranger's claim, flagship `exec work-runner 'hostname'` → `stdout='work-runner'`, endpoint `f343033…`; the stranger key never lands (`select count(*) … like '80f3c59b%'` = 0). |
| 5 | tests | full workspace at head 8e4d93d: `binaries=25 passed=423 failed=0 ignored=1` (workspace-tests.log; adb-hang watchdog loop armed as in IROH-002, no kill needed); unit: store 103, scheduler iroh_face 12, bin 2 (argv parser). |
| 6 | commit + push | English commits above, pushed to origin main. |

Extras checked: `fleetd iroh exec local` stays local (via=local, no dial);
`iroh peers` on both ships; pins survive restarts (flagship: ledger row,
work-runner: unit env); `pgrep -x fleetd` on work-runner = 1 (serve only);
on the flagship the serve count is 1 — the other 27 `fleetd` processes are
per-session `fleetd mcp` servers, not serves.

## The trust switch, honestly

Upgrading a live ship to v13 flips **every** existing `iroh_endpoints` row to
`pinned = 0`. That is the intended semantics (heartbeat-written rows were
never operator-approved) but it is a breaking change for the exec face: both
ships refused exec in both directions until re-pinned — flagship via
`fleetd iroh trust work-runner <id>`, work-runner via the unit env. The
identity used for pinning was read over the existing admin channel
(`fleetd iroh id` on the host over plain ssh); ZT remains the UDP underlay
only, not a required channel for exec itself.

## Bugs / side effects found live

1. `fleetd iroh trust <host> <id>` answered usage on the first try — the arm
   read the id at argv[5] (the `--unpin` shape's offset). Fixed d0adf29;
   parsing extracted into `parse_trust_args` with argv tests in the bin crate
   (first tests in `src/main.rs`).
2. **Every schema bump silently breaks the fleetd MCP face of already-running
   old servers.** `/proc/<pid>/exe --version` of the 27 running `fleetd mcp`
   processes maps them to schema v4/v6/v12 builds; `migrate` refuses a newer
   ledger outright, so those servers fail every ledger call. 25 of them were
   already dead from earlier bumps (idle 28–58 h); the two v12 ones (seats
   kode, falcon) worked until this migration. Both seats were notified
   (reconnect the MCP server). Follow-up todo: MCP-SCHEMA-STALE.
3. `hb-send` printed `echo: matched` for a dropped stranger heartbeat — the
   echo is a byte-exact roundtrip proof, not a trust verdict. Wording fixed
   8e4d93d; the wire is unchanged (a verdict frame would be a protocol
   change, not in this ticket).
4. `flagship fleet.toml` has no `[[hosts]]`, so `config_pins` yields nothing
   there; the flagship pin lives in the ledger (`trust`), work-runner's in the
   unit env. Documented as the two supported pin sources in the field.

## Not done / carried

- Freshness/expiry of pins (heartbeat-less pin keeps resolving) — by design,
  noted above; revisit if a stolen key has to be revoked by time rather than
  by `trust --unpin`.
- The MCP tool `iroh_exec` was updated in code and unit-tested, not driven
  live: this seat's MCP server predates the build (see bug 2).
- Relay (IROH-003) untouched; dial still needs `--addr`.
