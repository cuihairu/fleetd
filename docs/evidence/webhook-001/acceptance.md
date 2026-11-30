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
