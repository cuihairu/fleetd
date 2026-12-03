# fleetd 架构决策登记表（DECISIONS）

> 单一真源。每条定案有编号与状态；实现必须引用决策编号；改设计=更新条目并说明原因。
> 遇到定案在实现环境不可行 → 显式上报裁决，禁止就地换方案（2026-11-29 用户令）。

## D-1 通信面：unix socket 默认，--http 显式（有效，2026-11-27 定）

通道规则：

实现约定：

- 本机进程间通信（tray/dashboard/CLI→serve）默认走 `~/.fleetd/flagship.sock`（AF_UNIX）
- HTTP TCP server 在显式 `--http` 或配置 `[serve] bind` 时启动（14d948b：bind 配置=显式意图，两种入口等价）；两者皆无则不监听 TCP
- Windows 对应物：本机 AF_UNIX `flagship.sock`（TRAY-002 回正，见下）与 named pipe `\\.\pipe\flagship`（machines CLI 面）并存
- 守卫：测试断言"无 --http 且无 bind 时 3790 不监听"
- 历史：TRAY-001 曾违背 D-1 改 loopback TCP（理由=windows uds 编不过），
  当时应上报"uds nightly-only，提案 named pipe"。

- **TRAY-002 已回正**：tray 数据面全走 AF_UNIX（Windows raw WinSock，
  路径 `%PROGRAMDATA%\fleetd\flagship.sock`），D-1 现有效。本机 serve 常驻
  单元仍显式带 `--http`（D9 决策，供 fleet-watch/curl 使用）。

## D-2 tray 面板：socket 数据原生直绘，禁浏览器（有效，2026-11-27 定）
- 托盘菜单/tooltip 数据从 socket 拉；菜单"打开面板"= 原生窗口直绘 summary
- 不弹浏览器、不出现 URL/端口概念
- **被 TRAY-001 违背**（open_panel = cmd start http://…）
- **TRAY-MENU-DEDUP（2026-12-01 用户令「tray 右键展示的面板有重复」）**：菜单收敛为
  状态行 | — | `打开看板`（浏览器开旗舰地址，env > dashboard.conf > loopback）| — | `退出 fleetd`；
  原生面板从菜单退役为隐藏路径（代码与 WM_COMMAND 101 臂保留，加一行即回滚）；
  「本机/全局看板」两项合一。结构由 `crates/tray/src/menu.rs` 纯函数钉死并有单测。

## D-3 对抗检查闸：过闸才算 done（有效，GATE-001）
- 派单完成必须 review pass + evidence；状态机在 dispatches 表

## D-4 任务队列：submit 即持久，满载排队不失败（有效，QUEUE-001）
- 排他 claim（原子条件 UPDATE）；done 仅认领者+过 D-3 才能标
- 回收两层取先，宣告只报不收（QUEUE-DOC-DRIFT-001 核定）：席位 ETA 规则=镜像行心跳断
  2×eta（每行自身 eta，下限 60s；默认 1800s→1h；短 eta 更紧）；全局兜底=claim 心跳断
  45min（RECLAIM_TIMEOUT_SECS，无镜像行也兜住）；watchdog 心跳断 5min（HEARTBEAT_STALE_SECS）
  只宣告席位死，不回收
- 回队 attempt+1；≥3 → 死信
- **补充（2026-11-29 用户令）**：每个任务自动注册定时进度检查
  （TASKWATCH-001，check-task-<id> cron，心跳/进展/验收三查）

## D-5 派单纪律：一切走 queue submit（有效，2026-11-29 用户令）
- 禁止 seat send 手发绕过心跳/回收/续派；serve queue_tick 自动消费

## D-6 远程操作：一切走 fleetd host 命令面（有效，2026-11-29 用户令）
- run/ps1/shot/put/get/log；agent 禁手搓 shell/ps1/scp/ssh

## D-7 完成判据三铁律（有效，2026-11-28 用户令）
- 报完成前必实测最终效果；一张截图=完整问题清单；状态变更先写核查清单

## D-8 产品交付优先于基建（有效，2026-11-29 教训）
- 用户点名要看的产物（如 ikunism 效果）不得被基建任务挤压；
  优先级冲突时显式上报，不自行排序

## D-9 编码规范（有效）
- 注释英文；commit 英文；官方 SDK 优先（禁手搓协议帧）；f-string；派单自动携带规范

## D-10 大文件红线（有效，2026-11-26 用户令）
- 单文件 >2000 行须按职责拆分；>4000 行禁新增

## D-11 统一任务队列四源与持久化（SRCQUEUE-001，有效 2026-11-30）
- 一切排队走 task_queue；四源：user(CLI 默认 pri 1)/todo(pri 3, 派发时复核失效行落 skipped)/ci(主干红 2 分支红 3, 每仓 10 分钟限 1 条)/security(confirmed pri 0 不可抢占, suspected pri 2 带备注, 未知字段整单拒绝)
- 去重：同 dedup_key 且 queued/claimed/delivered/review 在途 → 返回已有 id（review 也占
  key：复审期重源进场会造重复工作，丢 review 由 REVIEW-STALE 24h 重驱不放大重源）；
  终态 done/failed/dead/skipped 释放 key
