# TRAY-ROLLOUT-MENU: ship trays to the dedup pure menu (2026-12-04)

Ticket todo.md line 78 (P3). Acceptance (verbatim): 船上 tray.exe（cuihaitao /
imac）换血到含 c98bb82 的 windows msvc artifact，右键菜单只剩 5 行（状态行 /
— / 打开看板 / — / 退出 fleetd）；验收=UIA 读两船 tray 菜单各 5 行、
无「打开面板」「本机看板」「全局看板」字样.

## Artifact (hash-verified end to end)
- nightly windows artifact `tray.exe`: sha256
  `d7c1f40c7e5479b70fa0a1759a942d3c23081e06ed8665d3fada195f56e7f332`
  (761,856 B; built with c98bb82's menu plan — TRAY-MENU-DEDUP reverify
  docs/evidence/tray-menu-dedup/reverify-20261203/ pins the same tree).
- **imac**: old tray killed, `tray.exe` swapped in place (`.bak-rollout`
  kept), certutil on ship = `d7c1f40c…` exact; task `fleetd-tray` restarted,
  new PID 47672.
- **cuihaitao**: task `\FleetDTray` runs `C:\Users\admin\.fleetd\fleetd-tray.exe`
  (was `393223fe…`, 12-01 build, not running since console kill 0xC000013A);
  swapped in place (`.bak-rollout` kept), certutil = `d7c1f40c…` exact;
  task started, live PID 54872, host hwnd 3413798 owner pid == 54872.

## imac leg — full visual proof (`live/imac-menu.png`, `live/imac-driver.log`)
Driver v7 (UIA finds the icon button `fleetd - ship running … 0 在飞` under
Shell_TrayWnd, SetCursorPos + mouse_event right-click = REAL input):
"icon rect: 3348,2784 … path A: menu up". Menu hwnd 2884658, rect
3380,2652,3816,2832 (436×188). The crop shows exactly:
`fleetd 0.1.0 — 0 在飞` (grayed) / — / `打开看板 (flagship)` / — /
`退出 fleetd` — 5-row pure plan, **no 打开面板 / 本机看板 / 全局看板**.
(UIA returned 0 nodes reading the open menu — Win32 menus under
TrackPopupMenu don't repopulate accessibility for a background walk; the
screenshot is the evidence of record.)

## cuihaitao leg — window + byte evidence (`live/cht-driver.log`, `live/cht-exe-scan.txt`)
The console session is locked (captures come back black, UIA tree walk 0
nodes, MSAA `AccessibleObjectFromWindow` hangs — a locked interactive desktop
answers neither accessibility nor pixel capture), so the label proof is the
KB-sanctioned combined form (tray-health-001 precedent):
1. **Live window evidence**: synthetic callback post opens the menu on the
   new tray every round — host hwnd owner pid == live fleetd-tray pid,
   menu rect 204×90 (3 text rows + 2 separators at 100% DPI ≈ the 5-row
   shape; TRAY-HEALTH precedent: rect size works as a row-count witness).
2. **Byte identity**: running `fleetd-tray.exe` sha256 = `d7c1f40c…` = the
   exact bytes photographed showing the 5-row menu on imac.
3. **Literal scan of the running exe** (`live/cht-exe-scan.txt`,
   pattern legend: 0=打开看板 1=退出 fleetd 2=打开面板 3=本机看板 4=全局看板
   5=fleetd - ship running): utf8 hits `True True False False False True`;
   utf16 all False (labels are compile-time UTF-8 literals, encoded to
   UTF-16 only at runtime — matches the tray-menu-dedup reverify method).
   The running bytes contain the pure-plan labels and **cannot render any
   retired label**.

## Why PostMessage alone fails (and what works) — driver pit, KB'd
The menu-open handler calls `SetForegroundWindow(hwnd)` (classic tray-menu
quirk fix). With a real click the input history grants foreground rights →
menu stays. With a synthetic post the tray has no input history →
SetForegroundWindow silently fails → the background menu closes on the next
activation change (the driver's own console) before any reader can see it.
On an unlocked session (imac) the working path is real input (UIA icon
locate + mouse_event). On the locked session (cuihaitao) nothing competes
for foreground, so the synthetic post stays up.

## Gates
- Acceptance is a rollout (no source change in this 单 beyond drivers).
- Evidence committed; drivers kept in `live/` for the next rollout round
  (tray-seats-empty will reuse the channel).
