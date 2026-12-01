# fleetd TODO

> 依据 docs/design/DECISIONS.md、docs/design-decisions-2026-11-28.md、docs/{relay,vault,worker}-design.md 与 ~/.hermes/cache/scratch/tasks/FLEETD-*.md 任务书整理。2026-11-30 补建——此前本席唯一没有 todo.md，后续单散在任务书「不做」段与席位 memory 里，R5 自动续派对自家席位失明。每项可独立验收；标「阻塞=」的行自动续派跳过。无对应任务书的 ID（IROH-003/004/005、GATE-002/003、EXECUTOR-002/003、QUEUE-002、CLI-002、DASH-AUTH、PRESENCE-PUBLIC、TMUX-*）为本次整理临时编号，立单时以任务书为准。P 级为整理建议，可改。

## 传输层续篇（IROH-001 已落 1b216f1，接着做）

- [x] IROH-002 [P1] 把 exec.req/exec.res 业务面跑在 ALPN fleetd/exec/1 上（设计 docs/design/remote-exec-frame.md + remote-exec-route.md），复用 spawn_accept_face / 4 字节帧帽 / route::resolve：验收=flagship→work-runner 经 iroh 跑一条 host run 等价命令并回结构化结果，local 席 via 输出 local（b55b656…1585b18，证据 docs/evidence/iroh-002/）
- [ ] IROH-003 [P2] 在 dev 机部署 iroh-relay（docs/relay-design.md），hb-send 不再传 --addr：验收=work-runner 仅凭 EndpointId dial 成功，relay_mode Disabled→Custom，ZT 仅作 underlay 的现状解除
- [x] IROH-004 [P2] 持久化 route 迟滞状态（last_route/last_flip 冷启动为 None 是 iroh-001 已知限制）：验收=重启 serve 后 300s 内 direct↔relay 不翻转，单测覆盖（72a3fd0：决策迁 scheduler::route_state，状态 ~/.fleetd/route-state.json 不动 schema，语义照 resolve；scratch 四调用实弹 held→landed→held，旗舰重启前后 via/文件 sha1 一致；顺手修 `iroh status` 无 --config 报 config required；证据 docs/evidence/iroh-004/）
- [x] IROH-005 [P2] 看板加 via 展示（任务/机器视图）：验收=1280px 截图 + 与 `fleetd iroh status` 一致（e4d886b：新 `GET /v1/routes` 走 `route_state::table` 同一决策入口，`/v1/host/<name>` 带 via，MachineGrid/下钻页 via 徽章；生产 7/7 主机与 status 一致，截图 docs/evidence/iroh-005/；原行"数据源 /v1/fleet 已带"不实——summary 面不带路由，补的是只读面）
- [x] IROH-HB-PERIODIC [P3] serve 不发周期 iroh hb（`hb_roundtrip` 只有 CLI hb-send 调），`via_for` 的 agent_seen 事实源是 events 表 600s 内 seat=host 的事件（生产里只有 op.host.* / infra 事件在喂）→ 安静主机 `fleetd iroh status` via 恒 down、IROH-004 迟滞无从体现：验收=serve 每 N 秒向 pinned 对端 hb，work-runner 重启 2 分钟内 last_seen_at 刷新、via=direct（a1f1854 d4bdd3d 3d2d9e9：船→旗舰 spoke→hub，每拍 `GET <旗舰>/v1/iroh` 发现 EndpointId+UDP 口（旗舰重启随机，v4/v6 口不同，3d2d9e9 修族匹配）、只 dial 本地已 pinned 的 id、`HbEnvelope.liveness` 只刷 pinned 行 last_seen_at 不写 events；agent_seen = events 600s OR pinned 行 600s，`endpoint_pin` 不再假目击；配置全 env `FLEETD_FLAGSHIP_URL`/`FLEETD_SELF_HOST`/`FLEETD_IROH_HB_SECS`（默认 120/down 态 15s 重试）；实弹 work-runner 重启 3s 内 last_seen 刷新 via=direct、次拍恰 120s 零日志零 events 行、旗舰重启 via 不翻、旗舰 stop→start 后 10s 恢复；证据 docs/evidence/iroh-hb-periodic/）
- [ ] IROH-HB-IMAC [P3] imac 船侧 liveness hb 未实弹（IROH-HB-PERIODIC 只记可行性）：`FleetD` 服务以 LocalSystem 跑 `serve --service`，env 是服务的不是 ssh 用户的；要做=imac 升到 ≥3d2d9e9、服务环境加 `FLEETD_SELF_HOST=imac`/`FLEETD_FLAGSHIP_URL`/`FLEETD_IROH_TRUST`（服务注册表 Environment 或 `service install` 加 env 参数）、旗舰 `iroh trust imac <id>`、imac 侧能到旗舰 3790：验收=imac 重启 2 分钟内旗舰 iroh_endpoints.imac last_seen_at 刷新、via=direct
- [ ] IROH-HB-CHT [P3] cuihaitao 船侧 iroh liveness 实弹接入（IROH-HB-PERIODIC 在 Windows 计划任务船上的第一次实弹；范围=旗舰 pin + 船侧 env 注入 + 验证，验收过了由编排方勾）：旗舰 `fleetd iroh trust cuihaitao f482ca…`（账本面，fleet.toml 未动）；船侧 `C:\Users\admin\.fleetd\fleetd-run.bat` 加 `set FLEETD_SELF_HOST=cuihaitao` / `set FLEETD_FLAGSHIP_URL=http://192.168.5.188:3790` / `set FLEETD_IROH_TRUST=coding=<旗舰 id>`（SYSTEM 计划任务 FleetD 的 env 是服务的不是 ssh 用户的，原 bat 备份 `.bak-pre-hb`），`Stop/Start-ScheduledTask FleetD` 重启 serve；顺带修 route 事实：窗口内的 iroh liveness 戳也算 infra 可达（09f7d5a，否则不在 infra-watch 表里的船恒 via=relay）。验收=船 run-log 见 `liveness: cuihaitao -> … every 120s`+`flagship up`、旗舰 iroh_endpoints.cuihaitao last_seen_at 每 120s 刷新、`iroh status` 与 /v1/routes cuihaitao via=direct（证据 docs/evidence/iroh-hb-cht/）
- [x] IROH-006 [P3] exec 大载荷：raw 字节端到端 + 超 256 KiB 分片/gzip 而非截断（设计 remote-exec-frame.md 头注 IROH-006 段）：验收=10 MB 与含非 UTF-8 字节的输出跨机完整回传、256 KiB 内不截断（03d10f7 c8a1047：hostexec 留 `stdout_raw/stderr_raw` 每流 64 MiB 帽；ExecResult ≤256 KiB 单帧同旧形状，否则头帧 `frag{enc,stdout_len,stderr_len,chunks}`+块帧承载 raw 字节、gzip 仅在更小时用，老 dialer 见 truncated=true；dialer 先按声明尺寸校验块数/256 MiB 总帽再重组、整个往返 `req.timeout()`+60 s 封顶；CLI plain 写原始字节+状态行移 stderr、`--json` 带 stdout_b64/stderr_b64，MCP iroh_exec 文本每流 256 KiB 帽带 stdout_cut/stdout_len，审计文本每流 1 MiB 帽；实弹 flagship→work-runner 10 MB sha 一致 3.2 s、全字节文件 sha 一致（修前回 3 字节）、405 KB 文本一致、oplog 18.8 MB→1 MiB；证据 docs/evidence/iroh-006/）
- [x] IROH-007 [P1] hb host 声明白名单 → 落为身份钉定（名字表挡不住「声明已允许的名字」，信任必须落在密钥上，决策 decisions/IROH-007-peer-pinning.md）：iroh_endpoints.pinned（schema v13 只升不降），钉源=fleet.toml `[[hosts]] iroh_id` ∪ FLEETD_IROH_TRUST ∪ `fleetd iroh trust`；hb 只刷新精确 (host,id) 匹配的 last_seen，否则 events 记 `iroh.unknown_peer_claim` 并丢弃、绝不建行/改映射；门与 `exec <host>` 只认 pinned 行。验收=陌生身份声明 work-runner 不登记+有事件、其 exec → 126；旧行 pinned=0 → 126，钉后双向 via=direct 通；名字被别的 id 声明后 exec 仍打到真机（15fa928 d0adf29 8e4d93d，证据 docs/evidence/iroh-007/）

