# fleetd 设计决策记录（2026-11-28 与用户讨论定案）

> 本文档沉淀 2026-11-28 会话中的架构讨论与决策。状态标注：已落地 / 进行中 / 排队 / 远期预案 / 明确否决。

## D1. tmux 原生机制的定位与边界 已落地/进行中

讨论起点：用户问「tmux 难道没有后续之类的机制吗」。

结论：tmux 原生四层机制，fleetd 此前只用了一层。补齐后形成三层感知模型（agent-support.md §5 的实现化）：

| 层 | tmux 机制 | 感知能力 | 状态 |
|---|---|---|---|
| 语义层 | Claude Stop hook → /v1/events | 任务完成/结论 | [已落地] 既有 |
| 活性层 | transcript 尾部分析（时间戳+pending tool_use） | 在跑/空闲/长命令 | [已落地] presence 落地（2049793） |
| 死亡层 | `set-hook -g pane-died` + `remain-on-exit` | 席位崩溃秒级感知+退出码 | [已落地] 落地（e065bb4） |
| （参考） | Format 变量 `#{pane_pid}` `#{pane_dead}` | 进程名/死活/attach 数 | [已落地] dispatch_io 既有 |

边界（重要）：tmux 全部机制只看「终端层」（会话/pane/进程），看不到 pane 内 claude
在干什么——那层信息只在 claude hook 与 transcript。Control Mode（`tmux -C` 结构化事件流）
暂缓：仅当出现「席位输出实时流」硬需求再上，当前 transcript+hook+tmux-hook 三层已覆盖
状态判断全部场景（2026-11-28 决策）。

已落地细节（e065bb4）：
落地件：

- `remain-on-exit` 全局开（serve 启动 ensure，幂等）：席位崩溃留尸体+退出码
- `set-hook -g pane-died` → POST /v1/events（kind=pane_died，observational 不裁决）
- presence 状态枚举扩展 `dead`（区别于 gone：尸体在，退出码可查）

## D2. VFS/容器化构思：用户提出「虚拟文件系统更彻底」→ 收敛为 Docker Executor [远期预案]

讨论链：用户先提「构建一层虚拟文件系统更彻底」（解决任务文件记账+退出清理+越跑越慢），
后自我修正「这个构思就是 Docker 了」，再确认「不需要对实体机做操作的任务，Docker 是不错的方案」。

决策过程记录：
1. 自研 VFS 被双方共同否决：FUSE 仅 Linux，Windows 侧（imac/openclaw 真机席位）无成熟
   用户态方案；且 DESIGN.md 边界（单二进制、无 Docker、不做 K8s）本就排除自研运行时。
2. 用户正确指出 Docker 持久化成熟（named volume / bind mount / commit / restart 策略），
   「容器=无状态=丢缓存」的反对论点不成立——CLAUDE.md、target/、node_modules 全可 volume
   挂载，增量缓存延续。
3. 收敛结论：任务画像分类决定席位形态——
   - 容器友好（约 7 成）：croupier 系/boundless/kode 系/fishpond/sandtable/rillane 系/seep
     （纯代码栈、CI 在云端、无真机依赖）
   - 必须裸机（约 3 成）：beacon（WinUI 真机走查）/custos（OpenWrt+Windows 验收）/
     persona（Edge 真机）/chirp（部分）
4. 架构落点：worker-design.md 的 Executor trait 第二实现——
   `TmuxExecutor`（现有，真机/长记忆席位）+ `ContainerExecutor`（新，纯代码席位）。
   派单路由按任务标签选择；presence/hook/记账全复用（容器内 claude 照样有 Stop hook，
   transcript volume 挂出）；文件记账用 `docker diff` 白送。

状态：[远期预案] 远期预案（用户令「先把目前的问题解决」）。触发条件：presence/attach/memory
队列清空后，选一个任务独立的仓（seep 或 fishpond）做单席位容器试点，验证镜像矩阵
（Go/TS/Rust/Node 基础镜像含 claude CLI+凭据挂载）→ 跑通再扩。Windows 侧席位维持 tmux。

关联修正：讨论中确认「越跑越慢」的量化现状——workspaces 合计 486G，其中 Rust target
约 210G（seep 118G/kode 42G/persona 24G…）。既有 `fleetd cleanup` 只清 scratch_dir 不管
workspaces 构建产物。DESIGN.md §3.4 FileFs/§3.5 三铁律（只删自己的/活跃不删/幂等对账）
仍为未实现的正确设计，作为容器化之前的过渡方案排队（写记账用 dispatches.baseline_head
+ Stop hook 时 git status 快照进台账）。
更新 2026-12-02（EXECUTOR-002）：`fleetd cleanup targets [--apply] [--idle-hours N]` 已落
三铁律——候选只认 workspaces 根下带 Cargo.toml 的工作区里的 `target/`；/proc 里任何进程的
cwd 或 exe 在该工作区下即活跃不删，最近一次构建在闲窗内（默认 72h）也不删，无构建标记按
活跃处理；默认 dry-run，报告逐条写理由与大小，`--apply` 后账本记 `cleanup.targets`
（freed_bytes）。旗舰 checkout 与本二进制所在 checkout 永不碰。首跑（--idle-hours 24）
清出 20.0 GiB（kode-golden-fix），活跃席位的 target 未动；定时跑待旗舰换到含本提交的
构建后用 `fleetd job add` 挂每周一次。

