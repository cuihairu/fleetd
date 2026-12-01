# sandtable CI 红 → 绿（j1796105506sandtable，席 fleetd，2026-12-02）

任务书：`CI failed on sandtable@3bbb4eba (branch main, run 46586828665 CI): head failing job: test. Check the run, fix, push; report the run URL as evidence.`

## 红因

run [46586828665](https://github.com/cuihairu/sandtable/actions/runs/46586828665)（3bbb4eb）`test` job 在 Clippy 步 87 秒即红：

```
error: doc list item without indentation
  --> crates/sandtable-cli/src/xlsx.rs:21:5
   | //!   them (the same discipline as the calibration layer's rule that errors
   = help: ... rust-clippy ... #doc_lazy_continuation
   = note: `-D clippy::doc-lazy-continuation` implied by `-D warnings`
```

`xlsx.rs` 模块注释里一行以 `+ ` 开头，被 clippy 的 `doc_lazy_continuation` 读成 Markdown 列表的懒续行（上一行是列表项，这一行缩进不对）。
CI 全文日志 `01-failing-run-46586828665.log`，clippy 段摘录 `02-clippy-error.txt`（均取自 run 46586828665 的 job 142434686370）。

## 修法

[909d34f](https://github.com/cuihairu/sandtable/commit/909d34f) `docs: reword the xlsx doc line that clippy read as a list item`——只改那一行措辞（`+ row number + column letter` → `and row number plus column letter`），不动语义、不动代码。
提交在 `/tmp/sandtable-xlsx-docfix` worktree（sandtable 主检出有兄弟席未提交的 xlsx.rs 修复与 .claude/，没碰），推 sandtable main。

## 结果

- CI run [46701276246](https://github.com/cuihairu/sandtable/actions/runs/46701276246)（909d34f）：**success**。`test` job 18:08:49Z → 19:26:59Z（冷缓存 78 分钟）：
  格式检查 / Clippy / 测试 / WASM 编译门 / Windows 交叉编译门 / wasm-pack 安装 / WASM 绑定构建门 / Arrow-Parquet / DuckDB / 依赖去重守卫 / Python 模板 / 反回归门 / 冒烟（1 万玩家 × 30 天 + A/B + 扫描 + 推荐 + 报告）全绿；
  `Web 构建` 与 `桌面无头冒烟` 也绿。
- 同 commit 的桌面安装包 workflow [46701276151](https://github.com/cuihairu/sandtable/actions/runs/46701276151)：success（含 GStreamer 预取，见 lessons/sandtable-tauri-gstreamer-asset-hash-mismatch.md）。

## 过程备注（如实）

- 第一次 rerun 被我误取消（取消的是重跑不是原 run），随即再次 rerun = 46701276246；原 run 46586828665 保持 failure 作为红因证据。
- 冷缓存下 `test` job ≈ 78 分钟（其中 `cargo build --release` + 冒烟 ≈ 10 分钟），判断 CI 不能按 60 分钟就下手取消。
- 修后本地 clippy 复跑 rc=0、零告警（`/tmp/sandtable-clippy-xlsx.log`，30 s）；sandtable 主检出里兄弟席的同文件修复未纳入本提交（不碰兄弟席脏面）。
