# CLI-002 · `--no-agent` and `--callback` — acceptance

Todo item: the two faces the 2026-11-28 inventory (design-decisions D3) listed as not
implemented, and the four audit rows that pointed at the gap (审计 D-04 / D-05 / D-07 /
D-18). Acceptance as written in the todo: `dispatch --no-agent` starts no claude process,
`--callback` POSTs the verdict to the given URL.

Code: `crates/core/src/config.rs` (`[flagship] agent_enabled`, the `agent_enabled()`
resolution, `host_is_local`, `hosts_skipped_without_agent`), `crates/scheduler/src/callback.rs`
(registry + delivery, new), `crates/scheduler/src/events.rs` (the delivery hook on ingest),
`crates/store/src/ledger.rs` (`is_terminal_kind` public, `latest_dispatch`), `src/main.rs`
(`serve --no-agent`, the dispatch gate, `--callback` on three dispatch faces, `fleetd callback`).

## Semantics (decided while building, 已代决)

| face | what it does | why this shape |
|------|--------------|----------------|
| `fleetd serve --no-agent` | pure control plane for this serve process: dispatch never targets this box's own `[[hosts]]` entry | the todo said `dispatch --no-agent`; architecture.md:22 defines it as the flagship role, so it is a serve flag, not a dispatch flag |
| `FLEETD_NO_AGENT=1`, `[flagship] agent_enabled = false` | the same switch for everything on the box; precedence flag > env > file > on | a box that is a pure control plane should not depend on how serve was started; the flag still wins for the one process |
| own entry | `ssh = "local"`, or a name equal to `[ship] name` / `FLEETD_SELF_HOST` (default `local`); explicit `[[workers]] channel = "local"` by name too | the machine-plane route filters machines by name, the legacy path filters hosts; both must see the gate. Production's own entry is `name = "coding", ssh = "coding"` with `[ship] name = "coding"` |
| `fleetd agent` on a disabled box | exits at once with a journal line | an execution loop that still heartbeat-pulls tasks would execute what the gate just refused to dispatch |
| `--callback <url>` on `dispatch` / `dispatch-file` / `seat fire` | registers the URL for the seat; when serve ingests that seat's next terminal event (`stop`, `session_end`, `subagent_stop`, `teammate_idle`) the verdict is POSTed once as JSON | one shot per registration: the file is consumed before the POST, so a dead endpoint does not turn every later Stop into a retry loop |
| registration = `~/.fleetd/callbacks/<seat>.json` | sidecar file, not an events row | `route_state.rs` reads any seat event as the agent being seen; a registration row would fake liveness |
| delivery outcome | events `callback.sent` (2xx) / `callback.failed`, note `status=<code> url=… bytes=N` or `error=… url=… bytes=N` | lands with the seat's own terminal event, so it adds no liveness of its own; `fleetd status` / the events table answer "did the call go out" |
| `--headless` + `--callback` | refused at dispatch time | a headless run has no seat, so no Stop event would ever fire it |
| `fleetd callback` | lists pending registrations | the upstream can see what is still armed |

