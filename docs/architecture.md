# fleetd 架构：目的 · 功能 · 模块分层 · 进程关系

> 2026-11-27 用户拍板：按功能划分；本机部署 = agent + 独立调度器；
> flagship 是功能组合（agent + 调度器），**可关闭 agent 功能**。

## 1. 目的

一台机器（flagship 角色）控制多台机器（ship 角色）上的编码 agent
（claude / codex / opencode）：

1. 派单：任务文件 → 席位 → agent 执行
2. 感知：知道每个 agent 活着/推进/空闲/卡死
3. 止损：可停席、禁席、查台账
4. 留痕：每次派单的结果可追溯（谁、什么时候、什么结论、有没有推送）
5. 无人值守：定时任务 + headless 派发，不依赖人的屏幕

## 2. 角色与功能组合

| 角色 | 功能组合 | 进程形态 |
|---|---|---|
| **flagship（默认本机部署）** | 调度器 + agent | 两个进程：`fleetd serve`（调度器）+ `fleetd agent`（本机席位心跳/执行环） |
| **flagship（纯控制面）** | 只跑调度器，**agent 功能关闭** | `fleetd serve --no-agent`，或环境变量 `FLEETD_NO_AGENT=1`，或配置 `[flagship] agent_enabled = false`（CLI-002，2026-12-02） |
| **ship** | 只跑 agent | 只有 `fleetd agent --flagship <url>` |

- flagship/ship 是**角色名**，不是 crate 名；同一二进制跑不同子命令。
- 关闭 agent 功能（CLI-002）：三种写法同一开关，优先级 `serve --no-agent` 旗标 >
  `FLEETD_NO_AGENT` 环境变量 > `[flagship] agent_enabled` 配置 > 默认开。关闭后 dispatch
  不派给本机自己的 `[[hosts]]` 条目（`ssh = "local"`，或名字等于 `[ship] name` /
  `FLEETD_SELF_HOST`），显式 `[[workers]] channel = "local"` 同样跳过（机器面与 legacy
  两条路都过这道闸）；`fleetd agent` 在关闭的机器上直接退出，不起执行环。默认本机部署两者都开。
- tray 是 Windows 桌面附加物（`fleetd tray`），登录会话里独立进程。

## 3. 功能域（按用户能感知的能力划分）

| 功能域 | 一句话 | 主要子命令 |
|---|---|---|
| 派单 | 把任务交给某台机器的某个席位 | `dispatch`、`relay queue` |
| 调度 | cron 式定时任务（替代 crontab/systemd-timer） | `job add/list/run/enable/remove/stats`、`serve` |
| 事件 | agent 结束后回报结论（Stop hook 入口） | `event`、`serve` |
| 派单回调 | 派单时留下 URL，席位下一条终止事件摄入后把结论 POST 一次（JSON；死端点不重试，账本记 `callback.sent/failed`） | `dispatch` / `dispatch-file` / `seat fire` 的 `--callback <url>`、`callback`（列表） |
| 台账 | 席位/派单/事件/任务的持久记录 | `status`、`seat list`、`fleet overview` |
| 注册与心跳 | 节点向旗舰报到、领任务 | `agent`（ship 侧心跳环） |
| 转发 | 任务队列的投递与取件 | `relay queue`、`relay alive` |
| 探测 | 机器上装了哪些工具、有什么设备 | `hosts`、`tools list/install` |
| 清理 | 席位 scratch 过期文件；workspaces 下闲置的 cargo `target`（只认 cargo 的、活跃不删、幂等） | `cleanup`、`cleanup targets` |
| 汇总 | 一眼看全舰队在干什么 | `fleet`（表）、`GET /v1/fleet/summary` |
| 服务化 | 装成系统服务，开机自启 | `service install/uninstall/start/stop/status` |
| 托盘 | Windows 桌面上能看到它在跑 | `tray` |
| MCP | 让 agent 自己调用舰队能力 | MCP server |
| 脚本宿主 | 让钩子用真 Python 写，不用 shell 拼 | 内嵌 CPython |
| 任务队列 | 持久排队、原子认领、死席回收、watchdog | `queue`、`taskwatch` |
| 对抗复核 | 完成前必过 review + evidence；任务书声明 `verify:` 命令的单由检查席自动跑绿再 pass（GATE-002） | `review list/pass/fail/auto`、`mcp fleet_review_*` |
| 机器池 | 按机器能力路由负载、满则改道 | `machines`、`/v1/machines` |
| 远程执行 | 受控远程 run/ps1/shot/log/put/get | `host` |
| 自我更新 | 全舰队版本对账 + hash 比对 + 回滚 + nightly | `update`、`selfupdate status` |
| 会话接入 | attach 快照/tail、fleet memory | `attach`、`memory` |
| 设施探测 | 注册机活性翻转 → events + ntfy 推送 | `infra-check`、`infra_down` |
| 凭据 | 引用进、密钥出：一个 trait 切口，后端按机器切换（persona Connect API / 船侧文件库），值不进台账不进日志 | `cred check/resolve`、`[update] token_ref` |

