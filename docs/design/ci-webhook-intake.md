# CI 事件实时接入设计（fleet 设计文档）

## 背景（2026-11-30 判例）

kode nightly run 46259752191（11-29 19:57）六平台打包红，一夜无人处理。根因链：
1. CI 巡检是**轮询+报告腿**（cron 每天 03:30/10:30 两班），夜里失败要等下一班
2. `fleetd queue sync-ci` 已实现（CI 红→自动入队，priority 2，dedup repo|ci|sha|job，10 分钟限流）但**无任何定时调用者**——建好没接线
3. 席位 Stop hook 只对 todo 源做了"完成→取下一单"，CI 源没接消费端
4. dispatch CLI 正卡 schema v8 迁移，队列有单发不出

用户裁定：任务队列是正解——CI 事件直接插入队列，claude 席位完成任务后在 hook 里查队列取下一单。

## 目标架构

```
GitHub webhook (workflow_run completed)
   │  HMAC-SHA256 验签
   ▼
fleet serve HTTP 端点 POST /v1/hooks/github
   │  conclusion=failure && (headSha==本地HEAD 或允许任意sha)
   ▼
复用 sources::sync_ci 入队逻辑（source='ci', kind='ci-fail', priority 2）
   │
   ▼
席位 Stop hook / queue_tick → 拉下一单 → dispatch 到空闲席
   │
   ▼
修复 → push → 新 run 绿 → webhook completed(success) 可选标记消警
```

## 选型结论（2026-11-30 调研）

- **octocrab**（Rust GitHub API 客户端）：含 webhook 事件模型 + WebhookVerifier（HMAC-SHA256）+ actions 模块反查 run 详情。推荐：fleet 已 Rust，一库三用。
  - 注意：webhook 支持标 beta，workflow_run 部分字段是 serde_json::Value——够用（只读 conclusion/head_sha/repository）。
- octoevents：轻量收件边缘库，wasm-safe；payload 深模型需开 octocrab feature。不单独引入。
- **自建 runner：明确不做**。GitHub runner 协议私有，官方 ARC 是 Go/K8s 生态；Rust 无成熟 runner。我们的需求是"监控+自动派单"，不是"替代 GitHub 跑 job"。红线：不碰 runner 自研。

## 实施清单

### WEBHOOK-001（本任务）
1. 依赖：octocrab（workspace 已有 HTTP 栈 axum/小 HTTP；按 fleet 惯例最小 feature 集启用）
2. serve 加 `POST /v1/hooks/github`：读 X-HitHub-Signature-256 验签（secret 从环境/配置注入，不入库不打印）→ 解析 workflow_run 事件 → conclusion=failure 且 repo 在 workspaces 名单 → 组装入队（复用 sync_ci 的 dedup+限流逻辑，抽取公共函数避免复制）
3. webhook 也可触发 `workflow_run=completed(success)` 的消警（可选：把该 repo 的在途 ci-fail 单标 note=resolved）
4. GitHub 侧配置：gh api repos/{owner}/{repo}/hooks 逐活跃仓建 webhook（config.url=fleet serve 公网可达地址，secret 走 persona vault）；**serve 地址必须公网可达**——不可达时降级：只走轮询兜底
5. 轮询兜底保留：serve 内 queue_tick 每 10 分钟对活跃仓跑 sync_ci（webhook 丢失补扫，双保险）
6. 席位 Stop hook 消费扩展：hook 上报后查队列（全部 source 含 ci），有 queued 单且席位空闲 → 立即取单（不再只认 todo 源）
7. 验收（证据 docs/evidence/webhook-001/）：
   - 本地 curl 模拟带签名 webhook（错误签名 401；正确签名+failure 事件→队列出现 ci 单）
   - 真实红仓触发一次端到端：webhook 到→入队→席位拉单（可用 gh workflow run 触发一个测试仓）
   - 验签单测 ≥4 例（错签/对签/缺头/payload 篡改）
   - 双保险验证：停 webhook 只开轮询，sync_ci 仍能入队
   - workspace 测试全绿 + commit + push

### 依赖/顺序
- 排 RES-CAPS-001、RES-DISCOVER-001 之后（fleetd 席当前队列）
- dispatch CLI schema v8 适配若未完成，本任务的"席位拉单"验收先用 queue list 直读+send_to_seat 过渡

## 红线
- webhook secret 只从环境/persona vault 读，不入 ledger/日志/summary（凭据纪律）
- 不自研 runner；不引入 K8s/ARC
- ci 单 priority=2（用户源之下，安全/用户单之上自动让位）
## 补充：CI 延迟检查队列（用户 11-30 令，WEBHOOK-001 的兜底路径）

用户裁定：每次有任务提交且仓库带 CI 脚本 → 挂一个 1 小时后检查 CI 是否报错的**延迟任务**；同一仓多次提交**合并为一条**，延迟时间从最后一条提交重新起算（debounce）。与 webhook 即时路径互补——本路径不依赖公网可达，且 1 小时足以让最慢的 CI（vitest 20min + nightly 5-15min）跑完出结论。

### 数据模型（重启不丢，沿用持久化铁律）
fleetd ledger 新表：`ci_check_pending(repo TEXT PRIMARY KEY, due_at INTEGER, last_sha TEXT, updated_at INTEGER)`
- 提交事件（queue submit / queue done / 任意 dispatch 落地）触发：`INSERT ... ON CONFLICT(repo) DO UPDATE SET due_at = now + 3600, last_sha = excluded.last_sha` —— 天然 debounce 合并，计时取最后一条
- 只对 `workspaces/<repo>/.github/workflows/*.yml` 存在的仓库挂表（无 CI 脚本不挂）

### 执行（serve 内建 tick）
- queue_tick 每 60s 扫 `SELECT repo WHERE due_at <= now`，逐仓：
  1. 删该行（先删后查，防重复执行）
  2. 调现有 `sources::sync_ci(c, repo)`：比对 HEAD sha 的最新 workflow run，failure → 入队 ci 单（dedup+限流复用）
  3. run 仍 in_progress（极少数 1h 没跑完）→ 重新挂 `due_at = now + 1800`（延后 30min 再查，最多 3 次，防死循环）
  4. success → 消警（可选标在途 ci 单 note=resolved）
- commit/submit 时写 pending 与入队在同一事务，避免"提交了但没挂检查"

### 为什么必须做
判例：croupier 席被自己长测试占住 1h+，KODE-NIGHTLY-009 派了但没开封——没有提交即挂延迟检查的机制，CI 报错就靠人发现。此机制让"提交→检查→入队→席位拉单"全程自动，不依赖席位当前空闲。

### 验收（并入 WEBHOOK-001 证据目录）
1. 提交任务到带 CI 脚本的仓 → ci_check_pending 出现该仓行，due_at ≈ now+3600
2. 同仓连续 3 次提交 → 仍只有 1 行，due_at 以最后一次为准（debounce）
3. 提交到无 .github/workflows 的仓 → 不挂行
4. 人为把 due_at 改到过去 → serve tick 执行：有失败 CI → 队列出现 ci 单；无 CI 脚本/无失败 → 不误报
5. restart serve 后 pending 行仍在（持久化），到点照常执行
6. in_progress 重挂逻辑不超 3 次