## D3. fleet 功能进度基线（2026-11-28 盘点）[已落地]

规划 17 项功能面；盘点时未实现的 `--no-agent` 与 `--callback` 已于 2026-12-02 落地（CLI-002，见下）；
attach 与 memory 同样已落地，见 `src/main.rs` 子命令集。
更新 2026-12-02（CLI-002）：`--no-agent` 落为 `fleetd serve --no-agent`，不是 dispatch 旗标——
architecture.md 的语义是旗舰纯控制面（本机不执行）。同一开关另有 `FLEETD_NO_AGENT=1` 与
`[flagship] agent_enabled=false`，优先级旗标 > 环境变量 > 配置 > 默认开；关闭后 dispatch 跳过本机
`[[hosts]]` 条目（`ssh = "local"`，或名字等于 `[ship] name` / `FLEETD_SELF_HOST`）与
`channel = "local"` 的显式 worker，机器面与 legacy 两条路都过闸，`fleetd agent` 在关闭的机器上直接
退出。`--callback <url>` 落在 `dispatch` / `dispatch-file` / `seat fire`：注册是
`~/.fleetd/callbacks/<seat>.json` 边车文件而非 events 行（events 行会被 route_state 的 agent-seen
窗口读成席位活性），serve 摄入该席位下一条终止事件（stop/session_end/subagent_stop/teammate_idle）时
POST 结论 JSON 一次，送达前先消费文件（死端点/非 2xx 只记 `callback.failed`，不重试），`fleetd callback`
列出待触发的注册；`--headless` 无席位无 Stop 事件，拒绝配 `--callback`。已代决：todo 原验收写
`dispatch --no-agent`，按「纯控制面」语义改为 serve 旗标。验收见 `docs/evidence/cli-002-no-agent-callback/`。

已完成关键件：
- presence 层（2049793）：presence 表 + transcript 判定（ACTIVE/IDLE/STUCK/GONE，
  后加 dead）+ `/v1/fleet/summary` 端点 + `fleetd fleet` ANSI 表
- TMUXHOOK（e065bb4）：见 D1
- 阻塞维度（当日）：SeatEvent.blocked + decide() actionable 口径 + `fleetd blocked` 列表
  + stop-hook 上报——全阻塞席位自动 Noop 不再空烧
- 自然语言 dispatch：`fleetd dispatch "人话"` + workspaces 模糊匹配 + 送达校验

## D4. 派单/席位管理约定（当日新增）[已落地]

- fleetd 仓单据在 fleetd 专属会话做（用户令：不在借来的 courier 席做）：席位=workspaces
  子目录约定对 fleetd 仓同样成立。fleetd 会话 cwd=/home/cui/workspaces/fleetd。
- 队列自动推进（用户令「派完不需要问，直到全部完成」）：前单 commit 落地+席位 idle →
  立即派下一单；停止条件仅三种（验收做不到/需拍板安全面/连续派发失败）。
- courier 额度耗尽教训：单席位连续大队列任务会烧完额度，大队列应分摊到同仓专属席位。
- `fire_seat.sh` 第二参数是 tag（tasks/ 下文件名去 .md），传全路径会拼出坏路径。

## 关联队列
`~/.hermes/cache/scratch/tasks/QUEUE-2026-11-28.md`（5 单滚动状态）。

## D5. tmux 库生态调研与集成决策（2026-11-28 用户令「集成 libtmux」「测试验证 tmux-mcp」）[进行中]

调研结论（生态盘点）：
| 库 | 语言 | 形态 | 版本要求 | 评估 |
|---|---|---|---|---|
| libtmux（Rust，libtmux-rs） | Rust | 异步 typed 对象模型+ControlMode+subscribe | Rust 1.85+，tmux >= 3.3a（基础）；control-mode 需 daemon >= 3.7 | 选用（pin =0.1.2，API 未稳） |
| tmux_interface | Rust | 同步命令 builder | 老 | 备选，无 control mode |
| libtmux（Python） | Python | ORM 式对象模型，tmuxp 同门 | tmux >= 3.2a | pyhost 侧可选 |
| tmux-mcp（fr1sk/nickgnd 等） | MCP | agent 直控 tmux | node | 已实测，见下 |

版本硬事实（本机）：tmux 3.6a（ubuntu 26.04 源顶）→ libtmux Rust 基础对象模型可用，
control-mode/subscribe/pane-stream 不可用（需 daemon ≥ 3.7 final）。升级路径=源码编译
tmux 3.7+ 至 /usr/local/bin（与系统 3.6a 并存），暂不做——control-mode 等有真实流需求再升。

集成策略（避免大翻面）：libtmux 进 fleetd-core 依赖，新代码（presence 对账 pane 查询等）
用 typed API；现有 tmux_run 14 处调用点不翻，新旧并存渐进迁移。

tmux-mcp 实测（2026-11-28 编排方验证，fr1sk/tmux-mcp）：
- 依赖干净（仅 @modelcontextprotocol/sdk + zod），npm install+build 通过
- stdio JSON-RPC 握手 ok；tools/list 14 个工具：list_sessions/windows/panes、capture_pane、
  send_keys、new_session/window、split_pane、kill_*、rename_*、get_config
