# WEBHOOK-001 acceptance — 2026-11-30

CI 事件实时接入：`POST /v1/hooks/github`（HMAC-SHA256 验签）+ `queue sync-ci`
轮询兜底 + Stop-hook 全源拉单。所有实弹验收跑在隔离 scratch HOME
`/tmp/webhook-001-live`（serve `--bind 127.0.0.1:3801`，scratch ledger），
生产 3790 serve 与生产 ledger 未触碰。

## 1. 验签门（curl 实弹，X-Hub-Signature-256）

| 请求 | 结果 |
| --- | --- |
| 无签名头 | `401 {"error":"missing signature"}` |
| 错 secret 签名 | `401 {"error":"bad signature"}` |
| 对 secret 签名 + 篡改 body | `401 {"error":"bad signature"}` |
| 对 secret 签名 + 原始 body | `200 {"queued":"j1796008659webhook-it","repo":"webhook-it","sha":"abc123def456"}` |

注：第一轮"对签"实弹返回 401 是验收脚本自身的坑（命令替换剥掉尾部换行，
签名覆盖的字节与 curl 实发字节差 1 字节）——改用按文件字节签名后 200。
这个失误反证了验签面是字节级严格的：差一个字节都过不了。10 分钟内的
第二次失败 POST → `429 {"error":"ci sync rate limited … limit 600s"}`（与
sync_ci 共用查询式限流，429 让 GitHub 停止重试而非误报服务端故障）。

scratch ledger 落库核对（sqlite 只读）：

```
j1796008659webhook-it | ci | ci-fail | pri=2 | queued
dedup_key = webhook-it|ci|abc123def4567890abc123def4567890abc123de|unknown-job
```

`source='ci' kind='ci-fail' priority=2` 与 `queue sync-ci` 共用同一条
`enqueue_ci_failure` 入队路径（抽公共函数，无复制）。

## 2. ping / success / foreign

- GitHub 建 hook 的 ping（body 带 `zen`）→ `200 {"pong":true}`（ping 回 4xx
  会被 GitHub 判 hook 失败，故单独成例）。
- success 事件 → `200 {"resolved":1,"repo":"webhook-it"}`；行注
  `note='resolved: newer run green'`，不改变状态机（保持正常生命周期）。
- 非名册仓 → `403 {"error":"repo not in the workspaces roster",...}`。
- repo 解析：payload 是 `owner/repo`，队列路由要席位扁平目录名 ——
  `repo_roster()` 用各 checkout 的 origin remote 归一成 slug 建映射
  （https / scp-ssh / ssh:// 三形态），miss 后允许扁平名直配。

## 3. secret 纪律

- secret 只从环境 `FLEETD_WEBHOOK_SECRET` 读取；未设或空 → 整个面 503
  fail-closed（不解析任何 body）。
- serve.log 全文 grep secret 无命中；所有响应体不回显 secret；
  不入 ledger（ledger 只收 ci-fail 任务行）。
- 验签覆盖 raw body 字节（events.rs 保留 `body_bytes`，不做有损 UTF-8
  再编码后再验）。

## 4. 真实 gh workflow run 端到端

