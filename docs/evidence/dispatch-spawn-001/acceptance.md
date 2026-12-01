# DISPATCH-SPAWN-001 启动失败不回写台账（席 fleetd，2026-12-02，增量提交）

todo 行：「dispatch_legacy local 分支启动失败不回写台账：`nohup claude … &` 在后台子 shell 里 127，前台 `bash -c` 退 0，
`tasks` 照记 dispatched；`machine.rs` `HeadlessExecutor::deliver_blocking` local 分支同款：验收=claude 不在 PATH 时派单报错且
无 dispatched 行（或落 failed），claude 在时代码路径不变，单测覆盖」。

## 现象（复现于生产二进制）

`live/00-before-production-binary.txt`：主 checkout 04:42 构建的生产二进制（8a1bb15 + 兄弟席 WIP），scratch HOME、
`PATH=/usr/bin:/bin`、`fleetd dispatch-file task-a.md probe` → **rc=0**，stdout `LEDGER id=1796158693-probe host=local state=dispatched`，
而 `scratch/fleetd-probe.log` 首行是 `nohup: failed to run command 'claude': No such file or directory`。走的是 machine 路线
（mailbox 报 Delivered——`deliver_blocking` 只看前台 `bash -c` 的退出码），legacy 路线同款命令、同款后果。

## 落地件

- `crates/core/src/launch.rs`（新，纯函数 + 进程启动，归 core 的 `hostexec` 同层）：
  - `locate(binary)`：PATH 逐项（`command -v` 语义，必须可执行）→ `~/.local/bin/<binary>` 兜底（systemd / 非交互 ssh 的 PATH 常缺这一项）。
  - `task_text(path)`：等价于原来的 `"$(cat file)"`（去尾换行、整体一个参数）；空文件 / >64 KiB / 读不到拒绝。
  - `headless_args(text)`：`-p --dangerously-skip-permissions --permission-mode bypassPermissions <text>`。
  - `spawn_detached`：调用方直接 `spawn`——自有进程组（`process_group(0)`）、stdin 关、stdout+stderr 进截断的日志；中间没有 shell。
  - `start(binary, args, cwd, log, grace)`：定位 → spawn → 2 s 宽限窗内 `try_wait` 轮询：窗内死亡 = `Err("<bin> exited <status> <ms> ms after launch — log <tail>")`；
    窗内干净退 0 = `Started{pid: None}`；活过窗口 = `pid Some` + `fleetd-reap` 线程收尸（serve 常驻不堆僵尸）。
  - `remote_launch_cmd`（unix 船）：`cd || exit 1; bin=$(command -v claude || echo "$HOME/.local/bin/claude"); [ -x "$bin" ] || { echo …; exit 127; }; nohup "$bin" … &`
    ——查 binary 和守卫在前台，只有 nohup 那一段后台。
- `src/main.rs` `dispatch_legacy`：local 分支改 `launch::task_text` + `launch::start`，失败 `?` 直接出函数，**不执行到 `INSERT INTO tasks`**；
  成功多打一行 `LAUNCH <binary> pid <n> (log <path>)`；unix 远端分支换 `remote_launch_cmd`，ssh 非 0 带状态 bail。
  Windows PS1 launcher 分支不动（`Get-Command claude.exe -ErrorAction Stop` 本来就在前台查）。
- `crates/core/src/machine.rs` `HeadlessExecutor::deliver_blocking`：local 分支先读任务书再 mkdir，再 `launch::start`；失败 = `Err` →
  mailbox 置 `JobState::Failed` → `dispatch_via_machines` 在写 ledger 行**之前** `bail!("machine launch failed: …")`（这段等待逻辑本就有，
  以前 deliver 永远 Ok 所以没机会触发）。远端 unix 分支同上。成功回执带 binary 与 pid。

## 单测 / lint

`unit-tests.txt`：**589 passed / 0 failed / 1 ignored**（+13：launch 12、machine 1）。`lint.txt`：clippy rc=0（新代码零诊断）、
rustfmt 新文件 rc=0、release 构建 rc=0。

## 实弹矩阵（scratch HOME `/tmp/dsp001`，`FLEETD_DB` / `FLEETD_OPLOG_DIR` / `--config` 全 scratch，不碰生产）