## 对抗检查闸续篇（GATE-001 已落 dad1317）

- [ ] GATE-002 [P2] 自动化检查席：review 态由检查席自动跑测试/看截图再 pass（GATE-001 边界明示「下一单」；任务书 FLEETD-GATE-E2E 做 chain test）：验收=一张 adversarial 单无人工介入走完 dispatch→active→review→pass→done
- [ ] GATE-003 [P1] 清理 review 积压：dispatches 表 8 张（GATE-001/DASHBOARD-001×3/RES-002/DBMETA-001/SERVE-001/SCHED-MACHINE-001）+ task_queue 3 张（j1795991996 打回申辩 / j1795993065 SRCQUEUE-001 / j1795993751 SEATKB-001）滞留 >24h：阻塞=审查方过闸（席位不自批），需用户或编排方 fleet_review_decide

## 执行面（EXECUTOR-001 任务书 + D2/D5/D6）

- [ ] EXECUTOR-001 [P2] 席位环境类型登记 + libtmux：seats 表加 executor 列（tmux/container/native/vm，默认 tmux），dispatch 按 executor 路由（非 tmux 先占位明确报错），/v1/fleet 加列；libtmux-rs（pin 0.1.2）进 fleetd-core，新代码用 typed API，tmux_run 14 处调用点渐进迁移不翻：验收=单测 + `fleetd fleet` 显示 executor 列
- [ ] EXECUTOR-002 [P1] workspaces 构建产物清理按 DESIGN §3.5 三铁律落（只删自己的/活跃不删/幂等对账）：现状 486G，Rust target 210G（seep 118G/kode 42G/persona 24G），`fleetd cleanup` 只清 scratch_dir；记账用 dispatches.baseline_head + Stop hook git status 快照：验收=真机清出 ≥50G 且活跃席位 target 未动
- [ ] EXECUTOR-003 [P3] 容器 Executor 试点（D2 远期预案，用户令「先把目前的问题解决」）：ContainerExecutor 作 Executor trait 第二实现，选 seep 或 fishpond 单席位验证镜像矩阵（Go/TS/Rust/Node + claude CLI + 凭据挂载），跑通再扩，Windows 席维持 tmux：验收=容器席完成一张单且 Stop hook / transcript volume 链完整

