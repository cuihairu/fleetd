# 舰队术语表(2026-11-27 钦定)

整个项目使用一套统一的海军模型词汇。代码标识符、文档、托盘菜单、commit 消息一律照此:

| 词 | 含义 | 说明 |
|---|---|---|
| fleet | 整个部署 | 项目名本身 |
| flagship | 主舰/控制中心(原 "hub") | `flagship serve`、`fleetd agent --flagship <url>`;`--hub` 保留为历史别名 |
| ship | 任何入列的机器,flagship 也在内 | `agent_seen` 表、`fleet overview` 的行 |
| admiral | 指挥舰队的人(用户) | 面向舰队的界面文案称 admiral,不称 user |
| seat | 舰上的工作席位,任务在其上执行 | 不变 |
| dispatch | 一次任务派发 | 不变 |

规则:

- 新代码和新文档**禁止再引入 "hub"**。仅允许两处历史兼容:CLI 的 `--hub` 别名,以及持久化 `agent.toml` 键上的 serde `alias = "hub"`。
- 旧 `agent.toml`(写着 `hub = "..."`)继续可读(serde alias);新保存一律写 `flagship = "..."`。
- 判定主舰用 `Topology::is_flagship()`(原 `is_hub`)。

## Tray ↔ flagship 通信通道(TRAY-002 现役规则)

托盘(桌面指示面)与 flagship 之间走**本机 AF_UNIX socket**,不共享进程内存、不依赖 HTTP 端口:

- **Unix**:`~/.fleetd/flagship.sock`。
- **Windows**:`%PROGRAMDATA%\fleetd\flagship.sock`——flagship 服务以 LocalSystem 运行,
  tray 在控制台用户会话,home 目录不同,故共用 ProgramData。
  `FLEETD_FLAGSHIP_SOCK` 可在两端覆盖路径。
- serve 端与 tray 端同源实现:`crates/scheduler/src/events.rs` 的
  `flagship_socket_path()`、`crates/tray/src/afunix.rs` 的 `socket_path()`。
- 语义契约:行协议 `status|board` 等,托盘据 answer 里的 in_flight 调齿轮转速、据版本拼状态行;断连后窗内提示并每 5 秒重试,serve 回来自动恢复。
- 历史注记:2026-11-27 曾定 Windows 走 loopback TCP `/v1/status`,TRAY-001 按此实现;
  TRAY-002 已用裸 WinSock AF_UNIX 全数替换,TCP 路径不再参与托盘数据面。
  新写桌面面时不得另开 HTTP 端口。