| # | 场景 | 路线 | 结果 | 证据 |
|---|---|---|---|---|
| 0 | 生产二进制，claude 不在 PATH 也不在 `~/.local/bin` | machine | **rc=0 + dispatched 行 + 日志首行 nohup 127**（修复前） | `live/00-before-production-binary.txt` |
| A | 本树，同场景 | machine → legacy | rc=1，`machine launch failed: local launch: claude not found on PATH or in ~/.local/bin` → legacy 同样 `Error: local launch for probe …: claude not found …`；ledger.db tasks=0，无 fleetd.db，scratch 无日志 | `live/01-missing-claude.txt` |
| B | 本树，PATH 无 claude，`~/.local/bin/claude` 软链到真 2.1.282 | machine | rc=0，`LEDGER id=1796158708-probe … state=dispatched`（ledger.db）；25 s 后日志末行 `OK`，workdir 零文件，无残留进程 | `live/02-fallback-launch-machine-route.txt` |
| B2 | 本树，同 B，任务书 `[requires: dsp001-no-such-cap]` 逼 machine 路线拒收 | legacy | rc=0，`LAUNCH /tmp/dsp001/home/.local/bin/claude pid 3663175 (log …)` + `LEDGER id=1796158752-probe2 …`；日志 `OK` | `live/03-fallback-launch-legacy-path.txt` |
| A2 | 本树，去掉软链，同 B2 任务书 | legacy | rc=1，`Error: local launch for probe2 …: claude not found …`；两库无新行；B2 的日志未被截断 | `live/04-legacy-path-missing-claude.txt` |
| C | 本树，`~/.local/bin/claude` 是打印一行就 `exit 3` 的脚本 | machine → legacy / legacy | rc=1，`… exited exit status: 3 25 ms after launch — log … tail: probe agent: refusing to start (exit 3)`；两库无新行 | `live/05-early-death.txt` |

B/B2 的真跑用 `env -i` 显式传 `ANTHROPIC_*`（值不入证据），`CLAUDE_CONFIG_DIR` 指 scratch；探针任务书只要求回一个 `OK`。

远端 unix 变体只有单测（`bash -c` 实跑：缺 agent → 127 + stderr、`~/.local/bin` 兜底脚本 → 0 且参数完整）；本机 `ssh localhost`
无 known_hosts 不借道，真船实弹登记为后续单（兄弟席在船上已用 `/usr/local/bin/claude` 软链绕过同一问题）。

## 已代决

- 启动失败**不写行**（不是回写 `failed`）：`tasks` 行的语义是「有一个 agent 在跑」，失败时没有任何东西在跑，留一行 failed 只会让
  `count_claude`/容量视图和 stop 事件归类多出一个没有进程的「在飞单」。失败信息走 stderr + 非零退出码给派单方（queue tick / 人）。
- 宽限窗 2 s：缺 binary / 不可执行在 spawn 前就报；起来即死的坏启动（矩阵 C 的 exit 3，`nohup: failed to run` 这一类）在窗内死。
  实弹 B/B2 里真 agent（claude 2.1.282）活过窗口；要花更久才失败的启动（如登录被拒）不在窗内，归 Stop hook / GATE-001。
  窗内干净退 0 算启动成功（极短任务），完成与否同样交给 Stop hook / GATE-001。
- 兜底只认 `~/.local/bin`（与 `command -v` 并列，不做全盘搜）；`claude` 仍由 PATH 优先解析，PATH 命中时行为与原先 `nohup claude` 一致。
- `fleetd dispatch-file --headless`（`scheduler::headless`，另一条流式通道）仍 `setsid nohup claude`，靠 `confirm_start` 轮询报 `NO-INIT`，
  但 ledger 行照写——登记 todo `DISPATCH-SPAWN-002`，不在本单改。
- legacy 路线的 `tasks` 行仍写 `~/.fleetd/fleetd.db`（`paths::dispatch_db_path`，CONFIG-PATH-MIGRATE 的「行在哪就还读哪」口径），
  而 dashboard / events / `fleetd ledger` / machine 路线都读 `~/.fleetd/ledger.db`（兄弟席 MACHINE-ACCOUNTING defect 2 只修了 machine 路线）
  ——实弹 B2 可见。这是另一处分裂脑，牵涉 hermes 侧 `fleet-dispatch.py` 仍可能写旧文件，登记 todo `DISPATCH-LEDGER-001` 待拍板，不在本单改。