## 调度与可靠性

- [ ] AGENT-F2 [P2] 常驻 Agent pull 模式（SCHED-MACHINE-001 明示范围外，AgentMachine 现为占位 submit 即拒）：agent API 类型化参数进/结构化 JSON 出、bundle 回推、审计；任务书 FLEETD-AGENT-F2：验收=无逐命令 ssh 状态下 work-runner 经 agent 完成 exec 往返
- [ ] QUEUE-002 [P2] tier2/3 抢占执行落地（QUEUE-001 记录「悬 TMUXHOOK」）：验收=高优单到时低优 running 席被挂起、tmux 会话留尸体、恢复可续
- [ ] RELIABILITY-001 [P2] presence 三态收口 queued/thinking/idle（防「卡住」误判循环，thinking 已有地基）：验收=状态矩阵单测 + 真机 30 分钟无误报
- [ ] TASKWATCH-001 [P2] 验收探针自动化（terminal-status watchdog 自检已落 975e256）：任务声明 evidence（测试命令/截图）→ Completed 时自动跑探针，绿才进 review：验收=一张声明测试命令的单自动跑绿后进 review
- [ ] SELFUPDATE-TICK-ROLLBACK [P1] serve 的 6h 自更 tick（SELFBUILD-001 T2）从未成功过：unit 无 WorkingDirectory，`check()` 在 $HOME 跑 `git ls-remote origin` 必失败，`auto_tick()` 把它当更新失败 → `rollback("local")` 把 `fleetd.bak` 拷回在线二进制（不重启）；12-01 22:49 就这样把含 v14 迁移的在线二进制换回 07:44 的 v13 `.bak`（journal 11-30 04:13/23:14 两次 "update failed AND rollback failed"）：修法=仓库根从 `built_binary()` 推（target/release/../..，回落 cwd）给 check/update_local/live_load 共用；只在 `update_local` 换血之后失败才回滚；回滚不装比在跑镜像更老的二进制：验收=单测（临时 git 仓，cwd≠仓也能 check）+ serve journal 一次 tick 打 "up to date"/"updated"，`target/release/fleetd` 不再被 `.bak` 覆盖（证据 docs/evidence/incident-20261202-ledger-v14/）
- [ ] SCHEMA-V14-TOOLENV [P1] 兄弟席 TOOLENV-001 的 v14 迁移（`tool_env` 表）未提交就被其构建打到生产账本（12-01 21:24:16，旗舰 serve v13 全面拒开 3h53m，01:17 以 1f2318a+v14 工作树构建恢复，`fleetd`/`fleetd.bak` 均为 v14）：阻塞=兄弟席提交 TOOLENV-001（主 checkout 脏 ledger.rs/toolenv 提交前不得再 build 出来跑 CLI/测试）；预防=测试与一次性 CLI 默认不打生产账本（`webhook::tests::foreign_repo_answers_403_even_when_signed` 裸 `store::ledger::open()`，现靠 FLEETD_DB 绕）：验收=cargo test --workspace 不带 FLEETD_DB 全绿且生产 ledger.db mtime 不变；旗舰待 TOOLENV-001 落地后走正规 update 换到含 c689dd8 的构建（GATEWAY-FORWARD-004 前置）

## 工具面 / 凭据 / 运维面

