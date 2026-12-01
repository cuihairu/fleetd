# sandtable CI 单（桌面安装包 run 46578145556 红）— 验收

单：j1796101056sandtable（CI 单）。任务书原文："CI failed on sandtable@ec628db1b5c3 (branch main, run 46578145556 `桌面安装包`): head failing job: ubuntu-24.04. Check the run, fix, push; report the run URL as evidence."

Run URL（失败的那张，已重跑转绿）：https://github.com/cuihairu/sandtable/actions/runs/46578145556
Run URL（修复提交的验证 run，全绿）：https://github.com/cuihairu/sandtable/actions/runs/46584963620

## 判定：一次性坏下载 + bundler 不重试；已补预取步骤，三腿+冒烟+nightly-release 全绿

### 根因（02-root-cause.txt）

- 失败步骤是 `tauri build --bundles deb,rpm` 的打包段：tauri-bundler 打 deb 时要下载 asset:// 用的 GStreamer 插件 `libgsttauriasset-x86_64.so`（tauri-gstreamer-plugin v0.0.2）并校验 sha256。日志里 `Downloading`（04:49:46.2029Z）后 **19 ms** 就 `Info validating hash` → `hash mismatch of downloaded file`；同一下载在重跑里花了 2.4 s（194696 B）——runner 那一次拿到的 body 不是插件本体。
- 插件本身没变：从本机下载 x86_64/aarch64 两份，sha256 与 tauri-bundler `gst_plugin.rs` 钉值逐字相等（7e94585b… / 7b80b57e…，tauri-cli 2.13.0 与 dev 分支同值）。
- 被测提交 `ec628db1` 只改 4 个无关文件（compare 18d38fd0...ec628db1，+4/-1），同一 workflow 11-25 ～ 11-29 五次 scheduled 全绿。
- bundler 的 `download_for_target()`：缓存路径 `<~/.cache/tauri>/gstreamer-1.0/<arch>/libgsttauriasset.so` 存在且哈希对就直接用、不下载；否则单次下载（`http_utils::download()` 一次 `agent.get()`，不重试）。坏缓存不会被误用（mis-hashed → 重下）。

### 修法（sandtable main `ec628db1` → `254f5c9`，commit `ci: prefetch the gstreamer asset plugin before bundling on linux`；随后 `3bbb4eb` 只做注释对账，见边界）

`desktop-package.yml` package job 新增一步「预取 GStreamer asset 插件(bundler 缓存)」（仅 ubuntu 腿，紧跟「安装 Linux 桌面依赖」）：curl 带超时+重试把同一 URL 下载到 bundler 的缓存路径，`sha256sum -c` 用 bundler 钉值校验，最多 3 轮；失败只打 `::warning::`、不拦（行为退回修前：交 bundler 自己下）。URL/哈希与 `gst_plugin.rs` 钉值一致，不一致时 bundler 视缓存为坏文件重下，不会误用。

### 验收

| 项 | 结果 | 证据 |
|---|---|---|
| 失败 run 重跑（同 commit，无改动） | attempt 2 全绿：ubuntu 05:36:05→05:39:40Z success，nightly-release success（scheduled 触发，滚动 nightly 允许） | [run 46578145556](https://github.com/cuihairu/sandtable/actions/runs/46578145556)、04-rerun-attempt2.txt |
| 预取脚本本地三分支 | 正常：`OK` + `asset plugin cached`，rc=0，文件哈希 7e94585b…；坏哈希：两次 `attempt N failed; retrying` 后 `::warning::`，rc=0，不留文件；非 x86_64/aarch64：`skipping` rc=0，不建目录 | 03-local-prefetch-test.txt |
| actionlint | 仅原有 3 条 SC2012 info（修前修后同数，行号 315/345 → 347/377 平移） | 03-local-prefetch-test.txt |
| 修复提交验证 run（workflow_dispatch on 254f5c9） | **全绿**：ubuntu-24.04 / windows-2025 / macos-15 / headless CLI success，gate 按 dispatch 跳过，nightly-release success | [run 46584963620](https://github.com/cuihairu/sandtable/actions/runs/46584963620)、05-validation-run.txt |
| 新步骤在 runner 上的实况 | `预取 GStreamer asset 插件(bundler 缓存)` success（<1 s）：`/home/runner/.cache/tauri/gstreamer-1.0/x86_64/libgsttauriasset.so: OK` → `asset plugin cached at …`；随后 `构建安装包` 步骤里 **0 行 `Downloading`**，deb/rpm 相隔 2.3 s 直接 Bundled | 05-validation-run.txt |
| 三腿冒烟 | ubuntu deb 安装后 20 s 存活（pid 6412）；windows 裸产物/nsis/msi 三段 20 s 存活；macos 裸产物/dmg 安装后 20 s 存活 | 05-validation-run.txt |

### 边界

- 根因定性为"一次性坏下载"的依据：同 commit 重跑即绿 + 资产哈希与钉值相等 + 前五晚全绿；没有抓到那次的坏 body（bundler 不落盘未通过校验的下载），无法进一步归因到 CDN/网络层。
- 预取只消掉 bundler 那一次不重试的下载，不改 tauri-bundler；Windows/macOS 腿不走 GStreamer 插件路径，未加步骤。
- 验证 run 走的是 workflow_dispatch（`nightly=false`）：该 workflow 的 nightly-release 条件对 dispatch 一律放行（commit f2c10e7「publish rolling nightly on manual dispatch too」），所以滚动 `nightly` 预发布已随本 run 更新到 254f5c9（`--prerelease --latest=false`，单一滚动 Release，无版本号 tag；releases 列表仅 `nightly`，tags 仅 `nightly`）——属允许的 nightly 交付面，**未打任何版本号 tag、未建正式 Release**。
- 第二个提交 `3bbb4eb`（`ci: correct dispatch comment in desktop package workflow, log gstreamer prefetch`）：workflow 头部注释与 `nightly` 入参描述自 f2c10e7 起就与行为不符（写着"手动触发只出制品,不建 Release"，实际 dispatch 同样更新滚动 nightly、入参已无作用），按文档对账口径改成实况；并在 sandtable `todo.md` 已完成段落账。只改注释/描述字符串 + todo 一行，actionlint 仍只有原有 3 条 SC2012，**未再 dispatch 打包验证**（无行为变化）。
- ci.yml（push 触发的主 CI）对 `254f5c9` 的 run 46584929292 仍是红，与本次改动无关、本单未处理：`test` 腿 Clippy `doc_lazy_continuation` 在 `crates/sandtable-cli/src/xlsx.rs:21-22`——这是 main 上自 18d38fd0（11-28）起就有的预存红，本机 sandtable checkout 里该文件有兄弟席未提交的修改（把 `+ row number` 改成 `and row number`，正是去掉嵌套列表标记的修法），按红线未动；`桌面无头冒烟` 腿那次在「安装 wasm-pack」步骤 `curl: (22) … 618` 失败（同一类 GitHub release 资产下载抖动，已单独 rerun 该 job，被下一次 push 的 concurrency 取消，由 3bbb4eb 的 run 46586828665 重跑覆盖，见 06-ci-main-runs.txt）。
- 本机 sandtable checkout 的无关脏面 `crates/sandtable-cli/src/xlsx.rs`、未跟踪 `.claude/` 未动；两次 commit 只含 `.github/workflows/desktop-package.yml`（+32 / +4-3）与 `todo.md`（+1）。