- 实调 list_sessions（返回全部席位 JSON）与 capture_pane（读 fleetd 席实时屏）均正确
- 评估：能力面=席位管理的只读+操作基本盘，缺 hook/presence 集成。对 fleetd 的价值=
  参考其工具面设计（fleetd MCP 补 seat_capture/seat_send 时对齐）；或作为 Hermes 侧独立
  通道（不经 fleetd 直控 tmux 的旁路，调试用）。不建议直接上生产主力通道。

## D6. 席位环境类型登记（2026-11-28 用户令）排队→FLEETD-EXECUTOR-001

用户令原文：「席位记录的时候需要记录环境类型 是tmux 还是docker 还有native 还是各种vm」。
落点：seats 表加 `executor` 列（枚举 tmux/container/native/vm，默认 tmux），dispatch 路由
按 executor 分派（container/vm/native 先占位明确报错，容器试点单来填），/v1/fleet 输出加
executor 列。与 libtmux 集成合并为 FLEETD-EXECUTOR-001（队列 #7）。

## D7. 任务状态机加对抗检查闸（2026-11-28 用户令，复盘 7 例「报完成被推翻」）[已落地]

用户令原文：「那么这些是否可以设计到 fleet 中 分配的任务的状态机 完成之前有一次对抗检查」。
把「对抗检查后才能说完成」从编排方自觉升级为 fleetd 状态机强制闸——席位报 Completed
不直接落 done，先入 `review` 态，检查方复核效果过闸才 done，不过闸打回并记录原因。

状态机：dispatch（记 baseline）→ active → Stop hook 报 Completed →（gate 纯函数）
→ `review`（对抗检查态）→ review_pass（带证据）→ done；review_fail → `review_failed`
（打回原因入账，行重开，席位下轮 Stop hook 重新走 verdict）；打回 ≥2 次升级上报编排方。
非 Completed verdict（Partial/Stalled/NoProgress）不进 review，按既有语义处置。

验收档位（TaskSpec.acceptance，任务书里 `acceptance: <mode>` 声明）：
- `self-check`：纯文档/勾账类，Completed 直接 done；
- `adversarial`（默认，未声明或读不到一律按此）：入 review，编排方或检查席复核；
- `user-verify`：入 review + 事件链推「待用户亲验」（beacon 岛类任务硬门）。

落地件（FLEETD-GATE-001）：
- core/gate.rs 纯函数 `gate(verdict, &TaskSpec) -> GateDecision`（EnterReview/DirectDone/Reject）；
- store 迁移：dispatches 加 `state/acceptance/evidence_path/review_note/reject_count` 列
  （ALTER 容错+存量回填 done），events 加 `note` 列；ingest 在 Completed 处走闸；
- 检查面：`fleetd review list|pass|fail` CLI + MCP `fleet_review_list`/`fleet_review_decide`；
- 证据强制：pass 无 `--evidence` 拒绝（没有证据就没有 done），evidence 落列可审计；
- 事件链：入 review 落 `review_pending`，打回落 `review_rejected`，升级落 `review_escalated`，
  滞留 >24h 落一次 `review_stale`（去重）；/v1/fleet 每席位带 `review` 计数，status 面板加
  review/bounced 列。

边界：检查方本单仍是编排方（Hermes）人工/半自动过闸；自动化检查器（跑测试/看截图的
review 席）是下一单——已落 GATE-002，见文末 2026-12-02 增补。review 态超时不设自动过闸——宁可积压不可虚过。

## D8. 机器抽象 CSP 化（2026-11-28 派单 FLEETD-SCHED-MACHINE-001）[已落地]

把 fleetd 执行链抽象成 Go CSP 模型：machine=processor、task=message、dispatch=send、
receipt=receive，channel 是唯一通信面。落地件 `core/machine.rs`（~1500 行，10 单测全绿）：
- MailboxMachine：每机一个 mpsc 信箱（cap=max_concurrent=N），N 个消费者任务各持一个
  Semaphore 许可；许可先于 recv 是要害——否则消息进等待队列，背压永不显形（真机
  演示 run1 踩过：投递 3.5s 占着槽，j2 看似"负载改道"实为信箱未满）。全满 → `MailboxFull`
  错误，Pool::route 顺次改道，全满时报错并列出背压机清单。
- 多提交竞态：Queued 记账+jobs 表插入必须先于 try_send，Err 回滚——drainer 在另一线程，
  消息入道瞬间就可能被消费。
- 取消走专用无界通道+专职任务：绝不排在作业后面；状态先迁移再 stop，未知作业 let-else。
- Scheduler::run：tokio::select! 轮 pending_rx/event_rx/ticker；ticker 需 `if 源仍开` 守卫，
  否则 `else` 臂永不可达、循环退不出（实测踩过）。
- Executor 迁移：`Machine` trait（id/caps/submit/status/cancel/load）+ `Executor` trait
  （kind/deliver/stop），TmuxExecutor 承接原 agent 面（stop=L1 kill-session+L2 pkill，L3
  台账闸仍由调用方组合），HeadlessExecutor 承接 headless 面逐字迁移；AgentMachine 占位
  （pull 模式，relay F2 范围外，submit 即拒）。
- 配置兼容：hosts 配置原样可用（按 executors 派生 channel），fleet.toml `[[workers]]`
  显式声明则替换派生值。
