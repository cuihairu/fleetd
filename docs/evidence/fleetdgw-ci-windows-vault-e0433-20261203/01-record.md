# fleetd CI windows 红（陈旧单）：vault http.rs 无 cfg(unix) 门（j1796152996fleetd-gw，席 fleetd-gw，2026-12-03）

任务书：`CI failed on fleetd-gw@6d28ac2a1812 (branch main, run 46724318337 'windows'): head failing job: build. Check the run, fix, push; report the run URL as evidence.`

## 结论：无需修复（陈旧红，本席第二次收到同模式派单）

派单指向的 run 是**陈旧红**：run [46724318337](https://github.com/cuihairu/fleetd/actions/runs/46724318337) 落在 `6d28ac2`（2026-12-01T19:15Z push），距今近两天；main 当前 tip `72b3aa7` 已领先它 5+ commit，且 tip 最新 run [47066591605](https://github.com/cuihairu/fleetd/actions/runs/47066591605)（windows workflow，2026-12-03T08:26Z）**success**。红因早已修掉，本单只做取证与溯源，未改任何代码。

## 红因（历史，已被修）

run 46724318337 的 `build` job（`Build flagship + tray (native msvc)`）在编 `vault` lib 时红（E0433）：

```
error[E0433]: cannot find `unix` in `os`
 --> crates\vault\src\http.rs:8:14
8 | use std::os::unix::net::UnixStream;
error: could not compile `vault` (lib) due to 1 previous error
```

当时 `crates/vault/src/http.rs` 顶层的 `use std::os::unix::net::UnixStream`（以及整个 `pub fn get` 的 socket GET 实现）没有 `#[cfg(unix)]` 门。windows CI 只跑 `cargo build --release -p fleetd -p tray` + `cargo test -p fleetd -p tray`，但 `fleetd` 依赖 `vault`，所以 vault 的 **lib**（非 test target）也被 windows runner 编译，顶层未门的 unix 导入必炸。全文日志取自 `gh run view --log-failed`，错误段摘录 `02-windows-vault-e0433-error.txt`。

## 修法（早已落在 main）

- [65cddbd](https://github.com/cuihairu/fleetd/commit/65cddbd) `fix(vault): gate the persona socket GET per-OS so windows msvc compiles` — 给 `pub fn get`（连同函数体内的 `use std::os::unix::net::UnixStream`）整体加 `#[cfg(unix)]`；现已移到 http.rs:21-22。
- `65cddbd` 是 main tip `72b3aa7` 的祖先（`git merge-base --is-ancestor` 验证过）。
- vault 里其余 `std::os::unix` 引用（file.rs:57/104、persona.rs:192、http.rs:25）都在 `#[cfg(test)]` 模块或已门函数体内；windows CI 不编 vault 的 test target，linux 侧 unix 天然可用，tip 全绿与结构一致。

## 与上一单的关系

本席昨天刚处理过同模式派单（j1796154258fleetd-gw，run 46727480887 @ `f48bd58`，2026-12-01T19:32Z）：那单红因是 `set_mode` 缺 windows 桩，取证见 [fleetdgw-ci-windows-setmode-20261203](../fleetdgw-ci-windows-setmode-20261203/01-record.md)。本单的 run（19:15Z）比那单的（19:32Z）还早 17 分钟——派单扫描器两次都拿的是「分支上最近一次失败 run」，两次都不是 tip 现状。判单前先查 tip 最新 run 再动手，这条坑已记 KB（lessons/ci-failure-dispatch-stale-run.md，本单为第二次复发）。

## 结果

- 未改任何代码；main tip `72b3aa7` run [47066591605](https://github.com/cuihairu/fleetd/actions/runs/47066591605)（windows，2026-12-03T08:26Z）success，main 无现存红。
- 本席 worktree（gateway-forward）上有别的未提交 WIP（config.rs / presence.rs / main.rs，SERVE-NO-IROH 方向），本单没碰；取证记录单独成 commit。
