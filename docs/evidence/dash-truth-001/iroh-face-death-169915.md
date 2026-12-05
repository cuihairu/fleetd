flagship iroh face died 2026-12-05 16:59:15 (pid 3730692, booted 16:29)
- journal: "iroh: endpoint closed, accept loop exiting" (first occurrence in all history)
- no Endpoint::close caller outside tests (iroh_face.rs:1031/1114 test-only)
- UDP listener gone (ss -ulnp fleetd: empty) since then
- all ships last_seen frozen at 16:59:08-10 (cuihaitao/openclaw/imac), work-runner 14:49 (separate)
- timing overlaps ZT flap (infra events 16:50 down / 16:56 up / 17:01 down / 17:05 up / 17:10 down)
- serve otherwise healthy: jobs ticking, health 200 — no panic lines
- recovery: systemctl --user restart fleetd.service (this file = pre-restart evidence)