## 4. 进程关系图

```
                flagship 机器
┌───────────────────────────────────────────────────────┐
│  fleetd serve（调度器进程，SYSTEM 服务/开机自启）        │
│  ├─ 调度循环（cron 式 job tick）                        │
│  ├─ 事件摄入（HTTP --http/bind + flagship.sock）       │
│  ├─ headless 派发（每任务一个 agent 子进程）             │
│  │    └─ codex exec / claude -p / opencode run          │
│  ├─ 心跳登记簿（register：ship agent_seen）             │
│  ├─ 任务队列（relay/forward：ship 来领）                │
│  ├─ 内嵌 Python（pyhost：钩子脚本）                      │
│  └─ 台账 ledger.db（seats/dispatches/events/jobs）      │
│                                                         │
│  fleetd agent（agent 进程；关停开关未实现）             │
│  └─ 心跳环：向 serve 登记 + 领任务 + 驱动本机席位          │
│       └─ tmux/claude 席位（interactive 模式）            │
│                                                         │
│  fleetd tray（Windows 桌面托盘，登录会话）                │
│  └─ 拉状态：本机 flagship.sock（AF_UNIX，见通信面）     │
└───────────────────────────────────────────────────────┘
                    ▲ 心跳+领任务        ▲ 事件上报
                    │                    │（Stop hook → event 端点）
┌───────────────────┴──────┐   ┌─────────┴──────────────┐
│ ship 机器                 │   │ ship 机器（同左，省略）  │
│  fleetd agent             │   │                          │
│  └─ 席位（tmux/claude）   │   │                          │
└──────────────────────────┘   └──────────────────────────┘
```

**通信面**：
- serve ↔ tray：本机 AF_UNIX `flagship.sock`。
  Unix = `~/.fleetd/flagship.sock`；Windows = `%PROGRAMDATA%\fleetd\flagship.sock`
  （服务跑 LocalSystem、tray 在用户会话，home 不同，共用 ProgramData；
  `FLEETD_FLAGSHIP_SOCK` 可覆盖）
- serve ↔ 外部/跨机：`:3790` HTTP（`--http` 或 `[serve] bind` 显式开启；跨机 relay 用）。
  Windows 本机另有 named pipe `\\.\pipe\flagship` 供 machines CLI。
  端口 3790 只在源码里出现一次：`fleetd_core::config::DEFAULT_PORT`（serve 默认口、Windows 服务参数、
  infra 自探测、裸拉脚本都读它；tray 按零依赖设计手抄一份，bin 测试钉两者相等）。旗舰地址不进源码：
  船侧 `FLEETD_FLAGSHIP_URL`，tray 侧 `FLEETD_FLAGSHIP_URL` → `%USERPROFILE%\.fleetd\dashboard.conf`
  `flagship=` → 默认本机 `http://127.0.0.1:3790`（CONFIG-URL-001）。
