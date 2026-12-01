# IROH-006 · exec 大载荷：raw 字节端到端 + 超 256 KiB 分片/gzip 而非截断 — 验收

单：j1796095212fleetd（任务书 ~/.hermes/cache/scratch/tasks/IROH-006.md，P3）。代码 03d10f7（主体）+ c8a1047（往返封顶）；旗舰与 work-runner 最终均跑 `0.1.0+gc8a1047`（after.log §8 复验）。

## 改动面（03d10f7 + c8a1047）
- `crates/core/src/hostexec.rs`：`RunOutcome` 新增 `stdout_raw/stderr_raw/stdout_cut/stderr_cut`，`from_raw`；排水改 `read_capped`（每流 `OUTPUT_CAP_BYTES` = 64 MiB，超限只标记、继续排水不阻塞子进程）；文本面仍 `clean_text(lossy)`。
- `crates/core/src/iroh_proto.rs`：`ExecResult.frag: Option<StreamFrag{enc,stdout_len,stderr_len,chunks}>`、`PayloadEnc{Identity,Gzip}`；`to_frames()`：JSON ≤ 256 KiB 单帧且与旧形状逐字节相同，否则头帧（流字段置空、`truncated=true`、带 frag）+ `chunks` 个 ≤ 256 KiB 块帧承载 `stdout‖stderr` 原始字节，gzip 仅在更小时用（`GZIP_MIN_BYTES` 16 KiB 以下不试）；`reassemble()` 严格校验块数/总长/gzip 膨胀（`.take(limit+1)`）。依赖 `flate2`（rust_backend）。
- `crates/scheduler/src/iroh_face.rs`：accept 侧在 `spawn_blocking` 里建帧、同一条流按序写头帧与块帧、**最后才 `finish()`**（原 `write_frame_bytes` 每帧 finish，第二帧必败——单测抓出）；dialer `read_result` 先按声明尺寸校验块数上限与 256 MiB 总帽再分配；c8a1047：`exec_remote` 整个往返以 `req.timeout()`+60 s 封顶（`exec_remote_bounded` 显式给预算），对端发完头帧停摆 → 报错不悬挂；审计 `describe` 带 `stdout_bytes/stderr_bytes`，文本每流 `AUDIT_TEXT_CAP` = 1 MiB 带标记。
- `src/main.rs` exec CLI：plain 模式 stdout/stderr 写**原始字节**，`exit=… elapsed_ms=… via=… truncated=…` 状态行移到 stderr（`> file` 逐字节落盘）；`--json` 加 `stdout_b64/stderr_b64`。
- `crates/mcp/src/mcp_server.rs` `iroh_exec`：文本每流 `MCP_TEXT_CAP` = 256 KiB，加 `stdout_cut/stderr_cut/stdout_len/stderr_len`，标记指向 CLI `--json`。
- 文档：`docs/design/remote-exec-frame.md` 头注（IROH-006 实装对账段）、`docs/design/iroh-transport.md`（exec.res 实际形状 + 大结果口径）、`docs/architecture.md` exec 行。

