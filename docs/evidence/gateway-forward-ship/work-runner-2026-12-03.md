GATEWAY-FORWARD-004 — work-runner (Linux ship) live-fire, 2026-12-03
=====================================================================

Pre-state
- serve: systemd --user unit `fleetd`, active, binary `~/.fleetd/fleetd`
  = 0.1.0+g12e7d64 (in origin/main, ancestry >= c689dd8 — NO upgrade
  needed, only env).
- unit env already had FLEETD_IROH_TRUST (pinned to flagship endpoint
  a9f645a4…) + FLEETD_SELF_HOST=work-runner; NO FLEETD_FLAGSHIP_URL,
  NO FLEETD_GATEWAY_LISTEN.

Change
- dropped-in `~/.config/systemd/user/fleetd.d/50-gateway.conf`:
    [Service]
    Environment=FLEETD_FLAGSHIP_URL=http://192.168.5.188:3790
    Environment=FLEETD_GATEWAY_LISTEN=127.0.0.1:8081
- `systemctl --user daemon-reload && systemctl --user restart fleetd`.
- serve boot log proves the ship face (URL resolved via ship config to
  the reachable underlay 10.147.19.130 — config wins over the unit env
  for the URL, either value reaches the flagship):
    fleetd iroh face: 1 pinned peer(s) from config/env
    fleetd gateway: forward face upstream 127.0.0.1:8081 cap 16 stream(s)
    fleetd gateway: work-runner ship face 127.0.0.1:8081 -> flagship
        http://10.147.19.130:3790 (probe 10s, retry 5s, closes after 3
        dial failures)
    fleetd iroh face: listening as f343033d… (endpoint unchanged)

Acceptance
1) authenticated model list through the ship-local tunnel:
   curl -H "x-bf-vk: $VK" http://127.0.0.1:8081/v1/models  → 200 JSON
   model list (deepseek/deepseek-flash 1M ctx, magpie/auto/gpt-6-luna,
   …). Path proven: ship loopback :8081 → ship serve iroh tunnel →
   flagship gateway face → Bifrost upstream 127.0.0.1:8081.
   (VK piped over ssh stdin; never in argv/logs/evidence. The
   VK-less probe answers Bifrost 401 virtual_key_required — auth
   surface intact.)
2) streaming chat: POST /v1/chat/completions stream=true → SSE
   `chat.completion.chunk` deltas (provider deepseek) flowing through
   the tunnel.
3) stop/start resilience: `systemctl --user stop fleetd` → ship-local
   8081 connection REFUSED instantly (curl rc=7, far inside the 30 s
   window — the ship face dies with serve); `start` → active, ship
   face re-bound, tunnel answered 401 (VK-less) again.

cuihaitao half: NOT DONE — the ship has no serve to configure: no
fleetd.exe process, scheduled task `\FleetD` absent (only
`\FleetDTray`), iroh endpoint down. Restoration of the ship serve is
the standing IROH-HB-CHT pending item (serve + task both gone since
the 12-03 morning check, bat/env intact per KB); the gateway env can
ride along once the ship is alive again.