Payload: `{seat, kind, verdict, head, open, dirty, ts, dispatch: {id, tag, state, outcome,
fired_at, finished_at} | null, callback: {registered_at, source, task}}`. `http://` goes over a
hand-rolled HTTP/1.1 POST on `TcpStream` (no client crate in the tree), `https://` shells out
to curl (the ntfy push's tool); 10 s per attempt. Only `http`/`https`, with a host and a path,
are accepted at registration so a bad URL fails the dispatch command, not the seat's Stop.

## Unit tests (`unit-tests.txt`)

- `callback::` (7): registration refuses bad URLs / empty seat and replaces per seat; take
  removes it once; `deliver_with` against a real `TcpListener` — asserts the request line and
  `Content-Type: application/json`, the JSON fields (`seat`, `verdict`, `head`, `kind`,
  `callback.source`), the closed `dispatches` row riding along, the `callback.sent` note
  `status=200 url=%`, the registration gone, and a second stop on the same seat POSTs nothing;
  observational kinds never POST; a dead endpoint is recorded `callback.failed` with
  `error=connect%` and not retried; a 503 answer is `callback.failed` with `status=503`;
  URL parsing (default ports, `[::1]:port`, bracketed literal without port, bad port).
- `config::` (24, three new): the `[flagship]` section switches the plane off and an absent
  section keeps it on; flag > env > file in that order (with `off/no/disabled` and
  `0/false` spellings, junk falls through); `hosts_skipped_without_agent` names only the own
  entry and only when disabled, plus an explicit local-channel worker.
- `src/main.rs` (6, two new): `split_callback_flag` keeps the task words in order with the
  flag anywhere in the tail; a dangling flag, a second flag, a bad scheme, an empty host and a
  bad port are errors.
- whole workspace: 535 passed, 0 failed, 1 ignored (the two-machine `csp_dual_machine_demo`,
  by design), rc=0, against a scratch ledger (`FLEETD_DB=/tmp/gw-test-ledger-3.db`; this tree
  is v13 and must not touch the v14 production ledger).
- `rustfmt --check` clean on the new module; clippy: 0 hits in the CLI-002 code (the
  repo-wide pre-existing hits are not gated by CI).

## Live CLI faces (`cli-faces.txt`)

Run under a scratch `HOME` and the scratch ledger, with a scratch `fleet.toml` whose single
host is `name = "local", ssh = "cli002-nonexistent-host"`, so no command could reach a real
seat even if a gate failed. Nothing was dispatched; the real `~/.fleetd/callbacks/` does not
exist after the run.

```
$ fleetd callback                                   → no callbacks registered
$ fleetd callback   (one scratch registration)      → kode      12s ago  http://127.0.0.1:3999/cb  via dispatch-file  fix the login
$ fleetd dispatch-file t.md kode --callback ftp://127.0.0.1/x
Error: unsupported callback scheme ftp:// in ftp://127.0.0.1/x
$ fleetd dispatch-file t.md kode --callback http://
Error: callback url has no host: http://
$ fleetd dispatch-file t.md kode --callback http://127.0.0.1:99999/cb
Error: bad port in callback url http://127.0.0.1:99999/cb
$ fleetd dispatch-file t.md kode --headless --callback http://127.0.0.1:1/a
Error: --callback needs a seat dispatch: a --headless run has no seat, so no Stop event would ever fire it (poll `fleetd watch` instead)
$ fleetd dispatch "fix the build" --callback
Error: --callback needs a url: --callback http://host/path
$ fleetd dispatch "fix the build" --callback http://127.0.0.1:1/a --callback http://127.0.0.1:1/b
Error: --callback given twice
$ fleetd seat fire kode t.md --callback http://
Error: callback url has no host: http://

$ FLEETD_NO_AGENT=1 fleetd dispatch-file t.md kode
DISPATCH gate: skipping gated seats: local
DISPATCH: agent disabled on this flagship (pure control plane); local host skipped
fleetd: machine route unavailable (no machines left after gate filter); legacy path
Error: no host with capacity; wait for a slot or raise max_concurrent
$ fleetd dispatch-file t.md kode                      (control, env unset)
DISPATCH repo=kode -> machine=local (running 0/1 load 1.00 os=linux workdir=/tmp/cli002-ws/kode)
fleetd: machine route unavailable (machine launch failed: workdir check: …); legacy path
Error: no host with capacity; …

$ FLEETD_NO_AGENT=1 fleetd agent --flagship http://127.0.0.1:1 --token x
fleetd agent: agent disabled on this box (pure control plane); not starting
```

The control run is the proof that the gate is the only difference: without the env the same
command routes to the (nonexistent) host and dies in its workdir check; with it the machine
pool is empty before any launch and the legacy path sees the entry gated.

## Not exercised live, on purpose

- `fleetd serve --no-agent` itself: a second serve on this box is a red line, and the
  production flagship runs the v14 restore build without this commit. The flag sets the same
  process-wide override the unit tests cover (`set_agent_enabled` + `agent_enabled()`), and
  the journal line is printed from the resolved value, so env- and file-driven disables are
  announced too. Live on the flagship after the TOOLENV-001 → flagship update chain.
- a real `--callback` delivery through serve ingest: it needs either a real dispatch (the
  seat is a live tmux session on this box) or a second serve. The POST itself is exercised
  over a real socket by the unit tests (`post_json` against `TcpListener`); the ingest hook is
  the one line `let _ = crate::callback::deliver(&c, &ev, verdict);` after
  `ledger::ingest` in both `ingest()` and `ingest_and_dispatch()`.

## Docs reconciled

architecture.md (role table, the switch paragraph, feature-domain row, gap table row),
agent-support.md (§0 process table, §3 callback channel, §6 items 7/8), design-decisions
D3 (update paragraph), 审计-文档一致性 (后续对账 note), README.md (feature bullets, quick
start), todo.md (CLI-002 ticked).