- ship agent ↔ flagship serve：心跳 + 领任务（relay 协议）
- ship serve ↔ flagship serve（iroh，IROH-001/007/HB-PERIODIC）：船侧 serve 每拍 `GET <旗舰>/v1/iroh`
  发现旗舰 EndpointId + UDP 口（每次旗舰重启随机），dial `fleetd/hb/1` 发 liveness 信封；旗舰只刷 pinned 行
  `last_seen_at`（不写 events），这就是 `fleetd iroh status` 对安静主机 agent_seen 的事实源，也是 infra 可达事实
  （窗口内的 liveness 戳 = 机器应答了直连 QUIC dial，via=direct；不在 infra-watch 表里的船如 cuihaitao 靠它，IROH-HB-CHT）。配置：
  `FLEETD_FLAGSHIP_URL` / `FLEETD_SELF_HOST` / `FLEETD_IROH_HB_SECS`（默认 120s，down 态 15s 重试）。
  exec 走 `fleetd/exec/1`（IROH-002），只认 pinned 对端；结果 raw 字节端到端，超 256 KiB 单帧走头帧+块帧
  （gzip 可选，老 dialer 看到 truncated=true），目标机每流 64 MiB 帽（IROH-006）；CLI plain 模式 stdout 写原始字节、
  状态行在 stderr，`--json` 带 `stdout_b64/stderr_b64`，MCP `iroh_exec` 文本每流 256 KiB 帽。
  模型网关转发走 `fleetd/gateway/1`（GATEWAY-FORWARD-001，设计 docs/design/gateway-forward.md）：船侧 serve 在
  `127.0.0.1:8081` 监听（`FLEETD_GATEWAY_LISTEN`，有 `FLEETD_FLAGSHIP_URL` + 旗舰 pin 才开），每条本地 TCP 连接
  新拨一条 iroh 连接、一条双向流，旗舰 accept 后 dial 本机 Bifrost（`FLEETD_GATEWAY_UPSTREAM`）双向 pump 字节到
  EOF，不解析不缓冲（SSE 逐段到）；旗舰侧 16 路并发流帽（全局，`FLEETD_GATEWAY_MAX_CONNS`），超限 reset 流。船侧周期探测
  旗舰（10s）+ dial 失败即重探，旗舰不可达 → 关监听 + 显式 close 在飞连接（客户端收 RST），恢复后自动重开。
- Stop hook → serve：`fleetd event`（CLI 回退）或 curl 到事件端点
- 文件位置（2026-12-01 用户令：fleetd 与 hermes 无关，默认路径全部迁出 `~/.hermes`，`fleetd_core::paths` 一处定义）：
  配置先读 `~/.fleetd/fleet.toml`，不存在（或只有 `[ship]`/`[fleet]` 拓扑段、没有 `[[hosts]]`）再读旧的
  `~/.hermes/fleet.toml`——两级兜底，老机器升级零改动；`fleetd host …` 在 stderr 打 `[config] <实际读取的路径>`，
  读的是旧路径时附迁移提示。noauto-nudge 旗标 `~/.fleetd/noauto-nudge/<ALL|seat>` → `~/.hermes/noauto-nudge/`；
  任务书 `~/.fleetd/tasks/<tag>.md` → `~/.hermes/cache/scratch/tasks/<tag>.md`；旧派单账本 `~/.fleetd/fleetd.db` →
  `~/.hermes/fleetd.db`（行在哪就还读哪，不自动搬）。新文件只写 `~/.fleetd`。

## 5. 模块分层（crate 按功能命名，无前缀）

依赖单向：上→下，禁止反向。

```
L6 接口      mcp / tray / agent
L5 生命周期  service（systemd/launchd/sc 定义 + SCM 握手）
L4 业务输出  report（summary 聚合 + fleet_view 视图）
L3 服务面    scheduler（调度循环/jobs/events/headless/pyhost）
             relay（队列/取件） + register（心跳登记）
L2 探测      probe（probe + resources）
L1 持久化    store（ledger SQLite）
L0 领域模型  core（config/topology/agent/schedule/dispatcher/verdict）
```

### 每个 crate 的功能边界

