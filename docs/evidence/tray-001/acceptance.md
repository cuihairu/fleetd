# TRAY-001 acceptance — 2026-11-30 (bare-URL contract)

Windows tray 看板入口：右键菜单新增两项（打开本机看板 / 打开全局看板），
ShellExecuteW 开默认浏览器。2026-11-30 用户令将 URL 约定改为**裸根无参数**
（serve 在本机自知 host 身份，不读 COMPUTERNAME；`?host=` 仅远程/手机单看
某台机器时用），本轮按新约定实现并重新真机验收。真机 cuihaitao（Windows，
Console 会话 1，用户 admin）。

## 1. 部署 + 右键菜单两项（`menu-rightclick.png`）

- 新 exe 经 scp 落 `C:\Users\admin\.fleetd\fleetd-tray.exe`（1,891,788
  字节，md5 `830f43bd53948d8efe2984c4352f1b7e`，与
  `cargo build -p tray --target x86_64-pc-windows-gnu --release` 产物同
  md5）；schtasks `/IT` 交互通道拉起，会话 1 常驻（pid 37200）。
- 截图为托盘菜单实拍（UIA/EnumWindows 找到 `FleetdTrayHost` 隐藏窗口后投递
  WM_APP+1/WM_RBUTTONUP 回调触发，菜单本体是 build_menu() 真渲染）：
  状态行 `fleetd — running` 下四项——打开面板 / **打开本机看板 (this
  machine)** / **打开全局看板 (flagship)** / 退出 fleetd。

## 2. 点击后浏览器打开正确 URL

菜单项 WM_COMMAND 实点（103=本机 / 104=全局），Edge 地址栏由 UIA
ValuePattern 读回（UIA 值是权威证据；截图辅助）：

| 菜单项 | Edge 地址栏实测（UIA） | 截图 |
| --- | --- | --- |
| 打开本机看板 | `127.0.0.1:3790` | `browser-local-board.png` |
| 打开全局看板 | `192.168.5.188:3790` | `browser-global-board.png` |

- 本机 URL = `http://127.0.0.1:<port>/`，**不带 `?view=host` / `?host=` 等
  任何参数**；端口默认 3790，可被 `dashboard.conf` 的 `local_port=` 覆盖。
- 全局 URL = 旗舰裸根 `http://192.168.5.188:3790/`，**不带
  `?view=tasks`**；旗舰地址可被 `dashboard.conf` 的 `flagship=` 覆盖。
- `browser-local-board.png` 中地址栏为 `127.0.0.1:3790`，页面显示
  `ERR_CONNECTION_REFUSED`——该机本地 serve 未开 TCP 面（SELFUPDATE 判例：
  bind=显式意图）。URL 本身按新约定正确落地，开本机 serve 属部署面，不在
  本单范围。
- `browser-global-board.png` 中地址栏 `192.168.5.188:3790`，fleetd board
  页面完整渲染（machines 资源卡 + task pipeline），右下角 tray 菜单两项
  同框，证明点击来自真实菜单。
- `board.rs` 单测 `board_urls_bare_roots_no_params` 钉死无参数 URL 契约；
  `dashboard_conf_override_parses_and_rejects_junk` 覆盖 conf 解析与垃圾行
  拒绝。

## 3. 单实例锁仍生效

新 exe 上复验：第二个实例启动 3 秒后已退出（STILL_ALIVE False），
tasklist 中 fleetd-tray.exe 始终只有原实例（pid 37200）一个。

## 4. 构建门

- `cargo test -p tray --release`：2 passed（board URL 契约 + conf 解析）。
- `cargo build -p tray --target x86_64-pc-windows-gnu --release` 绿
  （windows-gnu 类型门，TRAY-001 前例同法）；产物即部署 exe（md5 比对，
  `Get-FileHash` = 本地构建 md5）。
- 零新依赖：tray 仍只用 windows-sys；macOS 面保持
  `#[cfg(target_os = "windows")]` 门控，未加任何 mac 代码。
- tray 崩溃回归不复现：交互会话常驻观察期间进程未退（2026-11-27 判例
  main 返回=进程退出，本次 main 仍阻塞 wait_forever）。
- 二进制换血后实弹回归：停止旧进程 → 复制新 exe → `/IT` 任务重拉 →
  EnumWindows 扫描到隐藏窗口（HOST 23007104）→ 右键菜单回调 →
  WM_COMMAND 103 投递成功（POSTED 103），进程稳定（pid 37200, 33 MB）。

## 5. 验收后现场

- FleetDTray 自启任务保持原样（`fleetd.exe tray`）；新 tray 以 /IT 任务
  拉起的实例留在会话 1 运行；验收产生的临时 schtasks（fleetd-probe /
  fleetd-click）与脚本/日志已清理。
- Edge 中两次点击打开的看板页留在用户桌面（验收痕迹，可随手关）。