- 接线：`fleetd machines` CLI（活表走 /v1/machines UDS 面，`[live]`/`[static]` 标注，
  PROCS 列用 Claude 进程探针）；serve 起真池（build_machines→publish_machines→Scheduler
  30s 对账）；dispatch CLI 先走机器池、Err 回落 legacy 面逐字保底（零回归）。
- GATE-001 挂接：机器池只做投递 reservation（Completed→Stop hook→台账 ingest 的 review
  闸不动，复用既有链）。

真机验收（`tests/csp_dual_machine_demo.rs`，#[ignore] 手动跑）：LocalMachine 本席 tmux +
SshMachine work-runner 双机各 1 槽，j1 本地、j2 满载改道远端、j3/j4 入队、j5 双满背压报错、
双 pane 见任务书原文、cancel 真杀 tmux 会话——2026-11-28 四机位全绿 15.3s。
陷阱实录：全新目录的信任框默认选「No, exit」，投递的 Enter 会确认退出（headless
`-p` 预信任不落盘，run2/run3 连败）；解法=目录放已信任的 workspaces 根下+等待循环里
见「Yes, I trust this folder」就 Down+Enter（run4 实证）。

## D9. 感知面运行位上线（2026-11-28 派单 FLEETD-SERVE-001）[已落地]

四盲区定案（serve 从未运行=presence/events/review 全死数据；fleet-watch 只扫本机 tmux；
设施面零探测；imac 服务 STOPPED 无人知）的落地单。四件套：
- serve 常驻：systemd 用户单元 `Restart=always` + `RestartSec=3`（kill -9 实测 ~3s 复活）；
  ExecStart 加 `--http`，且 run_serve_cli 改为 TCP 3790 与 UDS 双面并存（原实现互斥，
  --http 会丢 tray 面已修）：TCP 面 fleet-watch/curl 用，UDS 面留给本机 tray。
- GATE-001 HTTP 面：`GET /v1/review`（backlog JSON）+ `POST /v1/review`
  （{id,decision,evidence|reason}，与 CLI 同规：pass 无证据拒、fail 无理由拒），loopback 门。
  `/v1/seats` 作为 /v1/fleet 别名面（spec 点名可查）。
- infra-watch：新 `scheduler::infra` 模块 + `fleetd infra-check` CLI，注册机清单
  [local(3790 自检+`pgrep -x "tmux: server"`), work-runner(ssh pgrep fleetd),
  imac(ssh `sc query FleetD`→RUNNING)]；状态文件 `~/.fleetd/infra-watch.json` 去重，
  只在翻转时发声（首见 down 也算事件）：up→down 落 `infra_down`，down→up 落 `infra_up`。
  fleetd job `fleetd-infra-watch` */5 调度。