| crate | 内容 | 职能 | 不许做的事 |
|---|---|---|---|
| `core` | config、topology、agent 抽象、schedule 解析、dispatcher 决策、verdict 分类、gate、presence、executor、machine、cred（`SecretRef`/`Secret`/`SecretProvider` 切口，纯类型）、launch（headless agent 前台启动：PATH→`~/.local/bin` 定位、直接 spawn 无 shell、宽限窗内死亡即 Err；`*_split` 变体把 stderr 与流文件分开、死亡时引用 stderr；与 `hostexec` 同为进程边界） | 纯逻辑零 IO（`hostexec`/`launch` 是登记在案的进程边界） | 不碰 SQLite/网络 |
| `store` | ledger（SQLite 台账）、dispatch_io（派单副作用）、queue（任务队列）、oplog（操作日志）、notify（infra_down→ntfy 推送）、watch、resources | 持久化 + 写副作用 | 不做调度 |
| `probe` | probe | 机器事实采集（清单式探测命令逐条 15s 帽，`FLEETD_PROBE_TIMEOUT_SECS` 覆盖；脚本面 run_bash_script/run_ps1_script 脚本本体 120s 帽，`FLEETD_PROBE_SCRIPT_TIMEOUT_SECS` 覆盖，scp/收尾 ssh 仍 15s；超时=None 与主机不可达同义） | 不写台账 |
| `register` | registry | ship 心跳登记/存活 | — |
| `relay` | forward、relay | 任务队列投递/取件（心跳体 `ready=false` 扣单不发；`launch_failed` 把取走的单置 `failed` 并记 `agent.launch.failed` 事件） | — |
| `scheduler` | scheduler 循环、jobs、events、headless（`dispatch-file --headless` / `watch` 结构化通道：claude/codex/opencode 三张 `HeadlessSpec`、本地走 `core::launch`、远端 unix 命令前台查 binary）、pyhost、selfupdate（自我更新+6h auto_tick）、attach、infra（设施探测）、machines、review、review_check（自动化检查席：review 态按任务书 `verify:` 命令在 `head_at_finish` 的 scratch 检出里跑，`FLEETD_DB` 指向 scratch；全绿=pass 留日志为证，红=打回；无 `verify:`/user-verify/本地无检出=跳过，检查器自身失败=defer 不动）、iroh_face（iroh accept/dial 面）、iroh_liveness（船侧周期 liveness hb + `/v1/iroh` 发现文档）、route_state（via 决策+迟滞状态） | 调度执行面 | 不装服务（归 service） |
| `report` | summary、fleet_view | 只读聚合/视图 | 不写任何状态 |
| `service` | service 定义生成、scm_service | 服务安装/SCM 握手 | 不做调度（serve 入口用回调注入） |
| `mcp` | mcp_server、tools | agent 调用舰队能力 | — |
| `tray` | tray、tray_frames、afunix（Windows AF_UNIX 客户端） | Windows 托盘 | — |
| `agent` | agent_loop | ship 心跳/领任务/拉起 headless claude（`core::launch` 定位+宽限窗，失败随下一拍回报——AGENT-LOOP-SPAWN-001） | — |
| `vault` | http（unix socket 上的 HTTP GET）、persona（Connect API 后端）、file（`~/.fleetd/secrets/<identity>/<item>/<field>`，0600） | 实现 `core::cred::SecretProvider`，`from_env()` 按 `FLEETD_CRED_BACKEND` 选后端 | 不写台账（`cred.resolved/denied` 审计行由 CLI 面写）、任何错误/日志不带值 |

### 依赖边（目标态）

```
main(fleetd) → 全部
mcp        → core, register, store
tray       → (独立，socket 拉 serve 状态)
agent      → core, relay, store
vault      → core
service    → (无内部依赖；SCM 用回调)
report     → core, store
scheduler  → core, store, report, relay
relay      → core, register, store
register   → core
probe      → (独立)
store      → core
core       → (无)
```

### 依赖规则

约束清单：

