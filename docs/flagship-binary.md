# 旗舰二进制定路径（FLAGSHIP-PATH-001）

旗舰的**生产二进制**住在一个固定路径上，全舰的多条常驻线都指着它：

```text
/home/cui/workspaces/fleetd/target/release/fleetd
```

这个路径在仓内只有一个字面量来源：`crates/scheduler/src/selfupdate.rs` 的
`FLAGSHIP_BINARY` 常量（与 `LOCAL_REPO` 相邻）。任何新代码需要引用这个路径时，
**引用常量，不要再写一遍字面量**——两个各自手写的字面量迟早漂移。

## 谁依赖这个路径

| 依赖方 | 形态 | 数量 |
|---|---|---|
| systemd 用户单元 `fleetd.service` 的 ExecStart | `~/.config/systemd/user/fleetd.service`（仓外） | 1 |
| fleetd 定时任务的命令路径（taskwatch / queue-snapshot / load-sample / infra-watch / resources probe / queue-archive / review-auto / vitepress-trigger …） | 账本 `jobs` 表的 command 字符串 | ~35 |
| `claude mcp add fleetd -- <路径> mcp`（席位 MCP 注册） | 各席位的 claude 配置 | 每席一处 |

仓外两处（单元文件、jobs 表行）**不能**引用 Rust 常量——它们是运维状态，靠下面的
漂移防护兜住，而不是靠编译期。

## 为什么危险：2026-12-02 事故

每日 03:00 的 `cleanup-build-dirs` 清理脚本按 24h mtime 扫 workspaces 下的
target/ 目录，12-02 03:00:13 把旗舰的 target/ 删了：

- serve 继续跑在已被删除的映像上（`/proc/<pid>/exe` 带 ` (deleted)` 后缀）；
- 15 分钟内所有命令行里点名该路径的 job 全部失败（queue-snapshot 1670 跑 / 1655 ok）；
- serve 一旦重启就**起不来**——ExecStart 指向的文件不存在了；
- 03:15 以同哈希工件放回原路径恢复，零重启。

完整时间线与证据：`docs/evidence/incident-20261202-flagship-binary-swept/`。

## 现有防护（三层）

1. **清理脚本排除**：`cleanup-build-dirs.sh` 与 `disk-sweep.sh` 都已把 fleetd
   检出排除（原件 `.bak-20261202` 保留在脚本旁）。
2. **infra-watch 漂移防护**（本单新增）：`fleetd infra-check` 每轮（5 分钟，
   `fleetd-infra-watch` job）把旗舰二进制当作一个伪主机 `flagship-binary`
   探测——
   - 路径不存在 → down，note 点名路径（单元无法重启、点名路径的 job 全挂）；
   - 有 fleetd 进程的映像带 ` (deleted)` → down，note 报 pid（进程还活着，
     但下一次重启就死）；
   - 两者都健康 → up，note `ok`。
   转换走与真主机相同的去重：只在 up↔down 翻转时写 `infra_down`/`infra_up`
   事件（seat=`flagship-binary`），持续坏不刷屏。
3. **测试钉关系**：`flagship_binary_is_the_local_repo_build_output` 断言
   `FLAGSHIP_BINARY == LOCAL_REPO/target/release/fleetd`，常量之间互相漂移
   会在测试里红。

漂移防护的**已知盲区**：` (deleted)` 标记只在文件被 unlink 后出现（rename 不
出现），且「磁盘映像 ≠ 在跑映像但未 unlink」这种半换血状态探测不到——完整
校验要做哈希比对，5 分钟一轮太重，留给 update 面。

## 根修（阻塞中）

把单元 ExecStart 与生产二进制迁出 workspaces（如 `~/.fleetd/bin/fleetd`，
`update local` 装到那里，target/ 随便删）。**阻塞 = 用户拍板**：要改单元文件 +
`daemon-reload`，属于运维动作，不由代码单擅自执行。拍板后本页与
`FLAGSHIP_BINARY` 常量、伪主机探测一并迁移。

## 运维备忘

```bash
# 看伪主机当前状态（状态文件 ~/.fleetd/infra-watch.json）
grep flagship-binary ~/.fleetd/infra-watch.json

# 看历史上的漂移事件
sqlite3 -readonly ~/.fleetd/ledger.db \
  "SELECT at, kind, note FROM events WHERE seat='flagship-binary' ORDER BY id DESC LIMIT 10;"

# 手动跑一轮
/home/cui/workspaces/fleetd/target/release/fleetd infra-check
```

重建该路径上的二进制时走正规 update 面（`fleetd update local`），不要在主
checkout 里裸 `cargo build --release`——那会把在役生产件换成当前树的构建。