- imac 真实故障根因修复（试验中活捉）：FleetD 服务一启就崩（SCM 1067）。链路=
  `.fleetd\` 根散落 python3.dll/python314.dll 但无 runtime\ 捆绑目录→configure_bundled_runtime
  早退→PYTHONHOME 未设→exe 旁裸 python314.dll 加载后找不到 Lib\encodings→Py_Initialize
  直接 abort（"pyhost init failed→回退系统 python"的优雅设计根本没机会执行——Py_Initialize
  失败不返回错误而是杀进程）。修复=补齐 `runtime\`（python3.dll+python314.dll+Lib\+DLLs\，
  源 scoop python 3.14.4 同源），服务即稳态 RUNNING，infra 链下账完整 down→up。

验收实录（2026-11-28）：curl 127.0.0.1:3790/v1/fleet 活数据（seats/presence/review 计数）；
kill -9 → ~3s 复活；imac 停服→infra_down→修复→infra_up 全链落 events 表；cargo test 全绿
（scheduler 30 含 infra 3 测试：sc query 解析/翻转去重/注册机清单）。
教训：`pgrep -x tmux` 在 Linux 永远不中——tmux server 进程 comm 是 `tmux: server`。

## D10. fleet 自我更新（2026-11-28 派单 FLEETD-SELFUPDATE-001）[已落地]

用户令「fleet 怎么自我更新」。版本标识=git 短 hash（build.rs 钉进二进制，
`fleetd --version` = `0.1.0+g<hash>`），update 流程全部以 hash 对账：
- `fleetd update --check`：git ls-remote origin/main 对比 build hash，只读；网络失败明确
  报错不半升级（附带 behind 统计）。
- 本机（systemd 单元直指 target/release）：cp fleetd→fleetd.bak → `git pull --ff-only` →
  `cargo build --release` → `--restart` 时 `systemctl --user restart fleetd`。
- 远程 linux（work-runner 跑法=`~/.fleetd/fleetd serve --port 3790` 裸常驻）：scp 到
  `.fleetd/fleetd.new` → 远端一条命令 cp .bak+原子 rename+`--version` 核对；`--restart`
  时 pkill+setsid nohup 重拉（ssh 会话不得持有进程）。
- windows（imac）：scp 到 `fleetd.new.exe` → PowerShell 单脚本 Stop-Service→备份→换→
  Start-Service（停窗=脚本自身秒级）；tray exe 存在才顺带换（TRAY-001 部署待编排方，
  absent 时跳过不报错）。
- 安全闸：活面 guard——/v1/machines 跑动负载 running+queued>0 且无 `--restart` 就拒绝
  弹面；每个被换二进制留恰好一份 `.bak`；`update --rollback [--host]` 用 .bak 还原。
- 记账：update_applied（from→to）/update_rollback 落 events 表。
  - 2026-12-01 UPDATE-FACE-LABEL 修订：from→to 的 X 原是 CLI 自身 BUILD_HASH（跑 update 的
    二进制通常已重建过，远端旧版本看不到），改为 note 记 `pushed <p>, remote <before> -> <after>`，
    before/after 读目标机上 `.bak --version` / `fleetd --version`；CLI 同格式，`before:` 行删除
    （证据 docs/evidence/p3-batch-a/）。
- host 形态分流：`update [--host local|work-runner|imac]`，清单复用 infra-watch 三机
  常量；fleet.toml `[update]` 配置段未落（内置清单够用，如实登记不写假配置——对账令）。
  - 2026-12-01 SELFUPDATE-001b 补齐：fleet.toml 可写 `[update] hosts = ["local", …]`
    覆盖 `update --all` 的船序（缺段/空表都回落内置三机，生产 fleet.toml 不必改）；
    分流不再在 main 里硬编码 `"imac"`——`shape_for(host, cfg)`：`local`→本机，
    配置里该主机 `os == "windows"`→windows 路径，无配置行的遗留名 `imac`→windows，
    其余→linux。`fleetd update --all [--restart]` 逐台跑（活面 guard 一次），每台一行
    `update on <h>: pushed …, remote … -> …` 或 `update on <h>: failed: …`，有失败退出非零；
    `auto_tick` 仍只管 local（证据 docs/evidence/p3-batch-b/）。
    - 同次实弹抓出三坑并修：① `--all` 的 local 步重建了 CLI 自身正在跑的二进制，`/proc/self/exe` 带
      ` (deleted)` 标记，linux 船 scp 该路径失败 → `built_binary()` 经 `on_disk_path` 去标记（6f64263）；
      ② windows 回读 `& fleetd.exe.bak`：PowerShell 调用运算符拒跑 PATHEXT 之外的扩展名（`.bak`=文档），
      每次 `bak ?` → 两个探针改走 `Start-Process`+10s 有界等待（6f64263）；③ `crates/scheduler/build.rs` 监听
      相对自身 crate 的 `.git/HEAD`（不存在=cargo 视为永远脏）→ 每次 release 构建全量重编 scheduler+bin
      26s/3min CPU，改监听 `../../.git/{HEAD,refs/heads}` 后二次构建 0.2s 空转（936e921）。
    - `pushed` 标签改读真身（8a48f9d）：linux 船读被 scp 的文件 `--version`（不再是 CLI 自身 build hash——`--all`
      的 local 步刚把它换掉），windows 船读最新 `fleetd-windows-msvc` 工件的 `head_sha`（artifacts API；origin
      tip 只作兜底，工件可以落后 origin 而 CI 还在跑）。
- 凭据走本机 ssh config（VAULT-001 交付后接 cred_ref，spec 原文如此安排）。

真机实录（2026-11-28 验收，四陷阱全在远端 Linux 分发面）：
1. sftp 妖行为两条：绝对路径 `host:/home/...` 目标 exit 0 但文件不落（work-runner 实测）；
   尾斜杠目录目标 `host:.fleetd/lib/` 同样 exit 0 空落——**显式文件名+home 相对路径是唯一
   可靠形态**。链条里 `A && B; C` 的分号吞失败（--version rc=127 后 pkill 照跑、pgrep rc=0
   让 ssh 整体 exit 0）——必须 set -e。
2. libpython 动态链：pyhost 让二进制 DT_NEEDED libpython3.14.so.1.0， ships 无系统
   python3.14 即 rc=127；老进程靠旧 inode+旧环境续命极具迷惑性（pgrep 活≠二进制可跑）。
   修法=库随分发+启动注入 `LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib`。
3. 嵌入 Python 无 stdlib：imac 同款崩在 work-runner 复现（`No module named 'encodings'`
   → Py_Initialize abort）。补齐 pyhost unix 侧 configure_bundled_runtime（exe 旁
   `runtime/lib/python3.x/` 探测→PYTHONHOME/PYTHONPATH，与 Windows 惯例对齐，缺 bundle
   不影响系统 python 主机），update 分发 stdlib tar 流成套。
4. serve 行为漂移：旧版 `serve --port 3790` 即 TCP 面，新版默认 UDS+`--http` 显式——
   update 重启段必须显式 `--http`，否则远端"更新成功"但感知面反而变哑。

验收结果：本机 check→update→--version 对齐→serve 200 通过；work-runner 自动链
b442b6f→b442b6f restarted、进程活+http 200+版本对齐 通过；rollback 实测 ge4ea612 还原
（Text file busy 教训：运行中 exe 只能 rename 不能 copy）→ serve 200 → 再 update 前进 通过；
events 落 update_applied×4+update_rollback 通过。imac 面=artifact 门控：main 新增
windows.yml（msvc fleetd.exe+tray.exe artifact），`update --host imac` 拉
`fleetd-windows-msvc` 分发，无 artifact 明确报错不半升级——imac 实测待 CI 首绿（外部条件）。

## 2026-11-29 增补（D10 selfupdate）

`selfupdate status` 全舰队版本对账面、`serve` 内 6h `auto_tick`
（check→busy 延期→update_local，失败 rollback）、windows.yml schedule
每日发布 `nightly-YYYYMMDD` prerelease 双 exe，均已落地。
版本恒为 0.1.0+g<hash>，无 preemptive bump。

## 2026-12-01 增补（IROH-HB-PERIODIC）

serve 周期 liveness hb（spoke→hub）落地，设计见 docs/design/iroh-transport.md §9，证据 docs/evidence/iroh-hb-periodic/。
- 方向=船→旗舰：旗舰 HTTP 口固定、可被船发现；船 UDP 口随机且无 TCP 面，旗舰找不着船，只收不发。
- liveness hb（`HbEnvelope.liveness=true`，serde default）只刷 pinned 行 `last_seen_at`、**不写 events 行**；
  旧旗舰忽略未知字段照旧 ingest 内层（seat=host）——线上兼容。
- `GET /v1/iroh` 每拍重新发现（旗舰 UDP 口每次重启随机）；船只 dial 本地已 pinned 的 id，不对未钉对端说话。
- agent_seen = events 600s 内 OR pinned 行 last_seen_at 600s 内；`endpoint_pin` 不再把 last_seen_at 写成钉定时刻
  （钉定≠目击，否则每次旗舰重启 apply_pins 后全员假 seen 600s）。
- 配置 env only：`FLEETD_FLAGSHIP_URL` / `FLEETD_SELF_HOST` / `FLEETD_IROH_HB_SECS`（默认 120，下限 15）；down 态 15s 重试。
- 顺带登记后续单 CONFIG-URL-001（用户 12-01 指出）：tray `DEFAULT_FLAGSHIP` 写死局域网 IP、端口 3790 散落
  presence/infra/selfupdate/service 固定参数——收口到一个默认常量 + 同一个 `FLEETD_FLAGSHIP_URL`。

## 2026-12-01 增补（CONFIG-URL-001）

用户令「为啥把这些 url 都写死在代码啊？」——舰队地址/端口退出源码，证据 docs/evidence/config-url-001/。
- 端口只命名一次：`fleetd_core::config::DEFAULT_PORT`（3790）+ `parse_bind("host:port")` 纯函数（原 main.rs 闭包迁入）。
  serve 默认口、`run_serve_from_service` 固定参数、selfupdate 裸拉脚本模板、infra 自探测全部读它。
- tray 零依赖是设计（core 带 iroh/tokio/rusqlite，Windows tray 不背），所以手抄一份 `DEFAULT_PORT`，
  bin 测试用 `include_str!` 钉两者相等（编译期、不依赖 cwd），并钉 `DEFAULT_FLAGSHIP` 不得复活。
- tray 旗舰地址解析链：`FLEETD_FLAGSHIP_URL`（与船侧 liveness 同名同义）→ `%USERPROFILE%\.fleetd\dashboard.conf`
  `flagship=` → 默认本机 `http://127.0.0.1:3790`。架构默认部署 = 旗舰就是本机，loopback 是诚实的默认；
  船上的 tray 在 dashboard.conf 或 env 里说明——机器配置该在机器上，不在源码里。
