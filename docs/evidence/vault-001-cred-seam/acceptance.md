# VAULT-001 凭据面切面 — 验收（2026-12-02，席 fleetd）

todo 口径：「trait 切口默认 persona + scope token，两后端并存证明切口够窄，update 面接 cred_ref（D10 预留）；
不做 vault 服务端：验收=换后端=换 crate，调度面零改动」。

## 交付

| 件 | 位置 | 说明 |
|---|---|---|
| 切口 | `crates/core/src/cred.rs` | `SecretRef`（`IDENTITY/ITEM/FIELD`，三段短词；已知 token 前缀 `ghp_`/`sk-`/`pconn_`/`AKIA`… 直接拒）、`Secret`（Debug/Display 只打 len + sha256 前 12 位，Drop 清零）、`SecretError`（Refused/NotFound/Locked/Unreachable/Protocol/Backend）、`trait SecretProvider { kind / source / fetch }`。纯类型零 IO。 |
| 后端 | `crates/vault/` | `from_env()` 按 `FLEETD_CRED_BACKEND` 选：`persona`（Connect API：unix socket 上 HTTP GET，`/api/v1/connect/items` 按 title/name 找条目 → `/api/v1/connect/items/<id>` 取 `ApiKey.<field>` 或 `data.<field>`；token 只从 `PERSONA_CONNECT_TOKEN`/`FLEETD_PERSONA_TOKEN` 环境读）与 `file`（`~/.fleetd/secrets/<identity>/<item>/<field>`，`FLEETD_SECRETS_DIR` 覆盖，必须 0600）。拼错后端名报错不回落。 |
| CLI 面 | `src/main.rs` `cred_face` | `fleetd cred`（打当前后端与来源，不连接）、`fleetd cred check <ref>`（`ok backend=… source=… ref=… len=N sha256=…`）、`fleetd cred resolve <ref>`（stdout 只有值，给 `$(…)`）。每次调用写 `cred.resolved`/`cred.denied` 行（seat `local`，带引用/后端/类型化错误，不带值）；引用格式不对不写行。 |
| update 面 | `src/main.rs` `export_update_token` + `UpdateCfg.token_ref` | fleet.toml `[update] token_ref` → `fleetd update --all/--host/--auto` 开跑前解出，`set_var("GITHUB_TOKEN")` 给 `gh api`/`gh run download` 子进程继承；守卫 Drop 还原原值。**scheduler crate 一行未改**（`git diff --stat -- crates/scheduler` 为空）。 |

## 单元测试（`unit-tests.txt`）

- workspace：**547 passed / 0 failed / 1 ignored**（上一次 CLI-002 基线 535，+12 全是本单）。
- 本单 12 条：`cred::*` 3、`config::tests::update_token_ref_is_optional_and_a_plain_string`、`vault` crate 7
  （`http::tests::parse_reads_status_plain_and_chunked_bodies`、`file::*` 2、`persona::*` 3、`tests::the_backend_is_chosen_by_name_and_typos_are_errors`）、
  `main.rs tests::update_token_ref_exports_the_resolved_value_and_restores_the_env`。
- persona 正向路径 = 测试内起一个假 Connect server（scratch unix socket，按路径回 canned JSON，记录每条 `path Authorization:` 行）：
  两次调用、Bearer 头、尾换行裁掉、`ApiKey` 包裹与裸 `data.<field>` 两种形态；负路径 401→Refused、503→Locked、无 token→Refused（连接前）、
  socket 不在→Unreachable、条目不在→NotFound、字段不在→NotFound 并列出实有字段、非 JSON / 形状不对→Protocol、500 只报码不带 body。
- update 面：file 后端 + scratch `FLEETD_DB`——无 token_ref 不导出；有则守卫存活期间 `GITHUB_TOKEN` = 值、Drop 后还原为原值（含「原来是 gh p_previous」的情形）；
  0644 文件 → Err 含 `0600` 且什么都不导出；账本行全是 `cred.resolved`、含 `ref=fleet/github/token face=update`、不含任何值。
- `lint.txt`：rustfmt --check 五个新文件 rc=0；clippy 在新代码范围内零命中（core/main 其余告警为存量）。

## CLI 实跑（`cli-faces.txt`，scratch `HOME=/tmp/vault001-home` + scratch `FLEETD_DB`）