- [ ] VAULT-001 [P2] 凭据面切面（docs/vault-design.md）：trait 切口默认 persona + scope token，两后端并存证明切口够窄，update 面接 cred_ref（D10 预留）；不做 vault 服务端：验收=换后端=换 crate，调度面零改动
- [ ] MCP-TOOLS-001 [P3] ops 工具组收编 fleetd MCP（任务书枚举定稿版，现有 review/memory/job/seat 之外）：ops.process Windows 提权路由（/RL HIGHEST schtask 包装，不直 Stop-Process）等：验收=每工具一条 MCP 实调记录
- [x] MCP-SCHEMA-STALE [P1] schema 升版静默打死在跑的旧 `fleetd mcp`（IROH-007 验收实录：旗舰 27 个 mcp 进程里 25 个早在 v5/v7 升版时就死了，v13 又打死 kode/falcon 两个 v12 席位）：`migrate` 拒新版本无提示，各席 heartbeat/queue/kb 全哑直到重连。修法=mcp 启动与每次 open 撞「newer than this fleetd supports」时打一行明确 stderr 并退出（让宿主会话感知重连）；加 `fleetd mcp stale` 列出 schema 落后的在跑 mcp pid/所属会话；升版 runbook 加一步。验收=用旧二进制起 mcp 打新账本 → 立即退出带提示；stale 列表与 /proc 映射一致（edb115e 2e08d18，证据 docs/evidence/mcp-schema-stale/；fleetd schema / fleetd mcp stale / exit 75）
- [ ] TOOLFACE-001 [P3] 席位工具面集中管理 skill/mcp/tools，`fleetd mcp list` 显示各席注册状态；不做技能内容审核：验收=bootstrap 装的席全绿
- [ ] COMPONENT-TREE-001 [P3] 组件树：机器能力树形组织与路由（用户令 11-28）；依赖 MCP-TOOLS（capabilities 实体）+ DBMETA（已交付）：验收=树查询 API + 路由命中单测
- [ ] RITUAL-001 [P3] 需求流程化：需求拆解→用户核对（硬门）→原子化 todo（格式 `- [ ] ID：动词一句 + 验收一行 + 依赖`），执行席只拿原子 todo（用户令 11-28）：验收=一份真实需求走完全链
- [ ] TRAY-ROLLOUT-MENU [P3] 船上 tray.exe（cuihaitao / imac）换血到含 c98bb82 的 windows msvc artifact，右键菜单只剩 5 行（状态行 / — / 打开看板 / — / 退出 fleetd）：验收=UIA 读两船 tray 菜单各 5 行、无「打开面板」「本机看板」「全局看板」字样
- [ ] LINKSTAB-001 [P3] 隧道稳定性工程（任务书 FLEETD-LINKSTAB-001 完整方案）：验收=按任务书验收节
- [ ] OPS-BROWSER-001 [P3] 浏览器控制面集成微软 Playwright（Node.js 目标机校验；依赖 HOSTRUN-001 已交付）：验收=按任务书
- [ ] OPS-GUI-001 [P3] wingman 能力复刻进 fleet（Rust 原生实现）：验收=按任务书
- [ ] CLI-002 [P3] `--no-agent` 与 `--callback` 旗标（D3 盘点明示未实现）：验收=`dispatch --no-agent` 不起 claude 进程、`--callback` 把 verdict POST 到指定 URL
- [x] CONFIG-URL-001 [P3] 舰队地址/端口写死在代码里（用户令 12-01「为啥把这些 url 都写死在代码」）：tray `board.rs` `DEFAULT_FLAGSHIP = "http://192.168.5.188:3790"` 把一台机的局域网 IP 写进源码；端口 3790 散落 `presence.rs` 死亡钩子、`infra.rs` loopback 探测、`selfupdate.rs` 远端重启脚本、`run_serve_from_service` 固定参数、tray `DEFAULT_PORT`：验收=core 一个 `DEFAULT_PORT` 常量、tray 默认旗舰 URL 读 `FLEETD_FLAGSHIP_URL`（与 IROH-HB-PERIODIC 同一变量）或配置文件、源码里不再有具体 IP 字面量，钩子/探测读配置端口；tray 不动 tray.exe 之外的行为（57e75cc：`fleetd_core::config::DEFAULT_PORT`+`parse_bind` 一处，serve/服务参数/裸拉脚本/infra 自探测全读它；tray 零依赖手抄常量、bin `include_str!` 钉相等并钉 DEFAULT_FLAGSHIP 不复活；tray 旗舰地址 = env → dashboard.conf → loopback 默认；测试换 RFC 5737 地址；源码 IP 字面量 0、生产 3790 只剩两处定义；imac 写 `~/.fleetd/dashboard.conf` 保全 tray 行为；限制：infra-check 独立进程看不见 serve 命令行 --port；证据 docs/evidence/config-url-001/）