- infra 自探测读 `[serve] bind` 的口；限制如实记：`fleetd infra-check` 是独立进程，看不见 serve 命令行的 `--port`。
- 测试里的真机 IP 全换 RFC 5737 文档地址；agent 首跑提示改 `<flagship>:<port>`。
- 不做：serve bind 默认 `127.0.0.1` 不动（loopback 不是舰队地址）；不加 `FLEETD_PORT` 之类新 env；不改 dashboard.conf 格式。

## 2026-12-02 增补（VAULT-001 凭据切面）

切口 `core::cred::SecretProvider`（纯类型），后端 `crates/vault`（persona Connect API / 船侧文件库），
`vault::from_env()` 按 `FLEETD_CRED_BACKEND` 选；`fleetd cred check|resolve`，`[update] token_ref` 在 CLI update 面解出后
`set_var("GITHUB_TOKEN")` 给 gh 子进程——scheduler 零改动。设计与已代决项见 docs/vault-design.md「已落地」节，
证据 docs/evidence/vault-001-cred-seam/。

## 2026-12-02 增补（GATE-002 自动化检查席）

GATE-001 边界里的「下一单」：review 态的单由检查席自动跑。落地件 `scheduler::review_check` + CLI `fleetd review auto [<id>]`
（fleetd job 定时跑；MCP 面不加，审查方照旧 `fleet_review_decide`）：
- 触发面是 opt-in：任务书声明 `verify: <shell 命令>`（可多条，文件序全跑）才算「检查席的单」；无声明的单每拍跳过，
  仍靠人工/LLM 审查（GATE-003 积压照旧）。`screenshot: <path>` 只验存在+非空+图片签名，内容不判。
- 跑法：`workspaces/<seat>` 的共享克隆在 scratch 目录检出 `head_at_finish`（hex 校验后才用），命令在该检出里跑，
  `FLEETD_DB` 指向 scratch 账本、`FLEETD_CHECK_DIR` 指向 scratch 根（测试跑不到生产账本）；每条帽 600s / 总帽 1800s
  （`FLEETD_CHECK_CMD_SECS` / `FLEETD_CHECK_TOTAL_SECS`）。先核「done = commit+push」：head 含于 origin 默认分支的
  tracking ref 才算，无 tracking ref 就真 fetch（`FLEETD_CHECK_OFFLINE=1` 关网）。
