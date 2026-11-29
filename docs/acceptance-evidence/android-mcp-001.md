# FLEETD-ANDROID-MCP-001 acceptance evidence

Date: 2026-11-29
All work on work-runner (10.147.19.166, WSL2 Debian 13) — nothing touched
on the local (.188) network plane. Heads: no fleetd code changes (this
task is provisioning + mount); config change: work-runner added as a
fleet.toml host.

## Deliverables (all live)

| # | item | result |
|---|------|--------|
| 1 | Android SDK at `~/workspaces/android-sdk/` (WORKDIR norm) | cmdline-tools 148M, platform-tools 22M (adb 34.0.5 fleet-face + 1.0.41 apt), emulator 853M (v37.3.10), system-image android-34 google_apis x86_64 4.2G — all present |
| 2 | scrcpy | v5.0.1 official build at `android-sdk/scrcpy/scrcpy-linux-x86_64-v5.0.1/`; `scrcpy --version` answers; bundles its scrcpy-server |
| 3 | Node 24 | v24.22.3 at `~/workspaces/node24/` (system node 22 untouched; nvm failed on raw.github timeout — nodejs.org dist used instead) |
| 4 | scrcpy-mcp | cloned JuanCF/scrcpy-mcp, npm install + build ok; **stdio smoke: `tools/list` = 44 tools** (start_session, stop_session, version, device_list, device_info, screen_on/off, connect_wifi, rotate_device, …); `tools/call version` → 3.3.4; `device_list` → count 0 (graceful, no device yet) |
| 5 | seat mount | `~/workspaces/android-sdk/.mcp.json` (valid JSON): stdio server = node24 + dist/index.js with ADB_PATH / SCRCPY_SERVER_PATH / SCRCPY env pointing into the SDK tree |
| 6 | fleet face to work-runner | `fleet.toml` gained a work-runner host (ssh work-runner, max 2, workdir /home/cui/workspaces); `fleetd host run work-runner "adb devices…"` exit 0 in 561ms and **oplog row captured** (event 182, `op.host.run`, seat work-runner) |
| 7 | dispatch probe | gated local/imac/dev → `dispatch-file android-probe` → machine=work-runner, DISPATCH line `workdir=/home/cui/workspaces/android-probe`; seat dir created; task replied `android-seat-ok`. Second probe: live `pid=1606160 comm=claude cwd=/home/cui/workspaces/android-probe3` — **launch dir norm holds on the remote host** |

## BLOCKED: emulator closed loop (acceptance item 5) — user decision needed

work-runner **cannot run the Android emulator**:

- `systemd-detect-virt` = microsoft (WSL2 guest); `/proc/cpuinfo` has ZERO
  vmx/svm flags; no `/dev/kvm`; kvm modules absent from the WSL2 kernel.
- Emulator v37 with `-no-accel` on the x86_64 image:
  `ERROR | x86_64 emulation currently requires hardware acceleration!`
- Cross-arch escape hatch also gone: arm64-v8a image (installed 4.2G,
  AVD `android34arm`) →
  `FATAL | Avd's CPU Architecture 'arm64' is not supported by the QEMU2
  emulator on x86_64 host.`
- WSL2 Windows interop is disabled (no /mnt/c, no powershell.exe), so the
  Windows side of that box cannot be driven from here either.

Options (need user decision; the task designates ws2019 as the alternate
and requires an explicit user order for it):

1. **ws2019 (home.63)** — the task's designated alternate host (user order
   required). Windows + WHPX/AEHD runs the emulator natively; scrcpy-mcp
   would mount there instead.
2. **imac** — likely has VT-x; enabling WHPX is a Windows-feature admin
   action (possible reboot; imac is running Godot/sibling work — not
   touched without approval).
3. **Windows side of work-runner** — enable WSL2 interop / or install the
   emulator on the Windows host directly (needs action by whoever holds
   that box's Windows session).
4. Physical Android device over adb (wifi) — sidesteps emulation entirely.

Everything else is delivered; when a host exists, booting the AVD and the
screenshot→find→tap→screenshot loop run against what is already mounted
(moving to another host = re-running the same provisioning on that host).

## Honest notes

- The arm64 system image (~4.2G at `system-images/android-34/google_apis/arm64-v8a`)
  is dead weight on this host (kept for now; disk has 540G free) — delete
  when the host decision lands.
- `scrcpy` is not packaged in Debian trixie; the official release tarball
  is the install path (apt had openjdk-21 but no scrcpy).
- OPLOG captures the FLEET face ops (host run/put/ps1) — third-party MCP
  servers keep their own sessions; per the task's "不重写任何协议" the
  android tool calls are logged at the fleet level when driven through
  fleetd host faces.
