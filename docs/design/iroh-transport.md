# 跨设备互联传输层切换为 iroh（设计修订 · 2026-11-30 用户拍板）

状态：**已拍板切换 iroh**（用户令「那就切换为iroh吧」）。本文取代 remote-exec-frame.md 中自研帧协议/加密协商的传输层部分；路由决策与任务语义层保留。

## 1. 决策结论

fleet 互联传输层**不自研**，直接嵌入 **iroh**（n0-computer，Rust，v1.5+）：
- 每台机器的 fleetd agent 内嵌 iroh Endpoint，节点身份 = **EndpointId（公钥）**，拨号靠公钥不靠 IP——IP 会变，公钥不变。
- 直连优先：QUIC + NAT 打洞（~9/10 连接直连）；打不通自动走 relay（加密兜底），直连建立后 relay 自动退出。
- **relay 零知识**（对齐 2026-11-30 用户令「relay 只看协议头」）：iroh relay 只按 EndpointId 转发**端到端加密**流量，看不到内容、无状态不落盘。dev 机自建 relay（F1），语义与公共服务一致，未来可平滑迁移。
- **不再需要**：自研 Envelope 的传输层字段（版本/分片/压缩/加密协商/nonce/sig）——QUIC TLS 1.3 内建认证加密，流优先级/datagram 原生支持。零知识/设备协商这些诉求 iroh 原生满足或比自研更成熟。

## 2. 分层职责（切换后）

| 层 | 归属 | 说明 |
|---|---|---|
| 传输/组网/加密 | **iroh**（库） | QUIC 直连+打洞+relay 兜底+端到端加密 |
| 节点发现 | iroh（local/DNS/DHT 可选）+ fleet 台账 | EndpointId↔fleetd host 名映射存 flagship 台账（facts 既有） |
| **路由决策** | **fleetd core（保留自研）** | resolve(dst) → local/direct/relay/down：纯函数，事实源 agent_seen/infra_watch/workers.channel；决定"调谁的命令"与"等谁的结果" |
| 任务语义 | fleetd（保留自研） | exec.req/exec.res/pull/hb 载荷结构（应用层 JSON，跑在 iroh 连接上） |
| 审计 | fleetd（保留自研） | 谁在何时对哪台执行了什么——events 台账 |
| relay 角色 | dev 机 iroh relay（F1）+ 可选官方公共 relay | 出站兜底，零知识 |

## 3. 组件落点

- `crates/core` 加 `iroh` 依赖（Endpoint/EndpointId 管理、连接池）。
- fleetd serve（flagship）兼作 **iroh accept 端**：接收各舰入站连接（或经 relay 到达）。
- fleetd agent（每舰）内嵌 Endpoint：开机即连 flagship EndpointId（经 relay 引导），之后自动升级直连。
- 心跳/pull/远程执行消息改为跑在 iroh QUIC 流上（ALPN 区分协议：`fleetd/hb/1`、`fleetd/exec/1`）；HTTP 心跳端点保留为兜底兼容期路径。
- `fleetd status` 增列 `via: direct|relay|down`（F6 兑现）。
- dev 机部署 iroh relay（`iroh-relay` 官方二进制即可，无 fleetd 组件、无状态，对齐 F4）。

## 4. 帧设计（应用层保留的最小部分）

自研 Envelope 的传输层字段全部删除（由 QUIC/TLS 承担），仅保留任务语义：

```
exec.req  = { "id", "cmd", "timeout", "workdir?" }
exec.res  = { "id", "exit", "stdout", "stderr", "elapsed_ms" }
hb        = { "seat", "head", "dirty", "ver", "caps?" }
```
- 大结果不再自研分片：QUIC 流天然支持任意大小；压缩在应用侧按需（gzip stdout>1MB）。
- 优先级：iroh 流本身有优先级语义 + 我们按 ALPN/连接分通道（控制/数据分连接）。

## 5. 安全模型（切换后）

- 端到端加密：QUIC TLS 1.3（iroh 内建），EndpointId 即身份——**不再需要自研 HMAC/AEAD/密钥协商**。
- relay（含公共/自建）零知识：只见 EndpointId 与密文。
- 接入控制：hub 侧 accept 时校验对端 EndpointId 在 fleet 台账（白名单）；relay token（FLEETD_RELAY_TOKEN）仅在 HTTP 兜底路径沿用。
- 审计与 allowlist 不变：remote exec 每条命令写 events。

## 6. 依赖与风险

- 新依赖 `iroh`（纯 Rust；内嵌库形态，无守护进程依赖）；license MIT/Apache 双。
- 官方公共 relay 可用但**默认配置自建（dev）**：出站兜底不经第三方（数据外发最小面，用户安全默认）。
- 风险：iroh 1.x API 仍在演进 → 锁定 minor 版本 + 升级走 CI 全量回归。
- Windows：iroh 官方支持（fleet Windows 舰可用，无 SSH 依赖——兑现 relay-design F2 承诺）。

## 7. 验收（并入 remote-exec-001 证据目录）

1. 两机（flagship ↔ work-runner）iroh 直连打通：exec.req/exec.res 全链，`status via=direct`。
2. 断直连（模拟防火墙）→ 流量走 dev relay，`via=relay`；恢复后自动回 direct。
3. 关 ZT/SSH 双盲环境：仅靠出站 HTTP 到 dev relay，远程执行仍通（relay-design 验收 3 兑现）。
4. relay 零知识抽查：抓 dev relay 侧流量确认只见密文+EndpointId。
5. 路由决策单测 ≥6（local/direct/relay/down/切换/确定性）。
6. 测试全绿 + 英文 commit + push。

## 8. 实施顺序

1. iroh 依赖引入 + 两机直连 PoC（echo 协议）。
2. 心跳/pull 迁 iroh ALPN 通道（HTTP 保留兜底）。
3. remote exec MCP 工具 + 路由 resolve()。
4. dev relay 部署 + via 状态面。
5. 文档收口（relay-design.md 标注 F1/F2 由 iroh 兑现）。