- 判定：全绿 → `review_pass`（证据 = `~/.fleetd/checks/<id>.log`）+ 事件 `review_auto_passed`；任一红 / 截图缺 /
  未推 / head 不合法 → `review_fail` 打回（原因带失败命令与日志路径，走 GATE-001 的 reject_count 与升级链）；
  user-verify / 无 `verify:` / 无任务文本 / 无本地检出 → skipped 不动；检查器自身错（clone/checkout 失败、远端不可达、
  spawn 错）→ deferred 原地等下一拍。同拍跨进程锁 `~/.fleetd/checks/.lock`（内容记 pid+时间，过期接管）。
- 任务书文本取 `git show <baseline>:<path>`（席位派单后改写自己的 verify 段不算数），行内 tag 取 tag 本身；
  `tag_is_inline` 认 `verify:` 声明，verify-only 的 tag 不再被当成文件路径。
- 验收：18 项单测链（temp 裸 origin + 工作区克隆 + 内存账本）+ scratch 账本实弹链 `fleetd dispatch` → 席位 commit/push →
  stop 事件 → review → 真 fleetd job 跑 `review auto` → done（红单同链打回），证据 docs/evidence/gate-002-auto-check/。

已代决：
- 自动化的范围止于「声明的命令绿 + 截图在」：不读截图内容、不跑 LLM 审查（那仍是人工/编排方的面）。
- `user-verify` 永不自动过（硬门留给用户）；`self-check` 不经 review，本就无关。
- 检查器是 CLI 面 + fleetd job，不塞进 serve 进程：长命令有总帽，serve tick 不能被它拖住，独立进程失败不影响调度面。
- 生产 `review-auto` job（`*/10 * * * *`）待旗舰更新到含本提交的构建后再注册：本树 v13、生产账本 v14，v13 二进制开不了
  生产账本；实弹链用 scratch 账本 + 真 fleetd job 过。TASKWATCH-001（声明测试命令自动跑探针）由本单覆盖：探针跑在
  review 态而不是 Completed 之前，红即打回，比原口径多留一条 review 记录。


## 2026-12-02 增补（DISPATCH-SPAWN-001 启动失败不回写台账）

2026-12-02 03:57 实测：local 派单 `bash -c "cd … && nohup claude … &"`，claude 不在 PATH 时 127 发生在后台子 shell，前台退 0，
`tasks` 照记 dispatched；machine 路线 `HeadlessExecutor::deliver_blocking` 同款命令、mailbox 照报 Delivered。
落地件 `core::launch`（新）：`locate`（PATH → `~/.local/bin` 兜底）、`task_text`（= 原来的 `"$(cat file)"`）、`spawn_detached`
（调用方直接 spawn，自有进程组，无 shell）、`start`（2 s 宽限窗内死亡 = Err 带日志尾；活过窗口 = pid + 收尸线程）、
`remote_launch_cmd`（unix 船：查 binary 与守卫在前台，只有 nohup 后台）。`dispatch_legacy` local 分支与 `deliver_blocking` local/远端 unix
分支都改走它；失败在 `INSERT INTO tasks` 之前就出函数（machine 路线是 `JobState::Failed` → `dispatch_via_machines` 写行前 bail）。
Windows PS1 launcher 分支不动（`Get-Command claude.exe -ErrorAction Stop` 本就在前台查）。证据 docs/evidence/dispatch-spawn-001/
（生产二进制复现 + 本树五格实弹矩阵 + 13 项单测）。

已代决：
- 失败不写行，而不是回写 `failed`：`tasks` 行的语义是「有 agent 在跑」；失败时没有进程，留 failed 行只会让容量视图和 stop 归类
  多出一张幽灵在飞单。错误走 stderr + 非零退出码。
- 宽限窗 2 s、兜底只认 `~/.local/bin`：覆盖「缺 binary / 起来即死」两类；要更久才失败的启动归 Stop hook / GATE-001。PATH 命中时
  行为与原先一致（`claude` 在时代码路径只多一行 `LAUNCH`）。
- `fleetd dispatch-file --headless`（`scheduler::headless` 流式通道）仍走 `setsid nohup`，本单不改：登记 todo DISPATCH-SPAWN-002（见下一节）。
  legacy 路线 `tasks` 行仍写 `~/.fleetd/fleetd.db` 的分裂脑（CONFIG-PATH-MIGRATE 的「行在哪就还读哪」口径 vs 其余面读 ledger.db；
  兄弟席 8a1bb15 只统一了 machine 路线；`--headless` 的 `dispatches` 行一直在 ledger.db）：登记 todo DISPATCH-LEDGER-001，
  牵涉 hermes 侧脚本仍可能写旧文件，待拍板。

## 2026-12-02 增补（DISPATCH-SPAWN-002 `--headless` 通道启动失败不回写台账）

