# fleet 最终形态:对标 WorkBuddy 的差距与路线(2026-12-04)

用户问:「最终形态是不是类似 WorkBuddy?」——结论:**核心骨架已同构,差距在三个面**。

## WorkBuddy 是什么(腾讯,已核实官网)
桌面 AI 工作代理:一句话派活→自动规划执行→结果回流。关键功能:
- **Assistant 远程控制**:手机 IM(微信/企业微信/钉钉/Slack/Telegram/Discord)远程指挥电脑上的代理,多平台同一会话上下文连续
- **任务管理 + 会话视图 + 结果回流**到聊天窗口
- **Connector / Skills / Automation / 本地 AI 工作台(Taskbar)**
- 前提:电脑必须开机且挂着 WorkBuddy(=单机单代理)

## fleet 已同构的部分(不虚)
| WorkBuddy | fleet 现状 |
|---|---|
| IM 远程指挥单代理 | Hermes 微信通道已通(本会话即证据),自然语言派单 `fleetd dispatch` |
| 桌面代理执行 | 9 席位(claude CLI)+ 多机(work-runner/openclaw/imac/cuihaitao) |
| 任务管理 | queue 面板 + ledger 台账 + todo.md 每仓账本(324 actionable) |
| 结果回流聊天 | 席位完成后事件进 ledger,可查可报 |
| 多平台接入 | 已接微信;wecom 也在 |

## 三个真差距(按优先级)
1. **推送回流断链(最痛)**:席位完成→用户手机无感,要靠用户来问。WorkBuddy 是「执行完结果推到手机」。
   落法:ledger 事件 → 微信渠道推送(卡死/完成/CI 红 三类先推)。FLEET-MOBILE-001 二期已含。
2. **单代理 vs 舰队呈现**:WorkBuddy 给用户「一个助理」的心智,fleet 是「一堆席位」的心智。
   用户不该知道 seat 名——对用户暴露的应该是「助理」一句话派活+汇总回话,席位是内部实现。
   落法:dispatch 自然语言面已有,补「结果汇总回话」面。
3. **移动端只读**:现在手机看板=浏览器只读。WorkBuddy 手机端能直接批任务/看会话过程。
   落法:FLEET-MOBILE-001 二期(attach 手机适配+轻交互)。

## 结论
fleet 的最终形态 ≈ **WorkBuddy 的产品体验 + 舰队级的执行后端**:对用户一个助理(微信),
背后是多机席位舰队。差的是「主动推送回流」和「助理化呈现」,不是架构。
