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
exec.req  = { "cmd", "timeout_ms?", "workdir?" }
exec.res  = { "exit", "stdout_b64", "stderr_b64", "elapsed_ms", "truncated", "error", "frag?" }
hb        = { "host", "liveness", "event": { "seat", "head", "dirty", "open", "blocked", ... } }
```
- 大结果不自研传输级分片：QUIC 流本身不限大小，256 KiB 帧帽只是内存护栏；超过单帧的结果走应用层「头帧 + 块帧」
  （头帧 `frag: {enc, stdout_len, stderr_len, chunks}`，块帧承载 raw 字节，gzip 仅在更小时用；IROH-006，见 remote-exec-frame.md 头注）。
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

- 自建 relay 用各节点的 `FLEETD_IROH_RELAY_URL=https://<dev-relay>` 启用。设置后只使用该地址，拨号仍携带可用的直连提示，也可以只用 EndpointId 经该 relay 拨号。空值保持直连模式。配置需使用可信 TLS 证书，首次上线仍须在旗舰与船端验证连接，并观察直连恢复。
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

## 9. 周期 liveness hb 与发现面（2026-12-01 IROH-HB-PERIODIC）

§8.2 的「心跳迁 iroh」此前只有 CLI `iroh hb-send` 一条手动路径，serve 两端只收不发；`resolve()` 的 agent_seen 事实源只有
events 表（生产里安静主机从不喂）→ `fleetd iroh status` 对安静主机恒 `down`。本节补齐常驻路径：

- **方向 = 船→旗舰（spoke→hub）**。旗舰 HTTP 面端口固定、可被船发现；船的 UDP 口随机且无 TCP 面，旗舰找不着船，只收不发。
- **发现面 `GET /v1/iroh`**（read face，同 /v1/resources 策略）：`{"id": "<EndpointId>", "port": <udp 口>, "addrs": [...], "self_host": ...}`，
  iroh 面没绑成 → 503。UDP 口每次旗舰重启随机，所以**每拍重新发现**，不配置、不缓存；dial hint = URL 主机解析出的 IP × **同地址族**的 bound 口
  （iroh 的 v4/v6 绑定口不同，`port` 字段只是第一个口给人看的，船按 `addrs` 取族）。
- **liveness hb ≠ 完整 hb**：信封 `HbEnvelope.liveness=true`（serde default，false 不上线；旧旗舰忽略未知字段照旧 ingest，内层 seat=host 的
  heartbeat 行就是旧版 agent_seen 的来源——线上兼容）。新旗舰对 liveness 只刷 pinned 行 `iroh_endpoints.last_seen_at`，**不写 events 行**
  （7 船×每 2 分钟=每天 5000 行会淹了台账正文）。陌生声明的 `iroh.unknown_peer_claim` 对 liveness 每 600s 同 note 只记一条。
- **agent_seen = events 600s 内 OR pinned 行 last_seen_at 600s 内**（`route_state::facts_with`）。配套 `endpoint_pin` 不再把 last_seen_at
  写成钉定时刻——钉定是操作员行为不是一次目击，否则每次旗舰重启 apply_pins 都让全部 pinned 主机假 seen 600s。
- **船侧只在发现的 id 本地已 pinned 时才 dial**（不对未钉对端说话）；发现的 id 等于自己 → "旗舰就是本机"，循环空转。
- **配置只走 env**（船没有 fleet.toml）：`FLEETD_FLAGSHIP_URL=http://<旗舰>:3790`（缺省=不启动）、`FLEETD_SELF_HOST=<船名>`
  （非 loopback 旗舰而未设 → 不启动并说明：否则以 `local` 自报被当陌生声明丢掉）、`FLEETD_IROH_HB_SECS`（默认 120，下限 15）。
- **节奏**：serve 起来立即第一拍（船重启秒级可见），up 态每 N 秒，down 态每 15s 重试（旗舰每次 update 重启、UDP 口变，下一拍发现即恢复）。
  发送端只在状态翻转时打日志，接收端只在"从 unseen 回来"时打一行。
- 不做：旗舰→船方向、ship 地址表持久化、改 AGENT_SEEN_WINDOW（600s）、改 hb-send CLI 语义。imac（服务以 LocalSystem 跑，身份/配置落
  systemprofile）本单只记可行性，未实弹。
- 证据 docs/evidence/iroh-hb-periodic/（work-runner 重启后 last_seen_at 刷新、via=direct、events 不增长、旗舰重启 15s 内恢复）。