`fleetd dispatch-file --headless`（`scheduler::headless`）的 local 启动也是 `bash -c "… setsid nohup claude … &"`：claude 不在 PATH 时
生产二进制（0.1.0+g8a1bb15）在 scratch HOME 下实测 rc=0、打印 `DELIVERED`、`dispatches` 落一行 `headless-claude` state=active，
run 目录里 `session-id` 为空、`stderr.log` 首行 `nohup: failed to run command 'claude'`——比 legacy 路线更糟，连 `NO-INIT` 都没报
（旧 `confirm_start` 对 claude 只看文件存在，重定向已经把空文件建出来了）。
落地件：`headless.rs` 的三种 agent 合同收成 `HeadlessSpec` 表（argv、stdout 文件、起/败/成标记），`launch_cmd` 只拼远端命令
（unix 船：`command -v` + `~/.local/bin` 兜底 + `exit 127` 守卫在前台，只有 nohup 那段后台）；`launch()` local 分支先
`core::launch::locate` 再建目录，`start_split` 把 stdout 写进流文件（claude = `session-id`）、stderr 单独 `stderr.log`，
宽限窗内死亡 = Err 引用 stderr 尾；远端分支检查 ssh 退出码（非零带 stderr 报错）。`confirm_start` 对 claude 改为
「session-id 非空」。`core::launch` 新增 `spawn_detached_split`/`start_split`/`tail_split`。
证据 docs/evidence/dispatch-spawn-002/（生产二进制复现 + 本树三格实弹 + 12 项 headless / 13 项 launch 单测）。

已代决：
- 启动失败（缺 binary / 宽限窗内死亡 / 远端 127）在 `record_dispatch` 之前出函数：不写 `dispatches` 行，stderr 报错 + 非零退出码，
  与 DISPATCH-SPAWN-001 同口径。run 目录保留（task.md + 空 session-id + stderr.log）供事后查。
- 活过宽限窗但 60 s 轮询没等到启动标记（`NO-INIT`）仍记行：进程确实在跑，`fleetd watch` 接得上；这种慢启动没在生产见过，不为它加第二个宽限窗。
- 真 `claude --bg --permission-mode bypassPermissions` 在全新 CLAUDE_CONFIG_DIR 下会立刻退出 1（要先交互接受一次免责声明），
  现在被如实报成启动失败（stderr 尾带那句提示）——这是 claude `--bg` 的既有限制，不是本单引入；真 `--bg` 跑通需要一次性人工
  `claude --dangerously-skip-permissions`，登记为已知限制。HEADLESS 行的 `stream:` 路径改为按 agent 打印真实文件名。
- `crates/agent/src/agent_loop.rs:185` 船侧 agent 自己拉 claude 的同款 `setsid nohup … &` + `echo launched` 模板不在本单范围
  （它是 agent 运行时的会话拉起，不是派单；同款「后台 127 前台 0」），登记 todo AGENT-LOOP-SPAWN-001。远端 unix 变体
  （`remote_launch_cmd`）仍只有单测，旗舰更新到含 455ad41 的构建后在真船（imac/work-runner）实弹一次（todo 保留）。

## 2026-12-02 增补（AGENT-LOOP-SPAWN-001 船侧 agent 拉起失败回报）

`fleetd agent`（船侧心跳环）领到 pull 任务后用 `bash -c "cd … && { setsid nohup claude --bg … & } && echo launched"` 拉起 claude，
与 DISPATCH-SPAWN-001 同款：claude 不在船上 PATH 时 127 在后台子 shell，agent 日志照写 `launched in …`；而旗舰在**取件时**就把
task 置 `dispatched`（`relay::forward::pending_pull`），没有任何回执路径——那行永远停在 `dispatched`，下一拍还会把队列里的下一张
也取走（生产二进制 g8a1bb15 在 scratch 旗舰下实测：无 claude 的船 → `launched in` + `dispatched` + stderr.log 首行 nohup 127）。
落地件：船侧 `launch_pull` 改走 `core::launch::start_split`（任务书写进 `~/.fleetd/agent-runs/<id>/task.md`，stdout → `session-id`，
stderr → `stderr.log`，2 s 宽限窗），失败不出 `launched` 行；心跳体加 `ready`（每拍 `locate("claude")`，找不到 = false）与
`launch_failed{id,error}`（失败后每拍重发，直到有一拍得到回应）；旗舰 `relay::heartbeat` 收到 `launch_failed` 就把仍停在 `dispatched`
的那行置 `failed` 并记 `agent.launch.failed` 事件（JSON 带 id 与错误尾），`ready=false` 时不发单。relay crate 加 `store` 依赖（记事件）。
证据 docs/evidence/agent-loop-spawn-001/（生产 agent 复现 + scratch 旗舰三格实弹 + 7 项 agent / 2 项 relay 单测）。

已代决：
- 船拉不起来 → 旗舰置 `failed`（终态，带原因事件），不是回队 `pending-pull`：回去会在下一拍再被取走再失败，空转；要重派用 `relay queue`。
- `ready=false` 扣单：缺 binary 是船级故障，不该把队列一张张烧成 failed；binary 回来后下一拍自动恢复取件。老 agent 不带 `ready`
  字段按 true 处理（兼容）。旧旗舰配新 agent 时若仍把单发给缺 binary 的船，agent 把它当 `launch_failed` 回报而不是留幽灵行。
- 只覆盖「拉不起来」；拉起后进程死掉/船失联的单仍停在 `dispatched`（无租约/超时回收），登记 architecture.md 已知缺口。
- 实弹用 scratch 旗舰（`serve --http --port 3799 --no-agent`，scratch HOME/FLEETD_DB/UDS/pid 锁）+ scratch 船 HOME，不碰生产 serve 与账本；
  真 `claude --bg` 的免责声明限制同 DISPATCH-SPAWN-002，正向格用假 agent。

