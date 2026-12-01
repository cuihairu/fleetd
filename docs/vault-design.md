# fleetd vault 设计：机器间密钥/账号/额度统一管理

状态：设计定稿（2026-11-27，用户确认范围）。**切面已落地（VAULT-001，2026-12-02，见文末「已落地」）**；
分发 / 额度查询 / gateway-fleet 纳管仍待实现（todo.md VAULT-002…004）。
前置事实：**persona vault 已存在且在役**（gateway-fleet 的 24 个 api_key
权威源，unix socket + pconn token，litellm/hermes/bifrost 全在消费）。
fleetd **不自建密钥库**，做 persona 的 fleet 分发适配层。

## 范围（用户令）

1. 机器间密钥统一管理 + 加密传输分发
2. 订阅账号管理 + 额度查询
3. litellm / gateway-fleet 类网关工具纳管
4. gateway-fleet 纳入 fleet 管理

## 三层架构

```
1. 权威源  persona vault（已存在）
   ├─ 24 api_key items（zai/kimi/sensenova/xiaomi/qiniu/ark/bifrost/glm…）
   ├─ unix socket + pconn token（scoped read-only）
   └─ 新增条目类型：订阅账号（provider/plan/expiry/额度查询端点）
2. fleetd 分发适配层（新实现）
   ├─ fleetd tools config sync：persona 读 → 公钥封装 → 分发
   ├─ ship 端落盘 ~/.fleetd/secrets/<name>（0600）
   ├─ 通道复用 relay F2 心跳（出站拉取，公网零明文）
   └─ agent spawn 注入环境变量（FLEETD_SECRET_*）
3. 消费面（已有，不动）
   ├─ gateway-fleet fleet_apply 继续管 litellm env.systemd
   └─ hermes .env / bifrost / magpie 只读校验链不变
```

## 分工裁决

| 面 | 归属 | 理由 |
|---|---|---|
| 密钥权威存储 | persona vault | 已在役、有审计、有自动锁策略 |
| litellm 配置渲染 | gateway-fleet fleet_apply | 已成熟，secret refs 机制完备 |
| 机器间分发 | fleetd（新） | persona 是单机 unix socket，无跨机面 |
| 额度查询 | fleetd（新） | 聚合各 provider 用量端点 → fleet overview 加列 |
| agent 生命周期 | fleetd tools 面（同日落地） | install/inventory/config sync |

## 实现顺序

1. F2 心跳通道（ship 出站到 flagship）——vault 分发的载体
2. vault 分发：`fleetd tools config sync`（flagship 拉 persona → 封装下发）
3. 额度查询：`fleetd quota`（persona 条目里的 provider 用量端点聚合）
4. gateway-fleet 纳管：`fleetd status` 加 litellm/gateway 服务健康行

## 安全边界（用户硬要求：数据外发默认关）

- 分发默认关：显式 `fleetd tools config sync --scope <ship>` 才下发
- payload 端到端加密（ship 公钥封装），中继/公网零明文
- flagship 不落任何明文密钥到磁盘（persona 是唯一权威源）
- 审计：flagship 记录谁在何时拉了哪个条目

## 已落地：凭据切面（VAULT-001，2026-12-02）

验收口径是「换后端=换 crate，调度面零改动」，落地如下：

- **切口在 core**（`crates/core/src/cred.rs`，纯类型零 IO）：`SecretRef`（`IDENTITY/ITEM/FIELD`，三段短词，已知 token 前缀直接拒）、`Secret`（`Debug`/`Display` 只打 `len` 与 sha256 前 12 位，Drop 清零）、`SecretError`（Refused/NotFound/Locked/Unreachable/Protocol/Backend，Display 可安全打印）、`trait SecretProvider { kind / source / fetch }`。
- **后端在 `crates/vault`**，`vault::from_env()` 按 `FLEETD_CRED_BACKEND` 选（默认 `persona`，拼错报错不回落）：
  - `persona`：Connect API（本文件第 1 层），unix socket `$XDG_RUNTIME_DIR/persona/connect.sock`（`FLEETD_PERSONA_SOCK` 覆盖），`GET /api/v1/connect/items` 按 title/name 找条目 → `GET /api/v1/connect/items/<id>` 取 `ApiKey.<field>`（或 `data.<field>`）。token 只从环境读（`PERSONA_CONNECT_TOKEN`，别名 `FLEETD_PERSONA_TOKEN`），没有就拒，不读任何文件。
  - `file`：船侧文件库（本文件第 2 层的落盘形态）`~/.fleetd/secrets/<identity>/<item>/<field>`（`FLEETD_SECRETS_DIR` 覆盖），必须 0600，尾换行去掉，空文件算不存在。
- **消费面**：`fleetd cred check <ref>`（打 backend/source/ref/len/sha256，不打值）、`fleetd cred resolve <ref>`（只打值，给 `$(…)` 用）；每次调用写一行 `cred.resolved` / `cred.denied`（seat `local`，带引用与后端，不带值）；引用格式不对不写行（贴进来的 token 不能进台账）。
- **update 面接 cred_ref（D10 预留的钩子）**：fleet.toml `[update] token_ref = "fleet/github/token"` → `fleetd update`（`--all` / `--host` / `--auto`）开跑前经切口解出，`set_var("GITHUB_TOKEN")` 给 `gh api` / `gh run download` 子进程继承，面结束还原原值；scheduler 一行未改。serve 内的 6h auto_tick **不**导出（长命进程不把 token 放进自己的环境）。
- **不做 vault 服务端**：persona 仍是唯一权威源；本切面只是读它的客户端。

已代决（推荐方案直接执行）：

1. 船侧第二后端选文件库而不是再起一个服务——零依赖、0600 可审、与第 2 层「ship 端落盘 ~/.fleetd/secrets/<name>」同一形态。
2. persona 正向路径只用测试内的假 Connect server（scratch unix socket）验收：实机 socket 上**不**拿假 token 探测（persona 有自动锁策略，误触会波及 gateway-fleet 的 24 个 api_key 消费方）；实机只验「无 token → 拒」与「socket 不在 → 不可达」两条负路径。
3. 审计行用 `cred.resolved/denied` 两个 kind、seat `local`，与 `update_applied` 等本机事件同一归口。

## 待实现（已登 todo.md）

- VAULT-002 分发：flagship 拉 persona → 公钥封装 → 经 relay F2 下发 → ship 落盘 0600（即 `file` 后端的填充路径）；默认关，`fleetd tools config sync --scope <ship>` 显式才下发。
- VAULT-003 额度查询：`fleetd quota`，聚合 persona 条目里的 provider 用量端点。
- VAULT-004 gateway-fleet 纳管：`fleetd status` 加 litellm/gateway 服务健康行。
