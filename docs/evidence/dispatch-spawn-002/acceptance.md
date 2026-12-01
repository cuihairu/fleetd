# DISPATCH-SPAWN-002 `--headless` 通道启动失败不回写台账（席 fleetd，2026-12-02）

todo 行：「`fleetd dispatch-file --headless`（`scheduler::headless` 流式通道）仍 `setsid nohup claude`，缺 binary 只能靠 `confirm_start`
轮询报 `NO-INIT`，且 `record_dispatch` 照写：修法=launch_cmd 改走 `core::launch`（定位+宽限窗），启动失败不写行；验收=PATH 无 claude 时
`--headless` 报错且无 dispatched 行，claude 在时 stream.jsonl 照旧；另：DISPATCH-SPAWN-001 的远端 unix 变体只有单测，旗舰更新后在真船实弹一次」。

## 现象（复现于生产二进制）

`live/00-before-production-binary.txt`：主 checkout 04:42 构建的生产二进制（0.1.0+g8a1bb15），scratch HOME、`PATH=/usr/bin:/bin`、
无 `~/.local/bin/claude`，`fleetd dispatch-file task.md probe --headless` → **rc=0**，stdout 先 `done`（远端命令模板的回显）再
`HEADLESS claude/1796160244-task | DELIVERED`，scratch ledger 的 `dispatches` 多一行 `headless-claude | 1796160244-task | active`；
run 目录里 `session-id` 0 字节、`stderr.log` 首行 `nohup: failed to run command 'claude': No such file or directory`。
比 todo 里估计的更糟：不是 `NO-INIT`，而是 **DELIVERED**——旧 `confirm_start` 对 claude 只看 stdout 文件是否存在，而 shell 重定向
已经把空文件建出来了。

## 落地件

- `crates/scheduler/src/headless.rs`：
  - `HeadlessSpec { kind, args, out_file, start_marker, fail_marker, ok_marker }` + `SPECS` 表（claude `--bg --permission-mode {pm}` → `session-id`；
    codex `exec --json` / opencode `run --format json` → `stream.jsonl` + 各自的 start/fail 标记），`spec_for(kind)`、`argv(spec, pm, text)`。
  - `launch(host, kind, run_id, task_file, permission_mode)`：未知 kind 直接 Err；local 分支先 `core::launch::locate(kind)`
    （PATH → `~/.local/bin`），找不到 = `"<kind> not found on PATH or in ~/.local/bin"`，**不建 run 目录**；找到才 mkdir、拷 task.md、
    `task_text`、`start_split(binary, argv, run_dir, run_dir/out_file, run_dir/stderr.log, 2 s)`——宽限窗内死亡 = Err 引用 stderr 尾
    （stdout 的流文件不被 stderr 污染，`fleetd attach` 读整行 session-id 的逻辑不受影响）。远端分支跑 `remote_launch_cmd`，ssh 非 0 =
    `bail!("remote launch on {host} failed ({status}; {kind} must be on the host's PATH or in ~/.local/bin): {stderr}")`。
  - `remote_launch_cmd`（unix 船）：`mkdir -p && cp && { bin=$(command -v <kind> || echo "$HOME/.local/bin/<kind>"); [ -x "$bin" ] || { echo … >&2; exit 127; }; setsid nohup "$bin" <args> > out 2> stderr.log & } && echo done`
    ——查 binary 与守卫在前台，只有 nohup 那段后台。
  - `confirm_start`：空 start_marker（claude）= `session-id` **非空**；否则流文件前 64 KiB 含 start_marker。
- `crates/core/src/launch.rs`：`spawn_detached_split` / `start_split`（stdout、stderr 两个文件）、`tail_split`（stderr 优先），
  `spawn_detached` / `start` / `tail` 变成它们的单文件包装；死亡文案由 `exited exit status: 3` 改为 `died with exit status: 3`
  （001 证据里的旧文案保留原样）。
- `src/main.rs` `dispatch-file --headless`：`headless::launch(...)?` 失败即出函数，`ledger::open()` + `record_dispatch` 只在启动成功后执行；
  HEADLESS 行的 `stream:` 路径按 agent 打印真实文件名（claude = `session-id`，其余 `stream.jsonl`）。
