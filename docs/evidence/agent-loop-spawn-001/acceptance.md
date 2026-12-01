# AGENT-LOOP-SPAWN-001 船侧 agent 拉起失败回报旗舰（席 fleetd，2026-12-02）

todo 行：「船侧 `fleetd agent` 拉起 claude 的模板（`crates/agent/src/agent_loop.rs:185`）仍是 `{ setsid nohup claude --bg … & } && echo launched`：
claude 不在船上 PATH 时 127 在后台子 shell、agent 日志照写 launched，beat 侧看不到启动失败：修法=改走 `core::launch::start_split`，
失败写 agent 日志并随 beat 回报 flagship；验收=scratch HOME 下缺 binary 时 agent 日志有失败原因且无 launched 行，假 agent 时 launched + session-id 非空」。

## 现象（复现于生产二进制）

`live/00-before-production-agent.txt`：生产 agent（0.1.0+g8a1bb15）连 scratch 旗舰（`serve --http --port 3799 --no-agent`，scratch
HOME/FLEETD_DB），船 HOME 无 claude、`PATH=/usr/bin:/bin`。旗舰 `relay queue ship-0 task-c.md repo` 后第一拍：agent 日志
`dispatch pull-…: 113 chars` → `launched in /tmp/al001/ws0`；旗舰 task 行 `dispatched`；船侧 run 目录 `stderr.log` 首行
`nohup: failed to run command 'claude': No such file or directory`；`agent.launch.failed` 事件 0 条——没有任何回执路径，这行永远停在 `dispatched`。
根因两层：拉起是后台子 shell（退出码是 bash 的，同 DISPATCH-SPAWN-001）；旗舰在取件时就置 `dispatched`（`pending_pull`），协议里没有「没起来」的消息。

## 落地件

- `crates/agent/src/agent_loop.rs`：
  - `beat_body(seat, head, dirty, ready, failed)`：心跳体加 `ready`（每拍 `core::launch::locate("claude")`，找不到 = false）和
    `launch_failed{id,error}`（只在有失败时带）。`beat()` 区分「旗舰没答」（curl 错 / 非 2xx / 解析失败 → 不清失败报告，下一拍重发）
    与「答了、没单」。
  - `launch_pull(runs_dir, pull, workdir, pm, binary)`：`~/.fleetd/agent-runs/<safe_name(id)>/` 写 `task.md`，`task_text` 校验
    （空任务拒绝——旧模板会把空提示词直接喂给 claude），`start_split(binary, ["--bg","--permission-mode",pm,text], workdir,
    session-id, stderr.log, 2 s)`；缺 binary / 宽限窗内死亡 / 任务书为空都是 Err，**不出 `launched` 行**。
  - `run_loop`：失败 → `launch failed: <err>` 日志 + `failed = Some(LaunchFailure{id, error≤600 字})`，下一拍带出去；旗舰收下（answered）即清。
    旧旗舰若仍把单发给缺 binary 的船（`ready` 未被识别），agent 当 `launch_failed` 回报而不是留幽灵行。
- `crates/relay/src/relay.rs`：`Heartbeat` 加 `ready`（缺省 true，兼容老 agent）与 `launch_failed`；`heartbeat()` 先记存活，再
  `fail_pull`，`ready=false` 时不取件。`crates/relay/src/forward.rs` `fail_pull`：`UPDATE tasks SET state='failed', finished_at=now
  WHERE id=? AND host=? AND state='dispatched'`，改到行才记 `agent.launch.failed` 事件（note = `{"id","error"}`），重复回报无副作用。
  relay crate 加 `store` 依赖（`record_event`）。

## 实弹（scratch 旗舰 + scratch 船，`live/`）

| 格 | 船侧 | 结果 |
|---|---|---|
| 00 | 生产 agent，无 claude | `launched in …`，task `dispatched`，stderr.log 首行 nohup 127，0 事件 |
| 1 | 本树，无 claude（`ready=false`） | `beat ok (no dispatch)`；task 仍 `pending-pull`，`agent_seen.pulls=0`（`01-held-not-ready.txt`） |
| 2 | 本树，假 claude `exit 3`（stderr `refusing: disclaimer`） | 取件拍：`launch failed: … died with exit status: 3 25 ms after launch — log …/stderr.log tail: refusing: disclaimer`，task 暂为 `dispatched`；下一拍回报：task `failed`（finished_at=回报拍）+ `events` 一行 `agent.launch.failed` 带 id 与错误尾（`02-died-at-once.txt`） |
| 3 | 本树，假 claude 存活（`sleep 300`），第二张单 | 取件拍后 2 s：`launched: pid 3755314 (run …/pull-1e30…)`，task `dispatched`，run 目录 task.md/session-id/stderr.log 齐全；假 agent 按 pgid kill 后无残留（`03-launched.txt`） |

真 `claude --bg` 未实弹（免责声明限制同 DISPATCH-SPAWN-002）。旗舰侧 `serve --http --port 3799 --no-agent` 全程 scratch
（HOME/FLEETD_DB/UDS/pid 锁），结束已 kill；生产 serve 仍 active、生产账本 v14 未被写过（只读核：`agent.launch.failed` 0 条）。
注意：scratch serve 仍会装 tmux death-awareness（全局 remain-on-exit + pane-died hooks，与生产 serve 同款、幂等）并开 iroh 监听
（无开关，登记 todo SERVE-NO-IROH-001）——scratch serve 要短命。

## 单测 / 静态检查 / 全量

- `unit-tests.txt`：agent 7/7（配置持久化、心跳体只在有失败时带 `launch_failed`、id 转安全目录名、缺 binary 不 spawn、空任务拒绝、
  假 agent 存活 = argv 正确 + 自有进程组 + session-id/stderr 分流、起来即死 = `died with exit status: 1` 带 stderr）；
  relay 2/2（整条 pull 交换：`ready=false` 扣单 → 发单置 dispatched → `launch_failed` 置 failed + 事件 → 重复回报不改 →
  老 agent 无 `ready` 字段照发；坏 seat 名拒绝）；`cargo test --workspace` 见文件末尾。
- `lint.txt`：`cargo clippy -p agent -p relay --all-targets` rc=0，0 条指向改动文件；rustfmt 四文件 rc=0。

## 未做 / 登记

- 拉起后进程死掉/船失联的单停在 `dispatched`（无租约/超时回队）——architecture.md 已知缺口，未开单。
- `serve` 无 iroh/tmux 副作用开关——todo SERVE-NO-IROH-001 [P3]。
- 真 `claude --bg` 免责声明限制不变。
