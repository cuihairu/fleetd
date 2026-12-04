# fleet-board.cuihairu.site — public access acceptance (2026-12-04)

User order: the fleet board must be reachable from any browser, not only on
the flagship host. Delivered by the dev-nginx edge (ZT to the flagship 3790)
and taken live today with TLS.

## What is in front of what

- DNS: CF, `fleet-board A 106.14.216.177`, grey cloud (no CDN in the path).
- Edge: dev nginx (`nginx/1.28.3 (Ubuntu)`), 443 TLS + reverse proxy to the
  flagship 3790 over the ZT address `10.147.19.130`; SSE/websocket headers
  set, `proxy_buffering off`.
- Cert: Let's Encrypt ECC, issued via acme.sh webroot, install-cert with
  reloadcmd so renewal reloads nginx automatically.
- Defense layers stay as designed: nginx basic auth `fleet` realm
  `fleet-board` (server level, covers SSE/API), `limit_req 10r/m burst=6`,
  and the flagship's write endpoints restricted.

## Probe (16:51 local, from the fleetd workspace host)

Raw output: `probe.txt` in this directory.

- `https://fleet-board.cuihairu.site/` unauthenticated → **401** with
  `www-authenticate: Basic realm="fleet-board"` (auth layer alive).
- Same with board credentials → **200** in 0.77 s.
- Cert: issuer `Let's Encrypt CN=YE1`, subject `CN=fleet-board.cuihairu.site`,
  valid 2026-12-04 → 2027-03-04,
  SHA256 `67:FE:05:81:D7:93:5D:5C:68:EF:47:1B:4A:DC:5D:60:0B:A6:B1:AC:23:07:6C:C8:65:88:90:F3:95:4C:88:26`.
- `GET /v1/seats` with credentials → the live fleet table (per-seat
  executor/state/open/blocked as served by the flagship).
- `GET /v1/seats/kode/stream` with credentials → **live SSE**: the
  `event: ready / data: connected` preamble followed by kode's transcript
  lines (`▷ Bash`, `◆ Ratchet green ...`) with event ids, streamed through
  nginx without buffering.

The SSE endpoint only answers GET (a HEAD probe returns 404 from the router,
not from nginx) — the browser `EventSource` path is GET-only, so this is the
expected shape, not a defect.

## Ticket lines this closes

- FLEET-REMOTE-VIEW-001's board edge (the web face of "view the fleet from
  anywhere"): the board and its seat streams are public and authenticated.
- SEAT-CHANNEL-STREAM board acceptance segment (seat stream page reachable
  publicly).