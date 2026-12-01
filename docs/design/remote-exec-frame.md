# 跨设备远程执行 · 数据帧与协议路由设计（补充 remote-exec-route.md §帧协议）

> **【2026-11-30 修订】传输层已拍板切换 iroh，见 `iroh-transport.md`。**
> 本文的自研帧协议/加密协商（Envelope/分片/HMAC/AEAD 协商）**不再实施**——由 iroh 的 QUIC+TLS 承担；
> 路由决策（§3 决策表）与任务语义（exec.req/res）仍有效，落点改到 iroh 连接上的应用层。
> 本文保留作为决策过程记录。
>
> **【2026-12-01 实装对账，IROH-002】** exec.req/exec.res 已跑在 ALPN `fleetd/exec/1` 上（`fleetd_core::iroh_proto`，
> 4 字节 BE 帧帽 + JSON，单帧上限 256 KiB）：stdout/stderr 按 `stdout_b64`/`stderr_b64` 走 base64。只收**钉定**的
> EndpointId（IROH-007 身份钉定：`iroh_endpoints.pinned`，钉源 fleet.toml `iroh_id` / FLEETD_IROH_TRUST / `fleetd iroh trust`；
> hb 声明只刷新精确匹配的 last_seen，不建行、不开门，陌生声明记 `iroh.unknown_peer_claim`），relay 仍 Disabled，dial 靠 `--addr` 提示。
> 证据见 `docs/evidence/iroh-002/`、`docs/evidence/iroh-007/`。
>
> **【2026-12-01 实装对账，IROH-006】** 大结果**不再截断**：JSON ≤ 256 KiB 仍是单帧，形状与旧版逐字节相同；超过则
> **头帧 + 块帧**——头帧带 `frag: {enc, stdout_len, stderr_len, chunks}`、流字段置空、`truncated=true`（老 dialer 读到的就是
> 「被截断」，不会拼出半个结果），随后 `chunks` 个 ≤ 256 KiB 的块帧按序承载 `stdout‖stderr` 的**原始字节**（gzip 仅在更小时
> 用，`enc` 标明）；dialer 先按声明尺寸校验块数上限与 256 MiB 总帽，再严格校验块数/总长/gzip 膨胀后重组，整个往返以
> `req.timeout()`+60 s 封顶（对端发完头帧停摆 → 报错，不悬挂）。hostexec 保留 raw
> 字节（`RunOutcome.stdout_raw/stderr_raw`），文本面仍是 `clean_text(lossy)`；目标机每流 64 MiB 帽（超限置 `truncated=true`，
> 继续排水不阻塞子进程）。读者面：CLI plain 模式 stdout/stderr 写**原始字节**（状态行移到 stderr，`> file` 逐字节落盘）、
> `--json` 加 `stdout_b64/stderr_b64`；MCP `iroh_exec` 文本每流 256 KiB 帽（`stdout_cut/stderr_cut/stdout_len/stderr_len`，
> 整份走 CLI）；审计文本每流 1 MiB 帽。本文 §2 的 Envelope `frag` 字段是自研协议的记录，与线上 `frag` 同名不同形。
> 证据见 `docs/evidence/iroh-006/`。

状态：设计待审（2026-11-30，用户令「数据帧需要设计下，最好针对协议路由设备优化」）。
先回答你的问题：**是的，存在且应该存在一个路由模块**——现在的路由逻辑是散的（`machine.rs Pool.route` 管 caps→least-load 选机、`config.rs channel` 字段管通道声明、`relay` 管心跳协议），没有一个统一的「按协议/按设备能力选路径」的模块。本节把它定型。

## 1. 现帧结构（已实装，v0）

```json
// Heartbeat（ship → hub，出站 HTTP POST /v1/agent/heartbeat）
{ "seat": "...", "head": "...", "dirty": 0 }
// HeartbeatReply（hub → ship，同连接回）
{ "ok": true, "dispatch": {"id","task_text","repo"} | null }
```
问题：无协议版本、无分片、无压缩、无优先级、无设备能力协商、文本任务内联不设上限——直接承载远程执行会脆。

## 2. 帧设计 v1（Envelope 抽象）

所有 L7 通道（心跳/拉单/远程执行/结果回执/看板数据）统一信封：