## 小修

- [x] QUEUE-SNAPSHOT-TEST-FLAKE [P3] `queue_snapshot::snapshot_tick_gates_on_time_and_writes` 写门依赖进程级 queue_writes 计数，并行测试里别的用例插一脚就假红（MCP-SCHEMA-STALE 全仓实录 1/4 次）：验收=计数按连接注入或用例独占，`cargo test -p store --lib` 连跑 20 次零红（1ce523f：闸抽成 `snapshot_tick_counting(…, cur_writes)`，`snapshot_tick_with` 只读一次 `queue_writes()` 再委托，生产路径不变；用例自带计数不再 `bump_writes()`，103 绿 ×20 零红，证据 docs/evidence/p3-batch-a/store-lib-20x.log）
- [x] PROBE-ADB-TIMEOUT [P1] probe adb getprop 加超时：`probe_adb_devices` 对 `adb -s <serial> shell getprop` 无 deadline，模拟器僵死时 `cargo test --workspace` 卡 42 分钟（iroh-001 验收实录）；probe() 层统一 timeout：验收=kill 模拟器 adb 后 probe 套件 10s 内返回（ec2010e：`run_with_deadline` 进程组+泵线程+try_wait 轮询+整组 kill，`PROBE_TIMEOUT=15s` / `FLEETD_PROBE_TIMEOUT_SECS`，超时=None 不新造状态；全仓 432 绿无看门狗 4:09，真机 `fleetd resources probe local` 15.9s 出结果，证据 docs/evidence/probe-adb-timeout/）
- [x] PROBE-SCRIPT-DEADLINE [P3] probe 脚本面（run_bash_script / run_ps1_script / scp，crates/probe/src/probe.rs 剩余 7 处 `.output()`）仍无 deadline：Windows 全量探测脚本可能合法地慢，帽要比 15s 宽（或按脚本种类分帽）：验收=假 ps1/bash 脚本 sleep 僵死 → probe 套件按帽返回，无孤儿（90f0d47：`SCRIPT_TIMEOUT`=120s/`FLEETD_PROBE_SCRIPT_TIMEOUT_SECS`，脚本本体走宽帽、scp/收尾 ssh 仍 15s，7 处 `.output()` 全换 `run_capped`→`run_with_deadline`；单测 sleep 31.418 僵死 1s 帽内返回且无孤儿；真机 profile local 默认帽 9s、1s 帽实弹 killed 1.05s 返回；ps1 面因 imac/openclaw 当时 No route to host 未实弹，证据 docs/evidence/probe-script-deadline/）
- [x] UPDATE-FACE-LABEL [P3] `fleetd update` 输出 `X -> Y` 的 X 是本地构建哈希、`before:` 打的也是本地版本（selfupdate.rs `from = BUILD_HASH`，main.rs `before: version_string()`），远端旧版本看不到（PROBE-ADB-TIMEOUT 部署实录：显示 `ec2010e -> ec2010e`，实际 .bak 是 2e08d18）：验收=输出改为 pushed/remote-before/remote-after 三段且与 `.bak --version` 一致（bb41d79+a7ace00：三个 update 函数返回 `Swap{pushed, remote_before, remote_after}`，CLI `update on <host>: pushed <p>, remote <b> -> <a>( (restarted))`，`before:` 行删除，auto_tick/账本 note 同格式；真机 work-runner 两轮实录 `pushed a7ace00, remote bb41d79 -> a7ace00`，船上 .bak=bb41d79、服务 exe=a7ace00；首轮抓出 `timeout 10 LD_LIBRARY_PATH=… x` 把赋值当程序名 rc=127 → `remote ?`，a7ace00 修并加 bash 实跑探针用例；windows 的 bak/new 两行只过单测未上 imac；证据 docs/evidence/p3-batch-a/）
- [x] SELFUPDATE-001b [P3] fleet.toml `[update]` 配置段未落（D10 如实登记，内置三机清单够用）：验收=fleet.toml 可覆盖 host 清单（c1ea8ac：`FleetConfig.update: UpdateCfg{hosts}` 缺段/空表回落内置三机；`selfupdate::update_hosts/shape_for/run_update`，`fleetd update --all [--restart]` 逐台跑 guard 一次、失败退出非零，单台 `--host` 按 `shape_for` 路由不再硬编码 imac；实弹 `--all` 抓出三坑并修：local 重建后 `/proc/self/exe` 带 ` (deleted)` 让 linux 船 scp 失败→`on_disk_path`(6f64263)、windows `& fleetd.exe.bak` 被 PATHEXT 拒跑 `bak ?`→Start-Process 探针(6f64263)、scheduler build.rs 监不存在的 `.git/HEAD` 每次全量重编→936e921；pushed 标签改读被发的二进制/工件 commit(8a48f9d)；真机 work-runner/local/imac 三船 `--all` rc=0，证据 docs/evidence/p3-batch-b/）
- [x] PROFILE-TIMEOUT-NOSTORE [P3] profile 面脚本超时（PROBE-SCRIPT-DEADLINE 后 None=空 profile）仍被 `profile_face` 当真写进缓存（1s 帽实弹把 local profile 存空，默认帽重跑才恢复）：验收=脚本超时时 `resources profile` 报 timeout 且不写缓存，旧缓存保留（dcc5e1a：`collect_profile` 返回 `Option<HostProfile>`，None=脚本没应答，`profile_face` 报错不写缓存不动 caps 行；真机 1s 帽 rc=1 "cache left untouched"，profile-cache 行 length=6337 sha 逐字节不变，默认帽命中 [cached]，证据 docs/evidence/p3-batch-b/profile-cache.log）
- [ ] CI-WIN-TEST-GATE [P2] windows.yml 的 `cargo test -p fleetd -p tray` 步 `continue-on-error: true` 把真红盖成绿（tray `socket_path_follows_the_userprofile_rule` 自 TRAY-002 起一直红，没人知道；c98bb82 已修该测试）：验收=test 步失败时 run 可见红，或至少 job summary 列出失败用例名
- [ ] LIBTMUX-MIGRATE [P3] tmux_run 14 处调用点渐进迁 libtmux typed API（随 EXECUTOR-001 后续）