- 只允许 L6→L5→L4→L3→L2→L1→L0 单向
- L0 不 use 任何上层
- L4（report）只读 L1（store），不许写
- L5（service）不许 use L3（scheduler）——serve 入口用回调注入
- 二进制 `main.rs` 只做路由，不含业务逻辑

## 6. 数据流（一次派单的完整路径）

```
用户/CLI → fleetd dispatch task.md seat
  → 调度闸门：gates 检查（noauto/disabled/agent busy/cooldown）
  → store::dispatch_io: 台账记 fired
  → 交付：headless spawn（无人值守；`core::launch` 前台定位 binary 并 spawn，宽限窗内死亡 = 报错、不记 dispatched 行——DISPATCH-SPAWN-001；`dispatch-file --headless` 同口径——DISPATCH-SPAWN-002；船侧 `fleetd agent` 领到 pull 任务拉起时同口径，起不来随下一拍回报、旗舰置 `failed`——AGENT-LOOP-SPAWN-001）或 tmux 投递（interactive）
  → agent 跑完 → Stop hook → fleetd event / curl 事件端点
  → scheduler::events: 采集 HEAD/dirty → core::verdict::classify
  → store::ledger: 事件入账 + 派单收口
  → core::dispatcher::decide: 下一步（派下一个/提醒继续/续作/不动）
  → GATE-001：Completed 落 review（self-check 除外）
  → 检查席 `fleetd review auto`（GATE-002，fleetd job 定时）：任务书有 `verify:` 的单 →
    scratch 共享克隆检出 head_at_finish → 推送核对（origin 默认分支）→ 逐条跑 verify（每条帽/总帽）
    → `screenshot:` 文件存在且是图片 → 绿 review_pass（证据=日志）+ review_auto_passed 事件 / 红 review_fail
```

## 7. 已知缺口（诚实登记）

| 缺口 | 现状 | 补齐方向 |
|---|---|---|
| agent 运行时状态感知 | 只有 Stop hook（结束后报一次）+ ship 级心跳（机器级） | 会话级 lease + transcript 增量监听（三层模型：hook 语义 + 介质活性 + 周期对账，另立文档） |
| 会话级 lease | 无 | 无法回答"这个席位现在在不在推进" |
| transcript 增量监听 | 无 | 无法用介质活性判断 running/idle/stuck |
| 周期对账 | 只有 headless 模式读 stream.jsonl | interactive 席位无兜底 |
| flagship 关 agent | 已实现（CLI-002）：`serve --no-agent` / `FLEETD_NO_AGENT` / `[flagship] agent_enabled`，dispatch 跳过本机条目，`fleetd agent` 不启动 | — |
| 检查席只会跑声明的命令 | GATE-002：`verify:` 命令绿 + `screenshot:` 存在即 pass；截图内容不判、无 `verify:` 的单不碰（仍靠人工/LLM 审查，积压见 GATE-003）；生产 job 待旗舰更新后再注册 | 带视觉的审查席 / MCP `fleet_review_auto` 触发面 |
| 派单行仍有两个账本 | DISPATCH-SPAWN-001/002 后 machine、legacy、`dispatch-file --headless` 三条路线启动失败都不记行；但 legacy 路线（`dispatch_legacy`）的 `tasks` 行仍写 `~/.fleetd/fleetd.db`（CONFIG-PATH-MIGRATE「行在哪就还读哪」），dashboard/events/`fleetd ledger` 只读 `~/.fleetd/ledger.db`（machine 路线已统一，8a1bb15；`--headless` 的 `dispatches` 行一直在 ledger.db） | todo DISPATCH-LEDGER-001（统一到 `ledger::open`，先拍板 hermes 侧旧写入方） |
| pull 任务取走即 dispatched | AGENT-LOOP-SPAWN-001 后拉不起来的单会回 `failed`（带原因事件）；但拉起后 agent 进程死掉/船失联的单停在 `dispatched`，没有租约/超时回收 | 取件租约 + 超时回队（或人工 `relay` 子命令重排） |
| tray 通道 | 已走 AF_UNIX（Windows raw WinSock）；Unix=home，Windows=ProgramData | 更旧系统回退策略待定 |
