# fleetd CI windows 红（陈旧单）：set_mode 无 windows 桩（j1796154258fleetd-gw，席 fleetd-gw，2026-12-03）

任务书：`CI failed on fleetd-gw@f48bd580570e (branch main, run 46727480887 'windows'): head failing job: build. Check the run, fix, push; report the run URL as evidence.`

## 结论：无需修复

派单指向的 run 是**陈旧红**。main 当前 tip `6e194f4` 的 CI 已经全绿，红因早已被别的 commit 修掉；本单只做了取证与溯源，未改任何代码。

## 红因（历史）

run [46727480887](https://github.com/cuihairu/fleetd/actions/runs/46727480887)（`f48bd58`，docs-only commit，2026-12-01T19:32Z push）`windows` workflow 的 `build` job 在编译测试目标时红（3 × E0425）：

```
error[E0425]: cannot find function `set_mode` in this scope
  --> src\main.rs:4531/4565/4569   set_mode(&file, 0o600/0o644/0o600);
error: could not compile `fleetd` (bin "fleetd" test) due to 3 previous errors
```

`f48bd58` 的 `src/main.rs` 里 `set_mode` 只有一个 `#[cfg(unix)]` 定义（当时 4595 行），没有 windows 桩；windows runner 编 `cargo test` 的 `#[cfg(test)]` 块（cred-face 的 0644 拒收断言）找不到函数。全文日志 `01-failing-run-46727480887.log`，错误段摘录 `02-windows-setmode-error.txt`。

## 修法（早已落在 main）

- [db42e3c](https://github.com/cuihairu/fleetd/commit/db42e3c) `fix(cred-face): add a windows stub for set_mode in tests` — 补 `#[cfg(not(unix))]` 空桩；
- [f2d8922](https://github.com/cuihairu/fleetd/commit/f2d8922) `fix(cred-face): gate the 0644-refusal assertions behind cfg(unix)` — 权限断言本来就是 unix-only 语义，一并 cfg 门掉。

这两个 commit 都不是 `f48bd58` 的祖先（各自在线上汇合前并行），在 `f48bd58` 的红 run 之后、下一跑之前进了 main：`f48bd58` 的下一个 run（`0f5c9cd` → run [46744572400](https://github.com/cuihairu/fleetd/actions/runs/46744572400)）即转绿。

## 结果

- main tip `6e194f4` run [46931307651](https://github.com/cuihairu/fleetd/actions/runs/46931307651)（windows workflow，2026-12-02T17:04Z）：**success**，`build` job 绿。此后无更新 push，main 无现存红。
- 期间另一历史红 `ea26f6a`（TOOLENV-001 漏交 toolenv.rs，run [46769924564](https://github.com/cuihairu/fleetd/actions/runs/46769924564)）也已被 `3c39ba9` 修复，tip 绿。

## 过程备注（如实）

- 派单扫描拿到的是「分支上最近一次失败 run」，不是「tip 的最新 run」——判单前先查 tip 最新 run 再动手，能省一次空修。
- 本席 worktree（gateway-forward）上有别的未提交 WIP（config.rs / presence.rs / main.rs，SERVE-NO-IROH 方向），本单没碰；取证记录单独成 commit。
- `gh run view --log-failed` 输出里的 ANSI 已被 gh 转成字面量 `^[[..m`（`^[` 是 ESC 的脱字符记法 + `[..m`，两个 `[`），剥离正则要 `\^\[\[[0-9;]*m`。
