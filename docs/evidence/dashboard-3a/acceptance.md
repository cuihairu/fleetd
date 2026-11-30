# DASH-3a acceptance — 2026-11-30

看板双模式 + 单机下钻 + 手机精简版。按用户 11-30 变更令改用
Vite+React 构建期工具链：静态产物（单 HTML，JS/CSS 全内联）由
`include_str!` 嵌入 serve，运行时仍单二进制、零新依赖。

## 1. 截图（scratch HOME=/tmp/dash3a-live, serve 127.0.0.1:3802）

| 场景 | 证据 |
| --- | --- |
| 桌面 1280px 任务模式 | `desktop-tasks.png`：顶部机器资源矩阵（CPU/MEM/DISK 条 + gate 徽章 + 采样时效），下接任务管道（repo/状态/来源过滤器）+席位区 |
| 桌面 1280px 机器模式单机下钻 | `desktop-host.png`：`?view=host&host=local` 直达，`/v1/host/local` 的水位/席位/在跑任务 |
| 手机 375px 精简版 | `phone-host.png`：无 URL 参数默认落机器模式，单列大按钮、资源卡可点击进入下钻 |

截图用 Playwright headless Chromium 实拍（不是示意图）；页面标题/tab 数由
脚本断言，截图文件非空（33/37/17 KB）。

## 2. `/v1/host/<name>` 与 CLI 交叉抽查 3 项

同一次采样周期（scratch ledger）内：

| 字段 | `/v1/load` host=local | `/v1/host/local` load | `fleetd load` CLI |
| --- | --- | --- | --- |
| cpu_pct | 12.0 | 12.0 | 12.5（稍后采样） |
| mem_pct | 24.87203339391361 | 24.87203339391361 | 24.6（稍后采样） |
| disk_pct | 66.0 | 66.0 | 66.0 |
| gate | open | open | OPEN |

三项水位与 gate 全一致（CLI 数值微差来自后续 60s 采样轮次，非口径分歧）。
端点还聚合 machine pool（os/slots/running/procs/tags）、资源 caps/tools/
devices、席位 presence、该机在跑/排队任务；全部只读，无新探针、无凭据。
路径名白名单 `[A-Za-z0-9_.-]+`，非法名 400。

## 3. URL 参数直达

Playwright DOM 实弹（tab 高亮 + 首面板标题）：

```
/?view=tasks            -> tab=tasks    first-panel=MACHINE RESOURCES
/?view=host&host=local  -> tab=machines first-panel=LOCAL OPEN
/                       -> tab=tasks (桌面), tab=machines (375px 手机)
```

tray 的两项菜单（TRAY-001）可直接复用这两个 URL。

## 4. 数据时效与降级

- 机器卡的 `age_secs > 600` 标灰并显示 "data stale"，不显示假实时值。
- 采样缺失时 card 显示 "no sample"/gate "unknown"，下钻页不崩溃。
- 全局看板五区数据全部来自现成端点：`/v1/load` `/v1/machines`
  `/v1/queue` `/v1/fleet/summary` `/v1/status`（本单没给看板新增写面）。

## 5. 构建与纪律

- `dashboard/` 是构建期工程：`npm run build` → `dist/index.html`（234 KB，
  JS/CSS 全内联）→ 复制到 `crates/scheduler/src/dashboard.html` 由
  `include_str!` 嵌入。Rust 构建不需要 Node，运行时零新依赖。
- 前端代码 `src/App.jsx` 198 行、`app.css` 92 行，均远低于单文件 2000 行
  红线；嵌入产物是构建生成物（单行 JS 压缩体，行数不构成源码红线）。
- 前端不接收/显示任何 token 或凭据；只读 GET 面。
- 全量测试 + commit 见 git log（提交号在收口记录）。
