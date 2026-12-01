# GATE-002 自动化检查席（席 fleetd，2026-12-02）

todo 行：「review 态由检查席自动跑测试/看截图再 pass（GATE-001 边界明示「下一单」；任务书 FLEETD-GATE-E2E 做 chain test）：
验收=一张 adversarial 单无人工介入走完 dispatch→active→review→pass→done」。

## 落地件

- `crates/core/src/gate.rs`：`TaskSpec` 加 `verify` / `screenshots`，`parse_verify` / `parse_screenshots`（列表符、反引号、全角冒号容错，空值丢，文件序全留），
  `auto_checkable()`（有命令且非 user-verify）。
- `crates/store/src/ledger.rs`：`tag_is_inline` 认 `verify:` 声明（verify-only 的 tag 不再被当成任务文件路径）。
- `crates/scheduler/src/review_check.rs`（新）：`auto_tick` 对 `review` 行逐张判 passed / failed / skipped / deferred；
  scratch 共享克隆检出 `head_at_finish` → 推送核对（origin 默认分支 tracking ref，否则真 fetch）→ 逐条跑 `verify:`（每条 600s / 总 1800s 帽）
  → `screenshot:` 存在且是图片 → `review_pass`（证据 `~/.fleetd/checks/<id>.log`）+ 事件 `review_auto_passed`；
  红 → `review_fail`（原因带失败命令与日志路径）；检查器自身错 → deferred 原地不动；跨进程锁 `~/.fleetd/checks/.lock`。
- `src/main.rs`：`fleetd review auto [<id>]` 臂 + usage。

## 单测

`unit-tests.txt`：`cargo test --workspace`（`FLEETD_DB=/tmp/gw-test-ledger-3.db`，不碰生产账本）**570 passed / 0 failed / 1 ignored**
（前 547 + 新 23：gate 4、review_check 18、store 1）。`lint.txt`：clippy rc=0（新代码零诊断）、rustfmt 新文件 rc=0、release 构建 rc=0。

review_check 的 15 项链路测试用 temp 裸 origin + 工作区克隆 + 内存账本走完整链（绿 / 红 / 超时 / 无 verify / user-verify /
未推 / 离线 / 远端不可达 / 截图缺 / head 不合法 / 无本地检出 / 任务文件取基线版本 / 默认分支兜底 / scratch 账本 env / only 过滤）。

## 实弹链（scratch 账本，无人工介入）

生产账本是 v14、本树 v13（v13 二进制开不了生产账本，旗舰更新前生产 `review-auto` job 不注册——已代决），所以链跑在 scratch 账本上：
`HOME=/tmp/gate002-home FLEETD_DB=/tmp/gate002-home/.fleetd/ledger.db`，二进制 `target/release/fleetd`（本树 release 构建）。

探针席位 `/home/cui/workspaces/gate002probe`（裸 origin `/tmp/gate002-origin.git`，分支 main，`push -u`；tmux 会话 `gate002probe` 跑 `sleep infinity`）。

| 步 | 动作 | 结果 | 证据 |
|---|---|---|---|
| 1 | 真 `fleetd dispatch "gate002probe: add greeting.txt containing hi\nacceptance: adversarial\nverify: test \"$(cat greeting.txt)\" = hi\n"` | `match: gate002probe` / `DELIVERED`；dispatches 行 1 `active`，baseline 208e879，acceptance adversarial | `chain/01-dispatch*.txt` |
| 2 | 席位腿：commit greeting.txt=`hi`，push；`fleetd event gate002probe` 送 stop | `completed` → 行 1 `review`，事件 `review_pending` | `chain/02-*.txt` |
| 3 | MCP `job_add` 注册真 fleetd job `gate002-review-auto-probe`（`* * * * *`，命令 `setsid -f env HOME=… FLEETD_DB=… fleetd review auto >> check.log`） | job 首跑（job_stats runs=1 ok=1）：行 1 **`done`**，evidence `/tmp/gate002-home/.fleetd/checks/1.log`，事件 `review_auto_passed`；04:14:15 stop → 04:14:25 passed | `chain/check-job.log` `chain/dispatch-1-passed.log` |
| 4 | 红单同链：dispatch 2 声明 `verify: test "$(cat greeting.txt)" = bye`，席位 commit notes.txt + push + stop | 行 2 `review` → job 跑后 **`review_failed`**，reject_count=1，review_note `auto-check: `test … = bye` exited 1 (log …/2.log)`，事件 `review_rejected` | `chain/dispatch-2-bounced.log` `chain/ledger-final-state.txt` |
| 5 | 清理：MCP `job_remove`（job_list 已无该 job）、kill tmux 会话、删探针仓与裸 origin；生产账本只读查询：探针席位 0 events / 0 dispatches / 0 jobs | | |

检查日志 `dispatch-1-passed.log`：scratch `git clone --shared` → 检出 `0e3229e…` → 推送核对「head is contained in refs/remotes/origin/main」→ `$ test "$(cat greeting.txt)" = hi` exit 0 → PASSED。
scratch 目录 `/tmp/fleetd-check-<id>/` 两条出口（pass/bounce）都清掉。

## 过程备注（如实）

- 新注册的 fleetd job 在下一拍即跑（不是等下一个分钟边界），两次都是注册后 ≤10 s 出结果；注册→出结果→删除一气完成，没让它多跑。
- 探针席位放在 `/home/cui/workspaces/` 下是因为 NL dispatch 面的根目录写死、且要求同名 tmux 会话；生产 serve 在这几分钟里会看到这个临时席位，
  结束即删，生产账本无残留。
- 同秒派单并列时 `inflight()` 的 `ORDER BY fired_at DESC LIMIT 1` 会选错行（打回重开的旧行与新派单同秒）——单测里用分开的 fixture 绕开，属账本既有行为，未在本单改。
- 第三缺口（dispatch_legacy local 分支 nohup 后台 127 假 dispatched）与本单分开：主 checkout 有在飞的 headless 进程，等它收尾后以增量 commit 处理。