```
FleetEnvelope v1 (JSON, UTF-8):
{
  "v": 1,                          // 协议版本，hub 不认识即 400+Upgrade 提示
  "id": "<uuid-lite>",             // 帧唯一 id（幂等/去重/回执关联）
  "ts": 1796017000,                // 发送时间（hub 侧丢弃过期帧）
  "typ": "exec.req|exec.res|hb|pull|board.data",   // 帧类型
  "prio": 0|1|2,                   // 0=控制(hb) 1=用户交互(exec) 2=批量(board/翻译回传)
  "route": {                       // 路由决策记录(路由模块产出,可审计)
     "dst": "<host>",              // 目标设备(设备名,非 IP——寻址与承载分离)
     "via": "local|direct|relay",  // 选中的承载路径
     "tried": ["direct","relay"],  // 已尝试路径(切换审计)
  },
  "cap": {                         // 发送方设备能力声明(路由优化的依据)
     "os": "win|linux|mac",
     "link": "lan|zt|public",      // 当前链路类别
     "mtu_kb": 256,                // 单帧载荷上限(设备差异:手机/嵌入式小)
     "codecs": ["json","json+gzip","cbor"],  // 支持的载荷编码
  },
  "payload": <base64|json>,        // 业务载荷;>mtu_kb 时分片
  "frag": {"i":1,"n":3} | null,    // 分片序号/总数(仅大载荷)
  "sig": "<hmac-sha256>"           // FLEETD_RELAY_TOKEN 全帧签名(防篡改)
}
```

设计要点：
- **寻址与承载分离**：`route.dst` 是设备名（稳定身份），`route.via` 是承载路径（可切换）——设备不需要固定 IP，路由模块决定走哪条。
- **能力协商内嵌**（`cap` 字段）：每帧自带发送方能力，hub 侧据此选下行编码/分片大小——嵌入式/手机设备自动降级到小帧+gzip，不另做握手。
- **优先级抢占**：hub 侧心跳(prio 0)永不排队；用户远程执行(prio 1)优先于看板数据回传(prio 2)——跨设备调试时命令不被看板流量挤死。

## 3. 协议路由模块（新组件，纯函数核心）

```
core::route::resolve(env: &Envelope, facts: &FleetFacts) -> RouteDecision
```

输入事实（已有数据源，不新造）：
- `agent_seen`：各机心跳最近到达时间（心跳可达性）
- `infra_watch`：内网 ping/端口探测结果（LAN 直连性）
- `fleet.toml workers[].channel`：声明通道 local/ssh/agent
- dev relay 健康度（F1 落地后）

决策表（纯函数、可单测）：
| 条件 | via | 编码 | 备注 |
|---|---|---|---|
| dst == 本机 | local | json | 零网络直执行 |
| agent_seen 新鲜(≤90s) 且 LAN 可达 | direct | json（同网不加压） | 快路径 |
| agent_seen 新鲜 但 LAN 不可达 | relay | json+gzip | 出站兜底 |
| 仅 relay 可达 | relay | json+gzip+分片 | mtu_kb 用设备声明 |
| 全不可达 | unreachable | — | 任务保持 pending，note 标注，不丢 |
| direct 失败 → 自动降 relay；relay 恢复 → 回 direct（滞回 5min 防抖动） |

路由模块**只做决策不做 I/O**（与 dispatcher.rs 同风格），承载执行仍由既有心跳/pull 通道完成——单一职责。

## 4. 帧类型与载荷（本期实装范围）

| typ | 方向 | payload | 说明 |
|---|---|---|---|
| hb | ship→hub | {seat,head,dirty,ver,cap} | 心跳（v1 信封后含 cap 协商） |
| exec.req | hub→ship（随 hb reply 回） | {cmd,timeout,workdir?} | 远程执行请求 |
| exec.res | ship→hub（随下次 hb 上行） | {exit,stdout_b64,stderr_b64,elapsed_ms,frag} | 结果回执，stdout>mtu 分片 |
| pull | hub→ship | 原 PullDispatch | 兼容旧格式，逐步迁 v1 |
| board.data | hub→ship/device | 看板聚合 JSON（gzip） | prio=2 低优 |

## 5. relay 零知识原则（2026-11-30 用户令强化）

**relay 可能是公共服务（第三方托管），不得看到用户信息——只能看协议头做路由。**

