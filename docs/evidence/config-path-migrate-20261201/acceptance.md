# CONFIG-PATH-MIGRATE · fleet.toml 默认路径迁到 ~/.fleetd/（.hermes 遗留清理）— 验收

单：j1796105085fleetd（用户单，用户 12-01 令「为啥放在 .hermes，和 hermes 没关系，瞎搞」）　仓：fleetd　commit：`c27a052`（代码+文档）+ 证据/todo 提交（见 git log）

## 判定：默认路径全部迁到 `~/.fleetd`，两级兜底（先新后旧）单测 + 旗舰实弹均过；旗舰已切到 `~/.fleetd/fleet.toml`，hosts 前后一致、iroh pin 不丢、远端面照常

### 改动文件（c27a052）

| 文件 | 改动 |
|---|---|
| `crates/core/src/paths.rs`（新） | 路径唯一出处：`config_paths` [`~/.fleetd/fleet.toml`, `~/.hermes/fleet.toml`]、`new_config_path`、`noauto_flag_paths/set`（`~/.fleetd/noauto-nudge/<name>` → `~/.hermes/noauto-nudge/<name>`）、`task_file_paths`（`~/.fleetd/tasks/<tag>.md` → `~/.hermes/cache/scratch/tasks/<tag>.md`）、`dispatch_db_path`（新的存在用新，否则旧的存在用旧，否则新）、`is_legacy`；`_under(home)` 形式 5 条单测；seat/tag 名做单段净化（`/`、`..` 拒绝拼路径） |
| `crates/core/src/config.rs` | `load` 签名不变（十几处 `FleetConfig::load(None)` 零改动），内部走 `load_with_source` → `load_first_usable`：候选**不存在→跳**、**解析成功但无 hosts（拓扑 stub）→跳**、**解析失败→硬错误不静默兜底**；拆 `parse_file`/`load_file`；`hosts` 加 `#[serde(default)]`（否则 stub 直接 parse error 打死兜底）；注释写明 12-01 用户令；+8 条单测，含旗舰现场原样复现（stub 在前、真配置在后） |
| `crates/core/src/lib.rs` | `pub mod paths;` |
| `crates/store/src/dispatch_io.rs` | noauto 旗标 `ALL`/`<seat>` 改读 `paths::noauto_flag_set`（原硬编码 `/home/cui/.hermes/noauto-nudge/…`） |
| `crates/store/src/ledger.rs` | 任务书候选 = 调用方路径 + `paths::task_file_paths(tag)`（原硬编码 hermes scratch dir）；注释对账 |
| `crates/core/src/dispatcher.rs` | auto-dispatch 任务书文本改指 `~/.fleetd/tasks/{tag}.md`（注明旧位置同样认） |
| `src/main.rs` | `db_path()` → `paths::dispatch_db_path()`；`load_config_reporting`：`fleetd host …` 等在 stderr 打 `[config] <实际读取路径>`（读旧路径附「move it to ~/.fleetd/fleet.toml」）；serve 启动 journal 打 `fleetd serve: config <path>`；doc 注释对账 |
| `jobs/idle_watch.py` | `NOAUTO` 单目录 → `NOAUTO_DIRS`（`~/.fleetd/noauto-nudge`、`~/.hermes/noauto-nudge`） |
| `docs/architecture.md` | §4 加「文件位置」一条（当前生效路径） |

### 每个 `.hermes` 残留的处理方式

| 位置（改前） | 处理 | 理由 |
|---|---|---|
| `config.rs:288` 默认 `~/.hermes/fleet.toml` | **迁移**：`~/.fleetd/fleet.toml` 优先，兜底 `~/.hermes/fleet.toml` | 老机器零改动；旗舰 stub（无 hosts）跳过不报错 |
| `dispatch_io.rs:38-40` `/home/cui/.hermes/noauto-nudge/{ALL,seat}` | **迁移**：读侧两级兜底 `~/.fleetd/noauto-nudge/` → `~/.hermes/noauto-nudge/` | 旗标是 hermes 侧脚本/skill 在 mkdir 写的，fleetd 只读，读侧兜底即可 |
| `jobs/idle_watch.py:21` 同上 | **迁移**：同款两目录 | 同上 |
| `ledger.rs:922` 任务书 `~/.hermes/cache/scratch/tasks/<tag>.md` | **迁移**：`~/.fleetd/tasks/` 优先，兜底旧目录 | 任务书由 hermes 编排面写入 scratch（现存 140 份），fleetd 只读 |
| `dispatcher.rs:85` 任务书文本指旧目录 | **迁移**：文本改指新目录并注明旧目录可用 | 给席位看的指引 |
| `main.rs:121` `db_path()` = `~/.hermes/fleetd.db`（112 行旧派单账本） | **迁移（读侧兜底，不搬文件）**：`~/.fleetd/fleetd.db` 存在用新，否则旧的存在用旧 | 行在哪就读哪，不出现两份账本；hermes 侧 `fleet-dispatch.py` 仍可能写旧文件 |
| `main.rs:294` doc「a remote ship has no ~/.hermes/fleet.toml」 | **改注释** | 当前生效路径对账 |
| `docs/acceptance-evidence/dashboard-001.md` 等历史验收记录 | **保留** | 历史记录不动（任务书口径） |
| `docs/design/state-machine-adversarial-gate.md`、`dashboard-3-modes.md`、`orca-patterns.md`、`审计-文档一致性.md`、`todo.md` 头注 | **保留** | 指的是 hermes 任务书 / hermes cron / hermes state.db 等外部系统，不是 fleetd 自己的路径 |
| `~/.fleetd/idle-seat-watch.sh`（仓外文件，引用 `~/.hermes/scripts/send_to_seat.sh` 与 `QUEUE-RELAY-LIST.md`） | **保留（仓外，未动）** | 不在仓内；引用的是 hermes 侧脚本/任务书，属 hermes 自己的路径 |