- 不动：`fleetd watch` / `poll_state` / `tail`（读侧）、`crates/agent/src/agent_loop.rs:185` 船侧 agent 自己拉 claude 的同款模板
  （登记 todo AGENT-LOOP-SPAWN-001）、Windows 船（`--headless` 本就只走 unix 命令模板）。

## 实弹矩阵（`live/matrix.sh`，全部 scratch HOME + scratch `FLEETD_DB` + `--config` 指 scratch，`env -i PATH=/usr/bin:/bin`）

| 格 | 二进制 / 环境 | 结果 |
|---|---|---|
| 00 | 生产 g8a1bb15，无 claude | rc=0、`DELIVERED`、`dispatches` 一行 active、stderr.log 首行 nohup 127 |
| A | 本树，无 claude | rc=1，`Error: headless launch failed / Caused by: claude not found on PATH or in ~/.local/bin`；**ledger 文件根本没建**（零行）、无 run 目录 |
| B | 本树，`~/.local/bin/claude` → 真 2.1.282，`CLAUDE_CONFIG_DIR` 全新 | rc=1，`local launch of claude run … / …claude died with exit status: 1 578 ms after launch — log …/stderr.log tail: --bg with bypassPermissions requires accepting the disclaimer first…`；零行；run 目录留 task.md + 空 session-id + stderr.log |
| C | 本树，`~/.local/bin/claude` → 假 agent（写 session-id、记 argv、stderr 噪声、`sleep 300`） | rc=0，`HEADLESS claude/… | DELIVERED | stream: …/session-id`；`dispatches` 一行 `headless-claude … active`；`session-id`=`session-fake-<pid>`、stderr 噪声只在 `stderr.log`、argv = `--bg --permission-mode bypassPermissions <task>`；进程 pgid=pid（自有进程组），按组 kill 后无残留 |
| D | 本树，`--agent codex`，`~/.local/bin/codex` → 假 agent 写 `{"type":"thread.started"}` | rc=0，`HEADLESS codex/… | DELIVERED | stream: …/stream.jsonl`；行 `headless-codex … active`；argv = `exec --json <task>`，stderr.log 0 字节 |

B 是 `claude --bg` 的既有限制（全新 CLAUDE_CONFIG_DIR 要先交互接受一次免责声明），本单只保证它被如实报成启动失败而不是 DELIVERED；
真 `--bg` 跑通未在实弹里做（需要一次性人工 `claude --dangerously-skip-permissions`，不归自动化验收）。真 codex/opencode 未实弹
（会真消耗额度；spec/argv/标记有单测，启动路径与 C 同一条代码）。

## 单测 / 静态检查 / 全量

- `unit-tests.txt`：`cargo test -p fleetd-core launch::` 13/13（新增 `start_split_keeps_stderr_out_of_the_stream_file_and_quotes_it_on_death`），
  `cargo test -p scheduler headless::` 12/12（spec 表、三种 agent 的命令、前台查 binary 顺序、未知 kind、缺 binary 不 spawn、
  宽限窗内死亡带 stderr、真 spawn 假 agent 的 argv/进程组/文件布局、`confirm_start` 非空规则、远端命令 127/0 两态）。
  `cargo test --workspace` 597 passed / 0 failed / 1 ignored，rc=0。
- `lint.txt`：`cargo clippy -p fleetd-core -p scheduler -p store --all-targets` rc=0，0 条指向 headless.rs / launch.rs；
  `rustfmt --check --edition 2021` 两文件 rc=0（`main.rs` 新行手排）。

## 未做 / 登记

- 远端 unix 变体（`remote_launch_cmd`）只有单测：本机 `ssh localhost` 过不了 host-key 校验，旗舰更新到含 455ad41 的构建后在真船
  （imac/work-runner）实弹一次，todo 行保留。
- `agent_loop.rs:185` 船侧 agent 拉 claude 的同款后台模板：todo AGENT-LOOP-SPAWN-001。
- `claude --bg` 免责声明限制：记在 design-decisions 2026-12-02 增补与 agent-support.md。