### 5.1 relay 可见的（明文协议头）
- `v`（协议版本，做兼容路由）
- `id`、`ts`（去重/过期丢弃）
- `typ`（帧类型粗分类，仅路由所需：控制/数据/大载荷标记）
- `route.dst`（目标设备名——转投地址）
- `prio`（优先级排队）
- `cap.mtu_kb`（按设备能力分片转发）
- `frag`（分片重组提示）
- `sig`（外层签名本体，用于校验但**无法据此还原内容**）

### 5.2 relay 不可见的（端到端加密载荷）
- `payload`（命令/输出/任务文本——**全部业务内容**）
- `cap.os`、`cap.link`、`cap.codecs`（设备指纹，泄漏给公共 relay 属信息暴露）

### 5.3 实现要求
- **payload 端到端加密升为一期必做**（原列 F5 后续，现提前）：hub 与 ship 共享对称密钥（经 FLEETD_RELAY_TOKEN 派生或 persona vault 分发），payload 及 cap 敏感字段用 AEAD（XChaCha20-Poly1305 或 AES-256-GCM）加密，relay 只见密文
- relay 校验的 sig 为**外层签名**（协议头完整性），内层另有 payload 完整性（AEAD 自带）——两层签名，relay 能验外层、无法验内层内容
- relay 日志禁落密文之外的字段组合（防侧信道拼图）
- dev 自建 relay 与公共服务 relay 语义一致：**按零知识标准实现，自建的也不偷看**（未来平滑迁移到公共服务）
- 密钥轮转经 hub 下发（prio 0 控制帧），relay 全程不感知

### 5.4 与 F1 的关系不变
- LAN 可达时流量根本不经 relay；仅兜底路径过公网
- relay 无状态：不落盘、不缓存、断电即失忆（除转发中的瞬时帧）

### 5.5 加密算法协商（2026-11-30 用户令：节点间协商 + 按算力选算法）

实测基准（flagship i9-10880H，4KB 典型帧，1 万次均摊）：
- **AES-256-GCM**：enc 2.9µs/帧（≈1.37 GB/s，AES-NI 硬件加速）——**有硬件加速时明显更快，且省 CPU**
- **ChaCha20-Poly1305**：enc 4.1µs/帧——纯软件实现稳定，**无 AES-NI 的机器（老 CPU/部分 ARM/手机）上反而比 AES 快**

结论：没有全局唯一答案，**按节点算力协商**，这正是帧里 `cap` 字段的职责：

**协商协议**（心跳内嵌，无额外握手）：
1. ship 在 `cap` 加 `"aead": ["aes256-gcm", "chacha20-poly1305"]`（按序=偏好）
2. hub 回 heartbeat reply 时定 `aead_sel`（选中算法），会话期内生效
3. 选择规则（hub 侧纯函数，可单测）：
   - 双方都支持 AES-GCM 且 ship 上报 `aes_hw: true`（CPU AES-NI 探测，probe 已能采 CPU flags）→ **AES-256-GCM**（硬件加速最快最省电）
   - 任一方无 AES-NI → **ChaCha20-Poly1305**（软件实现常数时间，无侧信道，老设备不吃亏）
   - 兜底：交集为空 → 拒绝连接（不该发生：两算法 Rust 库全平台都有）
4. 算法选择写进帧的 `route` 旁（如 `"aead":"aes256-gcm"`），relay 无需感知（它在加密层之外）
5. 密钥长度固定 256-bit，nonce 每帧唯一（随机 12B 或计数器），不因算法切换改变密钥管理

**设备差异收益**：手机/嵌入式（无 AES-NI）自动选 ChaCha20——软件加解密不打满小 CPU；PC/服务器选 AES-GCM——硬件指令几乎零开销。这与你"帧针对设备优化"的思路一致。

## 6. 验收（并入 remote-exec-001 证据目录）

1. 帧编解码往返单测（含 gzip/分片/版本不识别）
2. sig 校验：错签 403、篡改 payload 拒收
3. 路由决策单测 ≥8 例（四态+降级切换+滞回+优先级抢占）
4. 跨设备实测：flagship→work-runner exec.req/exec.res 全链；断 LAN 自动切 relay（模拟），恢复回 direct
5. 帧审计：每帧 id/ts/route/via 落 events 可追溯
6. 英文注释、commit、push、测试全绿

## 7. 明确不做（本期）

- 不做二进制/protobuf（JSON+gzip 已够 fleet 规模；换编码属 v2）
- 不做 P2P 打洞/WebRTC
- 不做加密端到端（一期共享 token HMAC；端到端加密列 F5 后续）
