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

## D-3 对抗检查闸：过闸才算 done（有效，GATE-001）
- 派单完成必须 review pass + evidence；状态机在 dispatches 表

## D-4 任务队列：submit 即持久，满载排队不失败（有效，QUEUE-001）
- 排他 claim（原子条件 UPDATE）；done 仅认领者+过 D-3 才能标
- heartbeat 断 5min → 回队 attempt+1；≥3 → 死信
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