## 阻塞（需用户拍板 / 外部条件）

- [ ] ANDROID-MCP-001 模拟器宿主：WSL2 无 KVM 硬闸（emulator v37 拒 TCG 双架构），半交付：阻塞=待用户拍板宿主（Linux 裸机 / Windows 侧 host）
- [ ] DASH-AUTH web 写操作鉴权设计 token + 审计（DASHBOARD-001 明示本单不做）：阻塞=需拍板安全面
- [ ] PRESENCE-PUBLIC `--public` 暴露面放开环回门禁（PRESENCE-001 边界）：阻塞=需拍板安全面
- [ ] TMUX-CTRL tmux Control Mode：需 daemon ≥3.7（本机 3.6a），源码编译到 /usr/local 并存：阻塞=等真实流需求（2026-11-28 决策暂缓）
- [ ] TMUX-MCP seat_capture/seat_send 补进 fleetd MCP（对齐 fr1sk/tmux-mcp 工具面）：阻塞=TMUX-CTRL 之后

## 已交付（勾账，供对账）

- [x] presence / tmuxhook / attach / memory(MEM-001) / blocked 维度（D1、D3：2049793、e065bb4）
- [x] GATE-001 + GATE-001-IMPL 对抗检查闸（D7，dad1317）
- [x] SCHED-MACHINE-001 机器抽象 CSP（D8）
- [x] SERVE-001 感知面运行位 + infra-watch（D9）
- [x] SELFUPDATE-001 + SELFBUILD-001 自更新 / 每日构建（D10）
- [x] DASHBOARD-001 / 002 / 3a 看板五区块 + 双模式 + 单机下钻
- [x] DBMETA-001 schema 版本管理（meta 表只升不降，现 v12）
- [x] HOSTRUN-001 远程执行五件套（927565f）
- [x] OPLOG-001 操作日志（3c48235）
- [x] QUEUE-001 + SRCQUEUE-001 统一任务队列（SRCQUEUE 单在 review）
- [x] LOADGUARD-001 水位闸（原 LOADSHED-001，D-12）
- [x] RES-002 / RES-CAPS-001 / RES-DISCOVER-001 资源探测三面
- [x] SEATKB-001 席位知识库（单在 review）
- [x] TRAY-001 / TRAY-002 Windows tray + socket 数据面
- [x] TRAY-MENU-DEDUP tray 右键菜单去重（用户令 12-01「面板重复」；c98bb82：菜单=状态行 | — | `打开看板`（旗舰地址 env > dashboard.conf > loopback，一项）| — | `退出 fleetd`，本机/全局看板两项合一，原生面板退役为隐藏路径（代码与 WM_COMMAND 101 臂保留，加一行回滚）；结构由 crates/tray/src/menu.rs 纯函数钉死 + 真 HMENU 遍历单测，windows-gnu 构建 0 warning、wine 跑 windows 测试二进制 13/13；证据 docs/evidence/tray-menu-dedup/；单在 review）
- [x] WEBHOOK-001 + JOB-PAYLOAD-001 webhook 接力 + job 载荷三件套
- [x] WORKDIR-001 席位工作目录约定（5b4dbef）
- [x] IROH-001 互联传输层切换 iroh（1b216f1）
- [x] CI-CROUPIER-DEPENDABOT croupier-i18n CI 单（j1796099804croupier-i18n，Dependabot run 46576425475 `security_update_not_possible` ×3：hono/@hono/node-server/glob 全在 pnpm overrides 下，Dependabot 写不了）：croupier main 4eafc8103（hono 下限 4.13.16 + node-server 1.19.18 范围键 + glob override 收界 `<11.0.0`）→ 97affd523（**代决** node-server 2.1.11 跨 major，node-ws 1.3.2 跟随；预防批次 cross-spawn critical/body-parser/probe-image-size/pbkdf2/zod）→ 00af74d97（sdks/js + sdks/plugins/js 同款 cross-spawn override + probeplugin.proto 镜像同步）；alerts open=0（今日 fixed 15），audit 0 critical/0 high；node-server 2.x 实弹 `max dev`（/ 200、静态 200、HMR 101、穿越探测 SPA 兜底）+ `max build` 124 文件；glob 10.5.0 GHSA-3g3m-2fjr-6pw4 保留不修复（jest 30/rimraf@5 实例，同时满足 #531 要 >=14.0.6），Dependabot 已按 auto-dismiss 规则标 `auto_dismissed`（#532 sdks/js、#535 web），不需手动 dismiss；证据 docs/evidence/croupier-ci-dependabot-20261201/；第二张单 j1796101044croupier-i18n（push A 后 1 分钟自动起的 run 46578478615，job 创建时 alert 清单陈旧：#531 已在 4 秒前 fixed、#491 等待 push B）同批修完，证据 docs/evidence/croupier-ci-dependabot-run2-20261201/
- [x] CI-SANDTABLE-GSTREAMER-PREFETCH sandtable CI 单（j1796101056sandtable，桌面安装包 run 46578145556 ubuntu 腿 `hash mismatch of downloaded file`）：tauri-bundler 打 deb 下载 GStreamer asset 插件一次不重试，拿到坏 body（19 ms 即败；资产哈希与 gst_plugin.rs 钉值相等、前五晚全绿、同 commit rerun 即绿）；sandtable main 254f5c9 加「预取 GStreamer asset 插件(bundler 缓存)」步骤（curl 重试 + 钉值 sha256 到 `~/.cache/tauri/gstreamer-1.0/<arch>/`，失败只 warning），3bbb4eb 对账文件头陈旧注释（f2c10e7 起 dispatch 同样发滚动 nightly，`nightly` 入参无作用）+ sandtable todo.md 落账；验证 run 46584963620 三腿+安装冒烟+nightly-release 全绿（runner 上预取 OK、打包段 0 行 Downloading）；ci.yml `test` 腿 Clippy `doc_lazy_continuation`（xlsx.rs:21-22）是 main 自 11-28 起的预存红，兄弟席工作树里已有修法未提交，未动；证据 docs/evidence/sandtable-ci-gstreamer-prefetch-20261201/
- [x] CONFIG-PATH-MIGRATE fleet.toml 默认路径迁出 `~/.hermes`（用户令 12-01「为啥放在 .hermes，和 hermes 没关系」；c27a052：`fleetd_core::paths` 一处定义，配置 `~/.fleetd/fleet.toml` → `~/.hermes/fleet.toml` 两级兜底，无 hosts 的拓扑 stub 跳过、解析失败硬错误；noauto 旗标 / 任务书 / 旧派单账本同款读侧兜底；`fleetd host …` stderr 打 `[config] <实际路径>`，serve journal 打 `fleetd serve: config <path>`；13 条新单测、全仓 502 绿；旗舰 `~/.fleetd/fleet.toml` 已写真配置+原拓扑段（stub 备份 `.stub.bak`，`~/.hermes/fleet.toml` 保留），重启后 hosts 7 台前后一致、iroh pin 不丢、远端面照常；证据 docs/evidence/config-path-migrate-20261201/）
- [x] I18N-DRAIN-SEATS fleetd 席位注释中文→英文（j1796107484fleetd，用户令「主要是改席位」）：88 处/24 文件（.rs/.py 注释；字符串/标识符/席位任务书文本逐字保留）归零，i18n gate OK；新增 scripts/ci/{cjk_comment_lexer,check_no_cjk_comments,verify_comment_only}.py（Rust/Python/shell 注释跨度词法器，跳过字符串字面量；--count-only；verifier --staged 比索引）+ .github/workflows/windows.yml 加 i18n gate 步；兄弟席脏文件 reviewer.rs/singleinstance.rs 只提交第 1 行注释 hunk（索引 blob 法，兄弟席 rustfmt 噪声留工作树不入库）；cargo test --workspace 502 绿、tray x86_64-pc-windows-gnu check 绿；证据 docs/evidence/i18n-drain-seats-20261201/。kode/beacon 侧同单接力见 kode todo.md I18N-DRAIN 行。**收官（2026-12-01）**：kode 五批落 41131→39202 处/1656→1456 文件（0c29fc923/8df3ae0c4/60d39b776/127db863c/e6e431c8b + 台账 0109ecf1a，ratchet 门禁+comment-only 逐字节+vitest 13296 绿/批），余量由 kode todo.md I18N-DRAIN-002 接力；beacon 5044721 归零；验收 docs/evidence/i18n-drain-seats-20261201/acceptance.md。
- [x] INCIDENT-20261202-LEDGER-V14 旗舰 serve 恢复（非派单，GATEWAY-FORWARD-001 收官时发现）：生产账本 12-01 21:24:16 被兄弟席未提交的 TOOLENV-001 v14 迁移升版，serve（v13）全面拒开 3h53m（scheduler/presence/load/iroh hb/看板 500，/v1/iroh 仍 200 所以船没察觉）；22:49 自更 tick 误回滚把在线二进制换成 07:44 的 v13 `.bak`。01:17 以 1f2318a+v14 工作树构建（唯一存在的 v14）装为 `fleetd` 与 `fleetd.bak` 后 `systemctl --user restart fleetd`，重启后 0 错误、五面 200、三船 liveness 2 分钟内回来 via=direct；旧二进制全留 `~/.cache/fleetd-incident-20261202/`；账本未手改。后续=SELFUPDATE-TICK-ROLLBACK / SCHEMA-V14-TOOLENV；证据 docs/evidence/incident-20261202-ledger-v14/

