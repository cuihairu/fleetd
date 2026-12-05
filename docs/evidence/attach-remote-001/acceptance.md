# ATTACH-REMOTE-001 — convergence notes and the SSE-WEDGE-001 finding

Two seats built this ticket at the same time. The worktree's own
implementation (`gateway-forward`, 3eec574) was discarded at push time:
origin/main already carried the landed shape, `7e48abe` ("feat:
ATTACH-REMOTE-001 remote seat attach over the flagship HTTP face").
Main's shape won on the merge because it reuses the whole existing
local-attach and relay-exec machinery instead of adding parallel ones:

- ① `fleetd seat attach <seat> --via http://host:port` consumes the
  flagship `GET /v1/seats/<seat>/stream` SSE face and renders it
  locally; `-f` follows live. Zero-dependency HTTP/1.1 over TCP,
  head read line by line, SSE frames buffered across TCP boundaries,
  seat name charset-gated for the path.
- ② `--via relay` self-invokes the flagship machine's own
  `fleetd seat attach` through the existing relay exec channel — the
  flagship is the proxy, no second command surface.
- ③ evidence in `docs/evidence/attach-remote-001/README.md` (from
  7e48abe).

The worktree's surviving contributions are the ones main lacked:

| delta | commit | what |
|-------|--------|------|
| SSE-WEDGE-001 | this series, first commit | the accept loops were single-threaded; fixed + 2 regression tests |
| operator docs | this commit | getting-started 远程看席位 section + seat-control pointer (7e48abe shipped no docs beyond the evidence README) |
| credentials | follow-up commit (landed in this series) | `FLEETD_FLAGSHIP_AUTH` / `FLEETD_RELAY_TOKEN` → Authorization header on the request head, control characters refused (the public board edge is nginx basic auth; without a header a remote attach over the public face cannot authenticate). Covered by a loopback-socket test that reads the request head back |

## SSE-WEDGE-001 — a long-lived client serialised the whole face

Found while live-testing the (discarded) worktree implementation
against a scratch serve; the defect is in the serve face itself and
independent of which client found it.

```
before:  holding SSE: /v1/routes=000 t=6.001s   (curl --max-time 6 gave up)
before:  holding SSE: /v1/events=000 t=6.010s
after:   holding SSE: /v1/routes=200 t=0.001045s
after:   holding SSE: /v1/events=200 t=0.001468s
```

Root cause: `serve_on` (TCP), `serve_on_unix` (AF_UNIX probe sniff) and
the Windows named-pipe loop each handled every connection **on the
accept thread**. A long-lived SSE client — a parked board tab, or any
`seat attach -f` — put every other request behind it. That is the exact
shape of the production public board (a browser tab parked on the seat
stream), so a second visitor would hang.

Fix: thread-per-connection behind a `HandlerSlot` RAII counter capped
at `MAX_HANDLERS = 64`; past the budget a connection is reset rather
than queued (a flood becomes a reset, not a thread fork bomb), and a
refused pipe handle is still closed. Applied to TCP, AF_UNIX and the
named-pipe loops alike. Regression tests:
`handlers_run_in_parallel_not_in_turn` (B must see A in flight) and
`handler_budget_is_finite` (the budget is a hard ceiling).

The before/after rows above are curl against the scratch serve; the
worktree's own 12-step rig transcripts were produced by the discarded
client implementation and are deliberately not committed — they would
misdescribe main's CLI shape.

## Not exercised, by construction

- The iroh relay arm's happy path: this seat has no reachable iroh
  peer, and main's arm needs a flagship machine with a pinned relay
  route. Command shape is unit-tested; the live roundtrip is not
  claimed.
- Windows named-pipe threading: verified only by the CI windows build.
- work-runner / imac real-machine attach: outside this seat's reach
  (needs the static musl binary on work-runner, FLEET-REMOTE-VIEW-001
  ① precondition).

## Gates at convergence

- `cargo test --workspace` green on the rebased tip (main's suite +
  the two new handler tests); i18n gate clean after `git add`.
- Production ledger and production serve never opened by any of this
  work: scratch HOME + scratch `FLEETD_DB` throughout.