- 老化：每等 2h 有效优先级升半级(floor 语义, 只影响排序不减到负)，饿单最终插队
- 正文内联 task_brief 列，submit 即写，dispatch 读库不读外部文件(外部文件仅来源备注)；NULL 回退读文件兼容存量
- 双层持久化：每 300 秒或累计 50 次已提交的队列行变更发布全表快照，SQLite 计数跨进程和重启保留，快照通过临时文件原子发布并记录来源账本。默认账本仍用 `~/.fleetd/queue-snapshot.db`，其他账本用各自的 `<账本文件名>.queue-snapshot.db`。
- serve 启动读队列表以检测损坏。浅层恢复在一个事务中重建队列表和索引并回填数据，深层恢复保留损坏账本和随附文件，再发布预建的完整账本。快照缺失、不可用或来源不匹配时，启动报错并保留原账本。旧版默认快照没有来源标记，正常启动后由新快照替换。若仅剩旧快照可用于恢复，确认其确属默认账本后，可设置 `FLEETD_TRUST_LEGACY_QUEUE_SNAPSHOT=1` 运行一次恢复。
- 归档：终态写 completed_at(INTEGER epoch, 与 created_at 家族一致)；archive job 每 1h 迁超 24h 终态行入 task_archive(事务内)；queue list 默认活跃 --archive 翻归档，stats 按 repo×source×日 汇总两表合计

## D-12 机器资源水位闸 LOADGUARD-001（有效 2026-11-30）
- 派单闸看真实水位：disk≥90% FROZEN 全停 / mem≥85% 或 cpu≥95% PAUSED 停派 / cpu≥85% 持续 5min SLOW 槽位减半；全部只拦新派单，在跑任务不杀
- 滞回：进闸后所有指标 <75% 持续 10min 才回 OPEN，防抖；样本超 5min 视为 unknown，unknown 不拦只记 warn（采样挂了不冻结全舰队）
- 阈值进 fleet.toml [loadguard] 段（缺省=规格值）；决策纯函数在 fleetd-core::loadgate（单测≥10 例）；ntfy 只在 disk≥95 / mem≥92 告警档，且每次越档只推一条
- 采样：Linux 读 /proc/stat×2 + meminfo + df（纯 std）；Windows PowerShell 走文件通道；远程复用同采样器走 ssh；serve 60s 本机 / 300s 远程，load-sample cron 兜底
- mem≥92 额外对 interactive 席发 Esc 暂停信号（tmux 会话名=席位名），headless 不动只记录；恢复不自动注入消息（防盲打会话），由编排方重派
- 事件链复用 infra watch 哲学：load_slow/load_frozen/load_recovered 仅在翻转时落 events；状态与样本存 load_samples（原始 24h + 小时聚合 7d）

## D-13 Web 看板五区块 DASHBOARD-002（有效 2026-11-30）
- dashboard.html 单文件无构建链（零新依赖），serve `GET /` 直接出页（include_str! 嵌入）
- 五区块：机器在线矩阵（resources+水位门 chip 合并，数据源并集）/ 任务队列管道（计数 chips+在途表）/ 席位实时态 / 仓库×来源×日批次进度 / 异常区（死信 failed|skipped + infra_down|load_frozen|pane_died|review_failed 事件流）；DASHBOARD-001 的派单与事件尾流两区块保留
- 新只读端点：GET /v1/queue（counts+active+dead+summary）、GET /v1/load（每主机最新样本+gate 词）；与既有读面同一 open 读策略，写面仍 loopback 门控
- 30s 轮询（REFRESH_MS=30000），页头显示数据时间；Promise.allSettled 单端点挂不糊全板；HTML 全 esc() 转义
- 视口两档：>640px 全列；≤640px 机器行塌缩（隐藏 fact 列）、席位格变窄、表格横向滚动

## D-14 Job 载荷三件套 JOB-PAYLOAD（有效 2026-11-30）
- Job 三件套定型 core/job.rs：TaskPayload(path/text/acceptance/baseline) + EnvSpec(runtime: Tmux|Container{image}|Vm{profile}|Native + repo + tools + host_constraints) + DataSpec(inputs/outputs/volumes/cred_refs)
- 声明块在任务书头：env-repo/env-runtime/env-tools/env-host/data-input/data-output/data-volume/cred/baseline；语法沿用 acceptance: 的宽容口径（列表符/全角冒号/反引号），多值行累加
- 派单前置闸在 dispatch() 入口（queue tick 与 dispatch-file 都过这里）：拒绝一次列出全部缺口（不是第一个），拒绝发生在任何席位被触碰之前
- data.outputs × runtime 一致性：container/vm 任务声明产物但无 data-volume=拒绝（产物会随容器蒸发）；tmux/native 豁免（产物落 workspace checkout）
- tools 校验器按 runtime 分派：container/vm 要求 name@version 钉版（镜像/快照预装必须可复现），tmux/native 裸名即可（活体探测归 SCM-ENV-001）
- cred 只存引用并校验引用形状（短 key、无 ://、无空白）；值形状的字符串拒绝；真值检测归 VAULT-001
- 旧任务书兼容：零三件套声明=Tmux+全放行+repo 从派单 repo 名猜（github.com/cuihairu/<repo>@main），acceptance 照旧解析——存量任务书与队列 inline brief 全部原语义流动
- 落账：dispatches 表 v9 加 env_spec/data_spec JSON 列（守卫式 ALTER）；声明书存解析结果、旧书存 NULL、坏声明存 invalid: 拒绝文（台账留 why）
- runtime 字 unknown 词=错误不降级（误声明 runtime 不得静默滑进跑不动的 tmux 席位）