`gh workflow run windows -R cuihairu/fleetd`（run
[46345888067](https://github.com/cuihairu/fleetd/actions/runs/46345888067)，
sha ab70431f）。完成前轮询面实弹：

```
$ fleetd queue sync-ci fleetd        # scratch HOME
Error: latest run for HEAD ab70431f… is  — nothing to enqueue
```

run 在途（conclusion 空）→ 诚实地不入队。完成后（run 46345888067，
conclusion=failure，失败 job=build）用 `gh run view` 取回的真实
id/sha/branch/name/conclusion 拼成 payload，签名后 POST 到 scratch serve：

```
200 {"queued":"j1796008975fleetd","repo":"cuihairu/fleetd","sha":"ab70431f5ae5"}
j1796008975fleetd|fleetd|ci|ci-fail|2|queued
dedup=fleetd|ci|ab70431f5ae598cf59d0e6411762b917542637bd|unknown-job
```

即真实 GitHub 事件数据经过完整验签→解析→roster 映射（slug→扁平席位
目录 `fleetd`）→共享入队路径，ci-fail 单落库。

## 5. 双保险

- 实时面：webhook 验签入队（上表 200 行）。
- 兜底面：serve 每 600s 对活跃仓（24h 内有 commit）跑 `sync_ci`
  （serve 线程 `fleetd ci poll`）；webhook 已入队的同仓 600s 限流自然
  去重（查询式限流，非定时器）。轮询面实弹 = 上节 sync-ci 输出。
- Stop-hook 全源拉单：席位 POST /v1/events 后置 queue wakeup 旗标，
  队列循环 100ms 粒度感知，空闲席位立即拉 queued 单——`claim_next`
  本就不过滤 source，todo/ci/user/security 全源同排；hook 不再只续
  todo 源。

## 6. GitHub 侧 webhook 注册：降级只轮询（文档写明）

serve 绑定 0.0.0.0:3790 面向 LAN/ZeroTier；本机出口无 GitHub 可回源
的公网路由（cloudflared 为远管隧道，无 3790 ingress 主机名可核）。
按任务书第 5 条降级：**只轮询**，不在活跃仓上挂打不通的 webhook
（常败投递只是噪音）。公网面就绪后的注册命令（逐活跃仓，secret 走
persona vault，不入命令历史/日志）：

```sh
gh api repos/<owner>/<repo>/hooks -f name=web \
  -F config='{"url":"https://<public-host>/v1/hooks/github","content_type":"json","secret":"'"$SECRET"'","insecure_ssl":"0"}' \
  -f events[]='workflow_run' -F active=true
```

## 7. 依赖偏差

任务书写 octocrab(最小 feature)；本地 cargo 缓存无 octocrab，crates.io
HTTP 403（网络受限）。改用缓存内零传递依赖 `hmac-sha256 = 1.1.15` +
`serde_json::Value` 手解析：验签 25 行、事件解析取 6 个字段、无 HTTP
客户端引入（serve 的手写 HTTP/1.1 已存在）。能力面等价，少一个重依赖。

## 8. 测试

- `cargo test -p scheduler`：67 passed, 0 failed（webhook 12 例：正确
  签名/错 secret/篡改/缺头残头/字段解析/非 workflow_run/ping 200/503
  fail-closed/401/403/扁平名映射正路径）。
- `cargo test --workspace -- --skip empty_chain_defaults_to_testgate`：
  367 passed, 0 failed（skip 项系兄弟席位未提交 reviewer.rs 改动挂起，
  与本单无关；sources 新增 4 例：remote 归一/共享入队 dedup/分支
  pri=3/success 消警）。
- release build 绿。

## 9. 补充令实弹验收（2026-11-30 用户令：CI 延迟检查队列，schema v11）

隔离 scratch HOME `/tmp/ci-pending-live`（HOME+FLEETD_DB 全隔离，scratch
`fleet.toml` hosts=单 local worker），生产 ledger / 生产 serve 未触碰。
CLI 用 `target/release/fleetd`（含 v11）。

| # | 验收条 | 实测 |
| --- | --- | --- |
| 1 | 提交→挂行 due≈now+3600 | `queue submit task1.md ci-red` → `ci_check_pending` 1 行，`due_delta=3600`（整），last_sha=HEAD，tries=0 |
| 2 | 同仓 3 次提交 debounce | 连续 3 次 submit → 仍 1 行，due_at=最后一次提交+3600 |
| 3 | 无 workflows 仓不挂行 | submit no-ci-repo → repos=[ci-red]，no-ci-repo 缺席 |
| 4 | due_at 拨过去→tick 执行 | scratch serve（`--no-tray`，无公网依赖）：tick 消费到期行，gh 不可达→StillRunning→重挂 `due_delta=1725`（≈+30min）、tries 0→1；失败→ci 单入队路径由 webhook 实弹（§1 ci-fail 行）+ hermetic `sweep_consumes_due_rows_per_outcome` 双证；绿→resolve_ci_failures 消警（`probe_maps_sync_ci_errors_to_outcomes`）不误报 |
| 5 | restart 后行仍在 | 行跨 serve1/serve2/serve3 三个进程生命周期持久（sqlite ledger），serve2（重启进程）到点照常消费 |
| 6 | 重挂不超 3 次 | tries=2+due_at=past → tick 第三看 → 行删除（`row_dropped=True`），不再重挂 |

- 日志注：`StillRunning` 重挂不计入 `consumed`（consumed=失败/绿才 +1），
  故重挂轮次无 `ci check tick` 日志行——库面状态（tries/due_at 变化）是
  权威证据。
- 附带发现（设计内）：scratch serve 起来后 queue_tick 会把 queued 任务
  真派发给 scratch host（DISPATCH→delivered）；scratch HOME 隔离使该
  副作用不触及生产。tick 线程被 `FleetConfig::load` 门控——无
  `~/.hermes/fleet.toml` 的机器 queue loop（含 ci tick）整段不启动，
  与 FLEETD-QUEUE-001 设计一致。
- 单测：`cargo test -p scheduler -p store --release` → 73+98 全绿
  （sources 4 例新增：arm 只挂有 workflows 的仓+debounce / sweep 三出口
  逐行消费 / still_running 三看弃子 / probe 错误→出口映射）。
- schema：v10→v11 仅增 `ci_check_pending` 表（repo PK/due_at/last_sha/
  updated_at/tries），只升不降迁移，prod ledger 首次被新二进制打开时
  自动迁移。
- scratch 环境已清理（`/tmp/ci-pending-live` 删除）。