## 验收项逐条
| 任务书验收项 | 结果 | 证据 |
|---|---|---|
| 单测：分片往返 2 MB 含非 UTF-8/NUL | 通过 | `exec_frames_carry_huge_streams_whole`（4 MiB+1 MiB gzip 路径）、`exec_frames_keep_bytes_that_are_not_utf8_whole`（1 MiB+256 KiB 不可压 → Identity 分块，逐字节相等；100 KiB 周期字节内联无 frag）|
| gzip 取/不取 | 通过 | `encode_payload_picks_gzip_only_when_it_is_smaller` |
| 短传/超膨胀/长度不符报错 | 通过 | `reassemble_refuses_short_transfers_and_lying_headers`（块少/块多/identity 长度不符/gzip 炸弹/垃圾 gzip）|
| 老 dialer 视角 | 通过 | `old_dialer_reads_a_fragmented_header_as_a_cut`（只见头帧：`truncated=true`、流空）|
| hostexec 泵帽 + 非 UTF-8 raw | 通过 | `read_capped_keeps_the_head_and_drains_the_rest`、`from_raw_keeps_the_exact_bytes_beside_the_text`、`run_dur_in_keeps_non_utf8_output_as_bytes` |
| scheduler loopback 3 MB | 通过 | `exec_roundtrip_carries_streams_past_the_frame_cap_whole`（3 MiB 不可压 + 300 KiB 文本经 `exec_roundtrip` 逐字节相等、`truncated=false`、`frag=None`）|
| exec_local 300 KB / 非 UTF-8 | 通过 | `exec_local_keeps_big_and_non_utf8_output_whole`（405264 B、5264 行；`a\xff\xfe\x00b` raw 精确）|
| 对端发头帧后停摆 | 通过 | `exec_remote_gives_up_on_a_peer_that_stalls_mid_result`（假 accept 面只写头帧不 finish；600 ms 预算内报 `no whole result`）|
| MCP 文本帽 | 通过 | `cap_text_keeps_short_text_as_is`、`cap_text_cuts_on_a_char_boundary_and_points_at_the_cli`（3 字节码点跨帽边界）|
| `cargo test --workspace` 绿 | 通过 | `workspace-tests.log` @ c8a1047（core 196 / scheduler 120 / mcp 9 … 全绿，rc=0）|
| 实弹 flagship→work-runner 10 MB sha256 相等、truncated=false | 通过 | after.log §1：`f915814f…db1d110` 两侧一致，`{"exit":0,"truncated":false,"elapsed_ms":218}`，3.2 s 墙钟 |
| plain 重定向逐字节相等、头行在 stderr | 通过 | after.log §2：`cmp` 一致 10485760 B；stderr = `exit=0 elapsed_ms=218 via=direct truncated=false` |
| 全字节文件 sha 相等 | 通过 | after.log §3：`27783e87…bdbae0` 一致（修前只回 3 字节）|
| 405 KB 文本不截断 | 通过 | after.log §4：sha `4040f42b…23034b` 一致，`stdout` 文本 405263 = 405264 − 尾换行 |
| 修前证据 | 已记 | `before-prepare.log`：10 MB `truncated=true` 76478 字符；全字节文件回 3 字节；405 KB `truncated=true` 101315；旧 oplog 18.8 MB |

## 读者面实弹（after.log §5–§7）
- 小结果形状不变：`{"stdout":"hello-iroh","stderr":"boom",…,"truncated":false}` 多出 `stdout_b64/stderr_b64`；plain 模式 stderr = 状态行 + `boom`。
- MCP `iroh_exec`（stdio 实调）：405 KB → `stdout_cut=true, stdout_len=405264`，尾部标记「text cut at 262144 of 405263 bytes; … --json」；全字节文件经 MCP → `stdout_len=102400`、`stdout_cut=false`。
- 目标机审计：同一 10 MB exec 的 oplog 修前 `242.log` 18,804,590 B → 修后 `249.log` 1,048,937 B，头行带 `stdout_bytes=10485760`，标记「audit text cut at 1048576 bytes; 17755769 more bytes not recorded」。
- 最终构建 c8a1047 复验（after.log §8，口 53243）：10 MB sha 一致、全字节 sha 一致、plain 模式 `printf 'a\377\376\000b'` 经 `od -c` 见 `a 377 376 \0 b \n` 原字节，stderr = 状态行 + `err`。

## 兼容性
- 新 dialer ↔ 老 accept：老 accept 只发单帧，`frag` 缺省 → 直接读。
- 老 dialer ↔ 新 accept：大结果读到 `truncated=true` + 空流（与修前「截断」语义一致，不会拼出半个结果）；小结果逐字节相同。
- rollout 顺序：work-runner（accept 侧）先 `fleetd update --host work-runner --restart`，再 `systemctl --user restart fleetd`（旗舰）；旗舰重启后 UDP 口变（45469→58014），`--addr` 提示要重读。

## 不做（任务书边界，照旧）
不改 ALPN / ExecRequest，不动 hb 面与 IROH-007 pin 语义，不做能力协商、不做流式。
