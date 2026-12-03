# VAULT-004: gateway-fleet 纳管 — status 网关服务健康行 (2026-12-04)

Ticket todo.md line 69 (vault-design.md 实现顺序 4). Acceptance (verbatim):
`fleetd status` 加 litellm/gateway 服务健康行：验收=本机 status 输出含两行、
挂掉时翻红进 events。

## What was built
- **`scheduler::svcwatch`** (new module, mirrors `infra.rs`'s watch pattern
  for hosts): `REGISTERED_SERVICES` = the flagship gateway stack —
  `bifrost` (TCP 127.0.0.1:8081, the docker-published face) and `litellm`
  (systemd **user** unit, `systemctl --user is-active`; env rendered by
  gateway-fleet's fleet-apply). `probe_service` is bounded (TCP 3 s;
  systemctl answers immediately). `transition` = infra's rules with
  gateway kinds (`gateway_down`/`gateway_up`): first-seen-down is news,
  the fall and the recovery speak, staying put stays quiet.
  `check_round` writes events (seat = service name) + state file
  `~/.fleetd/svc-watch.json`.
- **`fleetd status` GATEWAY section**: one row per registered service,
  UP/DOWN live-probed — the DOWN word is the red face.
- **`fleetd infra-check`** runs the svcwatch round after the host round —
  the existing `fleetd-infra-watch` 5m job carries the transition watch,
  no new job.

## Acceptance (live, production flagship, honest red)
`live/live.txt`:
- `fleetd status` → `GATEWAY / bifrost UP / litellm DOWN` — **两行**. ✓
- litellm is *genuinely* down on this box (no listener on 4000, systemd
  user unit inactive, `~/.local/share/litellm` absent) — the first
  infra-check round recorded the real transition, not a staged one:
  `svc-watch: litellm down (gateway_down)` → events row
  `litellm | gateway_down | down | 2026-12-04 05:11:33`. **挂掉翻红进 events**. ✓
- Second round: `all hosts unchanged` (gateway round included) — staying
  down stays quiet, exactly-once transition semantics live. ✓
- Recovery leg (`gateway_up` on up-transition) is unit-covered
  (`transition(Some("down"), true)`); no service was started or stopped on
  the production box to stage it.

## Tests
- `svcwatch::tests`: transition word table (7 cases), registered-service
  names = `["bifrost", "litellm"]`, state-file round-trip + garbage
  tolerance.
- Workspace suite: 797 passed / 0 failed.

## Gates
- i18n gate: caught one CJK comment copied from the ticket wording before
  commit (gate ran bare, rc=1 → fixed → rc=0). Commit 0254503.

## Go-live note
CLI faces (`status`, `infra-check`) are live on the workspace build
immediately. The `fleetd-infra-watch` 5m job still runs the *installed*
flagship binary (`/tmp/install-gh-home/.local/bin/fleetd`), so the event
watch activates at the next flagship update/restart — same go-live window
as AUTO-DISPATCH-001/DISPATCH-ATTEMPT-001 (rides the kode migration
restart decision).
