# IROH-005 acceptance — the board shows the route decision per host

Date: 2026-12-01 · Job: j1796077298fleetd · Seat: fleetd
Task book: `~/.hermes/cache/scratch/tasks/IROH-005.md`

Commit on main (pushed):

| hash | what |
|------|------|
| e4d886b | feat: board via badge per host from the new /v1/routes face |

Flagship serve after the acceptance restart: pid 598228, `fleetd 0.1.0+ge4d886b`,
NRestarts=0, single `serve` (live-run.log §2). The board is the bundle embedded
in that binary (`crates/scheduler/src/dashboard.html`, rebuilt from
`dashboard/dist/index.html` before the release build — the first restart landed
on 24119ed with the new face but the old page; see Bugs found).

## Scope landed

1. `GET /v1/routes` → `{"self": <self_host>, "generated_at": <unix>, "hosts":
   {"<host>": "<direct|relay|local|down>"}}`, one entry per configured host —
   the rows `fleetd iroh status` prints. Decided by `scheduler::route_state::table`
   (new): same `facts`, same `tracked` core, same state file as `decide`; the
   file is read once and written once, only when some host's decision landed.
   The two faces agree by construction, not by copy-paste. Gate: `read_face_peer`
   (board data face like `/v1/resources` — it names hosts). A ship without
   fleet.toml answers an empty table, never an error.
2. `/v1/host/<name>` carries `via` (same decision; null for a name outside
   `cfg.hosts`).
3. Board: `ViaBadge` in the `MachineGrid` card header (tasks view's machine
   matrix and the machines view share the component) and next to the host name
   in the drill-down. `.badge.via.*` colors are deliberately off the gate
   badge's palette; the header wraps as whole words so a long name pushes the
   badges to a second line instead of breaking them. A host the config does
   not list (`shanghai-pve` here, only in `/v1/resources`) shows no badge.
4. `facts` split into `read_infra` + `facts_with` so a whole table shares one
   infra-watch.json read; `decide`'s behavior and `fleetd iroh status`'s
   output are unchanged.

## Acceptance (task book §验收) — live-run.log / board-dom.json / workspace-tests.log

| # | item | result |
|---|------|--------|
| 1 | `table` unit tests | `table_answers_per_host_like_decide`: wr1 (infra up) direct, wr2 (infra down) relay, flagship local; both remote decisions land in one write, local records nothing; infra flipped for both hosts → held at +100 s (`direct`/`relay`), lands at +300 s (`relay`/`direct`), and `decide` per host equals `table` at every step. `table_rewrites_the_state_only_when_a_decision_lands`: same facts +10 s → mtime unchanged; one host flips inside the window → unchanged; past the window → one rewrite, wr1 `(relay, 1300)`, wr2 keeps `(relay, 1000)`. |
| 2 | events body test | `routes_body_mirrors_the_status_face`: explicit paths → `self`/`generated_at`/`hosts` shape, hosts equal `decide` on the same file. |
| 3 | production | live-run.log: before, `/v1/routes` on the old binary = `{"error":"not found"}`; `systemctl --user restart fleetd.service` → pid 366491 → 595067 → 598228, exe `0.1.0+ge4d886b`, serve count 1. `/v1/routes` hosts vs `fleetd iroh status` VIA column captured back to back: 7/7 equal (`cuihaitao relay`, `local local`, `imac`/`dev`/`istoreos`/`openclaw`/`work-runner down`) — **MATCH**. `/v1/host/cuihaitao` → `"via": "relay"`; `/v1/host/not-a-configured-host` → `"via": null`. |
| 4 | state file | `route-state.json` sha1 `e114f1a944ed`, mtime 03:48:32 — unchanged across the restart and four board polls (no flip landed, nothing rewritten); `/v1/routes` answers in 1.5 ms. |
| 5 | screenshots | Playwright headless Chromium, viewport 1280×900, against the live `127.0.0.1:3790`: `board-tasks-1280.png` (machine matrix with via badges over the task pipeline), `board-machines-1280.png`, `board-host-cuihaitao-1280.png` (`VIA RELAY` next to the host name). DOM read-back (`board-dom.json`): tasks==routes, machines==routes, host==routes all true; zero page errors. |
| 6 | suite + push | `cargo test --workspace --no-fail-fast` at e4d886b: `binaries=25 passed=444 failed=0 ignored=1` (441 before + the 3 new tests). `git ls-remote` main = e4d886b after the docs commit. |

## Bugs found while proving it

- The board is embedded from `crates/scheduler/src/dashboard.html`, not from
  `dashboard/dist/`: `npm run build` alone leaves the binary serving the old
  page. The first restart (24119ed) answered `/v1/routes` but rendered no
  badge; `cp dist/index.html` → amend → rebuild → second restart (e4d886b).
  The copy step is manual and now recorded in the seat KB.
- `ugrep` (the `grep` on this machine) skips binary files: `grep -c` on the
  binary printed nothing — `grep -a` for strings inside `target/release`.

## Carried

- Same fact-source limit as IROH-004 (todo IROH-HB-PERIODIC): `down` on the
  board means "no agent event in 600 s", not "transport broken".
- `shanghai-pve` appears in `/v1/resources` but not in `fleet.toml`: no route
  to decide, no badge. If it should be routable it is a config change, not a
  board change.