| 步 | 期望 | 实得 |
|---|---|---|
| `fleetd cred`（无 env） | 默认后端 persona，来源 = 实机 socket 路径，不连接 | `credential backend persona (source /run/user/1000/persona/connect.sock)` + 用法，rc=0 |
| persona，无 token | 连接前就拒 | `credential refused: no PERSONA_CONNECT_TOKEN in the environment (the token is injected, never read from a file)`，rc=1；账本 `cred.denied` |
| persona，`FLEETD_PERSONA_SOCK=/nonexistent/…` | 不可达 | `credential backend unreachable: /nonexistent/persona/connect.sock: No such file or directory (os error 2)`，rc=1 |
| `FLEETD_CRED_BACKEND=file` + `FLEETD_SECRETS_DIR=/tmp/vault001-secrets` | 同一面换后端 | `credential backend file (source /tmp/vault001-secrets)` |
| `cred check fleet/github/token`（0600，哑值 32 字节） | 只打长度与指纹 | `ok backend=file source=… ref=fleet/github/token len=32 sha256=af939b898ad2`，rc=0；输出中 `ghp_dummy` 出现 0 次 |
| `cred resolve fleet/github/token` | stdout 只有值 | 哑值一行，`wc -c` = 33（32 + 换行） |
| 不存在的 field / 四段 / `not-a-ref` / `ghp_…/y/z` | 类型化拒绝 | `not in scope: fleet/github/nope`；`bad credential reference: … want IDENTITY/ITEM/FIELD (three parts)` ×2；`bad credential reference: ghp_…: not a reference (… never a value)`；均 rc=1 |
| `cred frobnicate …` | 用法错 | `usage: fleetd cred check|resolve <IDENTITY/ITEM/FIELD> (got frobnicate)` |
| 0644 文件 | 拒 | `credential backend: … is mode 0644; a secret file must be 0600 (chmod 600)` |
| 空文件（0600） | 算不存在 | `not in scope: fleet/github/empty (… is empty)` |
| `FLEETD_CRED_BACKEND=files` | 拼错报错 | `no credential backend` / `unknown FLEETD_CRED_BACKEND "files" (want persona or file)`，rc=1 |
| 账本核对 | 行里有引用/后端/指纹，无值 | 9 行 `cred.*`；`note LIKE '%ghp_dummy%'` = **0** |
| 用法行 | 含新面 | 默认臂打印 `cred check|resolve <IDENTITY/ITEM/FIELD>` |

## 未实弹 / 边界（如实）

- **persona 正向路径未在实机 socket 上跑**：persona 的 `pconn_` token 不在我的环境里，且按红线不读 gateway-fleet 的文件/环境取 token；
  也**不**拿假 token 打实机 socket（persona 有自动锁策略，误触会波及 gateway-fleet 的 24 个 api_key 消费方）。正向路径由测试内假 Connect server 覆盖，形态照
  gateway-fleet `fleet_apply.py` 的 `ConnectResolver`。拿到注入 token 的席位/旗舰上：`PERSONA_CONNECT_TOKEN=… fleetd cred check <identity>/<item>/api_key` 即可在线验证。
- **`[update] token_ref` 的 update 面未实弹**：`fleetd update` 会真拉/真换二进制并重启服务（红线：旗舰重启只走 systemctl、不动 tray），
  导出逻辑由 main.rs 单元测试覆盖（同一 `vault::from_env()` → `fetch` 路径），gh 子进程继承环境是 `Command` 的既有语义。
- serve 内 6h auto_tick **不**导出 token（已代决：长命进程不把 token 放进自己的环境）。

## 已代决

1. 船侧第二后端 = 文件库（零依赖、0600 可审、与 vault-design 第 2 层「ship 端落盘 ~/.fleetd/secrets/<name>」同形态）。
2. persona 实机只验两条负路径（无 token → 拒；socket 不在 → 不可达）。
3. 审计行 `cred.resolved`/`cred.denied`，seat `local`，与 `update_applied` 等本机事件同归口。

## 文档对账

- `docs/vault-design.md`：状态「待实现」→「切面已落地」+「已落地」节 + 待实现三条（VAULT-002…004）。
- `docs/architecture.md`：功能域表加「凭据」行；crate 表 `core` 加 cred、新增 `vault` 行；依赖边 `vault → core`。
- `README.md`：加 Credential seam 条目。`docs/design-decisions-2026-11-28.md`：2026-12-02 增补。`docs/审计-文档一致性.md`：后续对账一行。
- `todo.md`：VAULT-001 `[x]`，新增 VAULT-002/003/004。
