# TRAY-MENU-DEDUP · tray 右键菜单去重 — 验收

单：j1796096962fleetd（任务书 TRAY-MENU-DEDUP，src=user pri=1，12-01 用户令「tray 右键展示的面板有重复」）。改动面只在 `crates/tray/`（+ 三份文档对账），不碰 serve/scheduler。

## 做了什么（按任务书「定案」逐条）
1. **菜单结构变成纯函数**：新文件 `crates/tray/src/menu.rs`——`MenuRow { Status, Separator, Board, Quit }` + `label()` + `menu_rows()`，返回 `状态行 | — | 打开看板 | — | 退出 fleetd`。Windows 的 `build_menu` 只按这个计划逐行 `AppendMenuW`，shell 里看到的菜单不可能与单测漂移。
2. **`打开本机看板`/`打开全局看板` → 一个 `打开看板 (flagship)`**（id 取 103 槽，104 删）：WM_COMMAND `MENU_BOARD => open_url(&board::resolve_board_url())`，地址 = `resolve_flagship` 既有顺序（`FLEETD_FLAGSHIP_URL` > `dashboard.conf flagship=` > 本机 loopback:3790）——旗舰上就是本机 serve，船上是旗舰。无新逻辑。
3. **「打开面板」退役为隐藏路径，不删代码**：`build_menu` 不再追加 101 行；`MENU_OPEN_PANEL/open_panel/refresh_panel/panel_wnd_proc/G_PANEL_OPEN/G_PANEL_LINES/PANEL_TIMER_ID/board_lines` 全部原样保留，WM_COMMAND 的 `MENU_OPEN_PANEL` 臂也保留（没有任何菜单行会发 101，所以是隐藏的；回滚 = 往 `menu_rows()` 加一行）。因为仍有引用，**无 dead_code 警告，不需要 `#[allow(dead_code)]`/cfg 门槛**（windows-gnu 编译 0 warning，见 build-windows-gnu.log）。注释注明 TRAY-MENU-DEDUP 12-01 用户令与回滚方式。
4. **board.rs 取「改单 URL」**：`board_urls(flagship, port) -> (local, global)` 改 `board_url(flagship) -> String`（flagship 裸根 + 一个 `/`）；`resolve_urls()` 改 `resolve_board_url()`。理由：`resolve_urls` 全仓只有菜单 WM_COMMAND 一个读者，local 半边随行退役后没有任何读者，留两元组就是留死契约。`parse_dashboard_conf` 原样保留（`local_port=` 仍解析，老文件不报错；注释写明「12-01 起无人读」），既有测试断言不减。`DEFAULT_PORT` 不动（`resolve_flagship` loopback 兜底在用，bin crate 的编译期相等钉还在 src/main.rs）。

## 菜单前后结构
| 前（6 行） | id | 后（5 行） | id |
|---|---|---|---|
| 状态行（disabled） | 0 | 状态行（disabled） | 0 |
| — | | — | |
| 打开面板 (fleet overview) | 101 | | |
| 打开本机看板 (this machine) | 103 | 打开看板 (flagship) | 103 |
| 打开全局看板 (flagship) | 104 | | |
| 退出 fleetd | 102 | — | |
| | | 退出 fleetd | 102 |

## 验收（任务书 4 条）
| 条目 | 结果 | 证据 |
|---|---|---|
| 1. `cargo build --release -p tray` 绿 | 通过（linux 席位用 mingw 目标 `--target x86_64-pc-windows-gnu` 作类型门；CI windows.yml 是同 crate 的 msvc 构建，push 后跑） | build-windows-gnu.log：`Finished release`，**0 warning**；exe 字面量扫描：`打开看板 (flagship)`×1、`退出 fleetd`×1，`打开面板 (fleet overview)`/`打开本机看板`/`打开全局看板`×0，`FleetdPanelHost`/`fleetd 面板`×1（面板代码仍在二进制里，隐藏而非删除） |
| 2. `cargo test -p tray` 绿，断言旧→新逐一列出 | 通过 | cargo-test-tray.log：linux 5/5（board 3 + menu 2）。**旧→新**：① `board_urls_bare_roots_no_params` → `board_url_bare_root_no_params`：旧断言 `local == http://127.0.0.1:3790/`、`local(4000) == http://127.0.0.1:4000/`（随本机行退役而去）→ 新断言 `board_url(loopback flagship) == http://127.0.0.1:3790/`（同一地址，现在由 loopback 旗舰推出）+ 原 `global == <flagship>/` 两条保留 + 新增「永不含 ?/#」；② 新增 `menu_is_status_board_quit_only`（整表逐行相等、Board 行恰 1 个、带标签的行恰为 `打开看板 (flagship)`, `退出 fleetd`）、`board_row_is_the_flagship_board`；③ `flagship_comes_from_env_then_conf_then_loopback`、`dashboard_conf_override_parses_and_rejects_junk` 不动。 |
| 3. 行为验证（menu 结构单测证据） | 通过 | 两层：**纯计划**（上面 ②，全平台跑）+ **真 HMENU 遍历** `tray::tests::build_menu_renders_the_pure_plan`：调真 `build_menu()`，`GetMenuItemCount == 5`，逐行 `GetMenuState/GetMenuStringW`：0=disabled 状态行、1/3=separator、2=`打开看板 (flagship)`、4=`退出 fleetd`，`GetMenuItemID` 可点行 `[MENU_BOARD, MENU_QUIT]`，不含 101。linux 席位没有 Windows 桌面，tray.exe 本体跑不了（wine 无 explorer/systray），所以用 **wine64 10.0 跑 windows-gnu 测试二进制**：wine-test-tray.log **13 passed / 0 failed**（含 tray.rs 8 个 cfg(windows) 测试），开头三行 `winediag/systray` 是 wine 无桌面的噪音，与测试无关。 |
| 4. commit（英文）+ push，菜单对照表进 commit message | 见本目录同 commit | commit message 含 before→after 表、断言旧→新清单。 |

## 顺手修（同文件、同轮发现，commit message 单列）
- `tray::tests::socket_path_follows_the_userprofile_rule` 在 wine 跑红：它还钉 TRAY-001 的 `%USERPROFILE%\.fleetd\flagship.sock`，而 TRAY-002 已把 socket 搬到 `%PROGRAMDATA%\fleetd\flagship.sock`（`afunix::socket_path` 与 serve 侧同规则）；windows.yml 的 test 步 `continue-on-error: true` 把这个红盖住了（run 仍 success）。改名 `socket_path_follows_the_programdata_rule`，断言改为真规则（env 覆盖优先 + PROGRAMDATA 路径），不是删断言。

## 文档对账
- `docs/getting-started.md` 托盘菜单行：状态行文案改成实际的 `fleetd <版本> — <在飞数> 在飞`（原文写的 `flagship :<端口>` 与代码不符），菜单项列 `打开看板`/`退出`。
- `docs/design/dashboard-3-modes.md` ⑦：两项看板合并为一项，地址顺序与历史注明。
- `docs/design/DECISIONS.md` D-2：追加 TRAY-MENU-DEDUP 12-01 条目（菜单收敛、面板退役为隐藏路径、menu.rs 钉结构）。

## 未做 / 边界
- 生产 tray.exe（cuihaitao/imac 船上、旗舰没有 tray）**未更新**：tray 二进制走 windows.yml 的 msvc artifact / nightly，push 后 CI 产出，船上换血是 update 面的事，不在本单。本机 `target/x86_64-pc-windows-gnu/release/tray.exe` 只是类型门产物。
- `dashboard.conf` 的 `local_port=` 仍解析但无读者（文件格式不动，向后兼容）。