## GATEWAY-FORWARD（AI 模型请求 mesh 转发到统一网关；设计 docs/design/gateway-forward.md）

- [x] GATEWAY-FORWARD-001 [P1] 转发面实现：ship 侧 `127.0.0.1:8081` 监听（`FLEETD_GATEWAY_LISTEN` 可配，无旗舰不启）+ iroh ALPN `fleetd/gateway/1` 双向字节管道（TCP-over-QUIC，不解析 HTTP/SSE 不缓存）+ 旗舰侧 accept 后 dial 本机 loopback:8081 + 并发闸（默认 16，env 可配）+ 旗舰不可达 30s 内降级关监听。验收：非流式/SSE 各一跑通、并发 17 拒 1、关旗舰后新连接被拒而非挂起。证据 docs/evidence/gateway-forward/。（c689dd8：`scheduler::gateway` 两端面 + serve 接线；实测 models 88 模型与直连一致、SSE 首块 +0.13s/86 块逐段到、17 路 0.03s 内 reset、旗舰 kill 后 6.1s 拒连+在飞 5.0s 被 cut、重启后 10.8s 自愈；落地拍板=每连接新拨不缓存（iroh selected_path 钉旧口）+ inflight 显式 close + dial 失败即重探；单测 11 个、workspace 513 全绿；只验了 Linux loopback 两进程模拟，真船接入见 004）
- [ ] GATEWAY-FORWARD-004 [P2] 真船接入：work-runner（Linux）/cuihaitao（Windows）serve 环境加 `FLEETD_GATEWAY_LISTEN`（默认即 8081，船上无 Bifrost 不冲突）、确认旗舰 pin + `FLEETD_FLAGSHIP_URL` 已有，升级到 ≥c689dd8 重启 serve；验收=船上 `curl 127.0.0.1:8081/v1/models`（带 x-bf-vk）经隧道返回模型列表、流式 chat 一条、`systemctl --user stop fleetd` 后 30s 内拒连、start 后自动恢复；Windows 船 tray 无关、serve 为服务（env 走服务注册表，参考 IROH-HB-IMAC 的做法）。证据 docs/evidence/gateway-forward-ship/。
- [ ] GATEWAY-FORWARD-002 [P1] Bifrost 收面：8081 从 0.0.0.0 收回 loopback（LAN 席位改走 ① Direct 面或 ③ gateway 隧道），VK 仍为唯一鉴权；部署面操作+验证 LAN 直连不再可达、隧道路径仍通。证据同上目录。LAN 席位先行改 base_url 收编（cuihaitao/openclaw）。
- [ ] GATEWAY-FORWARD-003 [P2] 席位收编清单：各 ship 席位 base_url 指向 ship 本地 `127.0.0.1:8081`，保留直连兜底切换说明（VK 不变，一行 env 切回）；台账记录每台机器切换前后证据。
