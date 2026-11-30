# 跨设备远程执行（remote exec）设计 · 最简版

状态：**设计待审**（2026-11-30）。依据用户令「先做能跑通的最简版：A 机 agent 经路由调 B 机 fleetd 执行命令拿回结果，逐步扩展」。

## 0. 必须遵守的既定设计（不得再犯）

引用 `docs/relay-design.md`（2026-11-26 用户令原文）：
> 公网角色放 dev（唯一公网机），舰主动出站连接，**SSH 不作为依赖**（部分 Windows 不开 SSH）。
> 背景：舰队连通性 100% 依赖 ZeroTier；ZT 断线即全舰队失联。

- **不依赖 SSH tunnel、不依赖 ZT 作为必需通道**——互联在 L7 应用层（agent 出站 HTTP 心跳/pull）。
- 快路径 = 内网直连（L7 可达时），兜底 = dev 公网 relay（出站 HTTP），断线自动切、恢复自动回内网。
- 本设计**不新建任何隧道**，完全复用已实装的 F2/F3 心跳/pull 通道。

## 1. 场景与范围（最简版）

A 机（任意装了 fleetd 的电脑）上的 agent 想让 B 机执行一条命令并拿回 stdout/stderr/exit code。
- A 机 agent 通过本地 MCP 工具发起（stdio MCP 已有）。
- B 机无需 SSH、无需公网 IP、无需同网段——只要能出站 HTTP 到 flagship/dev 即可。
- 结果回执给 A 机 agent，供其继续推理/调试。

## 2. 架构：路由模块是核心

```
A机 agent ──本地 MCP──> fleetd mcp ──remote exec 工具──> flagship ledger
                                          │  (路由模块 resolve(B) → channel)
                                          ▼
                          写 tasks 表一条 pending-pull 任务 (host=B, 载荷=命令)
                                          │
              ┌───────────────────────────┴───────────────────────────┐
              │ B机 agent 心跳循环(出站 HTTP, F2 已实装)              │
              │ POST /v1/agent/heartbeat {seat,head,dirty,ver,result} │
              │ ← reply 内嵌 PullDispatch{id, task_text, repo}        │
              └───────────────────────────┬───────────────────────────┘
                                          ▼
                          B机本地执行 → 结果随下次心跳回执 → A机轮询取回
```

### 路由模块 `resolve(host) → channel`（本次要补的核心）
选路权重（对齐 worker-design.md 的定案）：
1. **local**（目标就是本机）→ 直接本地 executor 执行，零网络
2. **直连 L7**（内网可达、agent 心跳在线）→ 走 B 机心跳/pull 通道（快路径）
3. **relay**（B 机只有公网出站）→ 经 dev 公网接入点转发（慢路径兜底）
4. 三者都不可达 → 明确回 `unreachable`，任务保持 pending 并在 note 标注（不静默丢）

路由判定事实源：`agent_seen`（心跳可达）、`resources`/`infra_watch`（内网可达）、`fleet.toml` workers 的 channel 声明。纯函数、可单测。

迟滞状态持久化（IROH-004）：上一次 direct/relay 决策落 `~/.fleetd/route-state.json`（`{host: {route, since}}`，与 infra-watch.json 同范式，不动账本 schema），决策入口 `scheduler::route_state::via_for`——`fleetd iroh status` 一次一个进程、serve 会重启，没有这个文件 5 分钟迟滞在生产里从不生效。语义照 `route::resolve`：只有 direct↔relay 翻转受阻尼，workers channel 强制时立即落地，Local/Down 不写条目也不删既有条目（Down 期间条目保留，回来仍按 since 阻尼）；未翻转不重写文件。事实源限制照旧：`agent_seen` = events 表 600s 内有 seat=host 的事件（serve 无周期 hb，安静的主机 via 恒 down，见 todo IROH-HB-PERIODIC）。

看板展示（IROH-005）：`GET /v1/routes` → `{"self", "generated_at", "hosts": {host: via}}`，hosts 与 `fleetd iroh status` 的行一一对应；决策走同一入口 `scheduler::route_state::table`（状态文件读一次、有翻转才写一次，与 `decide` 同一个 `tracked` 核心），两面按构造一致而不是各抄一份。门控同 `/v1/resources`（看板数据面 read_face_peer）。`/v1/host/<name>` 带 `via`（非 cfg.hosts 的主机为 null）。机器卡片/下钻页的 `via <direct|relay|local|down>` 徽章由此而来；配置外主机（如只在 resources 里出现的机器）不显示徽章。

## 3. 复用的既有组件（不重复造）

| 组件 | 位置 | 用途 |
|---|---|---|
| 心跳/pull 协议 | `crates/relay/src/{relay,forward}.rs`、`agent_loop.rs` | 命令下发+结果回执的通道（已实装） |
| PullDispatch | `forward.rs` | 心跳响应内嵌的任务载荷 |
| MCP stdio | `crates/mcp/src/mcp_server.rs` | A 机 agent 的调用入口（已实装） |
| Pool.route | `crates/core/src/machine.rs:940` | caps 过滤+least-load 路由骨架（扩展选路维度） |
| channel 字段 | `crates/core/src/config.rs:190` | `local`/`ssh`/`agent` 通道声明（已有，加 relay 语义） |

## 4. 组件改动清单（最小）

1. **`remote exec` MCP 工具**（mcp crate）：参数 `{host, cmd, timeout}` → 走路由模块 → 写 pending-pull 任务 → 轮询/等待结果返回
2. **路由模块 resolve()**（core，纯函数）：按第 2 节选路，单测覆盖 local/直连/relay/unreachable 四态与断线切换
3. **B 机结果回执**：心跳包加 `result` 字段（store 侧加列或写 events），A 机按 task id 取回
4. **fleetd status 显示 via**：每机显示当前路由（local/direct/relay/down）——对齐 relay-design F6

## 5. 安全边界（用户安全默认）

- `FLEETD_RELAY_TOKEN` 鉴权（已有）：远端 agent 心跳/取任务必带，403 拒绝
- 命令执行加 allowlist/审计：remote exec 的每条命令写 events（谁、何时、哪台、什么命令），可追溯
- 数据外发默认关：不主动把代码/日志正文经 dev relay 外发，仅必要命令载荷
- 凭据不入 ledger/日志

## 6. 验收（证据 docs/evidence/remote-exec-001/）

1. 本机（local 路）：A 机 agent remote exec 本机命令 → 结果正确
2. 跨机直连：A（flagship）→ B（work-runner，L7 内网在线）执行 `hostname` → 回执正确，status via=direct
3. relay 兜底：断开 B 的 L7 内网直达（模拟），B 仅公网出站 → 命令仍执行，status via=relay
4. 不可达：目标机离线 → 明确 unreachable，任务不丢、标注清楚
5. 路由单测 ≥6 例（四态+断线切换+确定性）
6. 审计：events 有完整 remote exec 记录
7. 测试全绿 + 英文 commit + push

## 7. 明确不做（本期）

- 不做 GUI 远程操作（点击/输入）——后续扩展
- 不做终端画面/日志流推送——后续扩展
- 不做 P2P 打洞（relay-design 已定不做）
- 不引入 SSH/ZT 作为必需依赖

## 8. 后续扩展路径（逐步）

最简版跑通后，按你选的方向依次加：①终端输出流式回传（看日志）→ ②跨机协作调试同一仓 → ③GUI 远程操作。