### 验证

| 项 | 结果 | 证据 |
|---|---|---|
| `cargo build --release` | 绿（`fleetd 0.1.0+gc27a052`） | 04 文件头 |
| `cargo test --workspace` | **502 passed / 0 failed**（core 209、store 121、scheduler 105、…）；新增 13 条（paths 5 + config 8） | 03-cargo-test-workspace.log |
| 迁移前现场（stub 在 `~/.fleetd`、真配置在 `~/.hermes`） | `fleetd host hosts` 7 台；stderr `[config] /home/cui/.hermes/fleet.toml (legacy location; move it to /home/cui/.fleetd/fleet.toml)`；strace openat 顺序 新→旧 | 01、02 |
| 迁移后（`~/.fleetd/fleet.toml` = 真配置 + 拓扑段，1915 B，前 1764 B 与 `~/.hermes/fleet.toml` sha 一致） | `fleetd host hosts` 7 台；stderr `[config] /home/cui/.fleetd/fleet.toml`；strace 只 open 新路径 | 04、05、07 |
| hosts 前后对照 | 表格行 **IDENTICAL**（7 台） | 08 |
| `systemctl --user restart fleetd.service` | active（pid 1632351→1970806，16:49:05）；journal 首行 `fleetd serve: config /home/cui/.fleetd/fleet.toml`；`iroh face: 1 pinned peer(s) from config/env`；event endpoint `http://0.0.0.0:3790`（`[serve] bind` 来自新文件）；`/v1/status` HTTP 200 | 04 |
| iroh pin 不丢 | `fleetd iroh status` openclaw endpoint `a07ceb03…7f7c01` = fleet.toml `iroh_id`，via=direct | 04 |
| 远端面 | `fleetd host run openclaw` / `work-runner` / `cuihaitao` exit 0 | 06 |
| 拓扑面 | `fleetd fleet` 正常解析（`[ship]`/`[fleet]` 段随文件保留） | 本地实跑 |

### 旗舰部署步骤（实际执行）

1. `cp -p ~/.fleetd/fleet.toml ~/.fleetd/fleet.toml.stub.bak`（150 B stub 备份）
2. `~/.fleetd/fleet.toml` ← `~/.hermes/fleet.toml` 原文（1764 B，逐字节）+ 原 stub 的 `[ship]`/`[fleet]` 段（原样，含 `hub = true`，未加 `flagship = true`——拓扑语义不变）
3. `~/.hermes/fleet.toml` 保留不动（兜底，无害）
4. `cargo build --release`（commit 后构建，hash=c27a052）→ `systemctl --user restart fleetd.service`

### 边界 / 未做

- **船未升级**：本单只重启旗舰 serve（任务书范围）。船侧（work-runner 实查）既无 `~/.fleetd/fleet.toml` 也无 `~/.hermes/fleet.toml`，升级后 `load(None)` 行为与改前相同（失败→各面按"无配置"处理）；"只有旧配置"的升级路径由单测 `only_legacy_config_still_loads` + 旗舰迁移前现场（01/02）覆盖。
- 旧派单账本 `~/.hermes/fleetd.db` **未复制/未搬**：读侧兜底（`~/.fleetd/fleetd.db` 不存在 → 读旧文件），避免两份账本；hermes 侧脚本若仍写旧文件也不受影响。
- noauto 旗标目录未迁（`~/.hermes/noauto-nudge/boundless3` 仍在）：写方是 hermes 侧，读侧兜底即可（任务书第 3 条口径）。
- `fleetd host …` 面一直忽略 `--config`（改前即如此，`host` 不在 `cmd_needs_hosts` 表里），本单未改该行为，只加了 `[config]` 行。
- 部署的二进制从本 checkout 工作树构建，含兄弟席未提交的 planner.rs / reviewer.rs / singleinstance.rs / afunix_win.rs / oplog.rs 改动（本席历来如此，未动这些文件）。
- `[config]` 行是 stderr 诊断（与既有 `[host] exit …` 同通道），stdout 不变；`fleetd hosts`/`status`/`machines`/`cleanup`/`dispatch-file`/`iroh status` 走同一加载点也会打。
- `fleetd hosts`（旧面）OS 列显示 `detect_os` 探测结果而非配置（imac 显示 linux），改前即如此，与本单无关。
