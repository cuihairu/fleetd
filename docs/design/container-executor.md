# 容器 Executor 接口草案（EXECUTOR-003 设计面）

状态：**设计稿 + 代码桩**（2026-12-05，fleetd-gw 席）。本单只落接口与
测试桩，不实弹——实弹半张（镜像构建、`route_executor` 翻闸、seep 或
fishpond 单席位跑一张单）留给试点票。

## 现状与缺口

EXECUTOR-001 落了 executor 维度：seats 表 `executor` 列（tmux/container/
native/vm/stream，默认 tmux）、`route_executor` 派单路由（container/vm/
native=显式占位报错）。但「环境」还没有统一的调用面——读面直接点名
tmux 自由函数（`tmux_session_alive` / `tmux_pane_capture` / 
`tmux_paste_buffer`），stream 席位走自己的 channel 面。第二个环境要接
进来，缺的是：

1. 各环境共同的操作面（trait），让调用方不再点名 tmux；
2. 容器环境的进程/挂载/镜像设计；
3. 可脱离 docker 守护进程测试的桩。

## SeatExecutor trait（已落码 `fleetd_core::executor`）

仿 `agent::registry` 的插件形状（`Box<dyn Agent>` 先例）：

```rust
pub trait SeatExecutor: Send + Sync {
    fn kind(&self) -> Executor;
    fn alive(&self, seat: &str) -> Result<bool>;              // 环境不可达=Err，绝不假报 down
    fn capture(&self, seat: &str, lines: Option<usize>) -> Result<String>;
    fn feed(&self, seat: &str, text: &str) -> Result<()>;     // 多行安全由 impl 负责
}
pub fn registry(executor: Executor) -> Box<dyn SeatExecutor>;
```

范围刻意窄：`alive` / `capture` / `feed` 是现有调用点（presence 探活、
attach 快照、send/paste 写面）真正共用的三个操作。**fire 与三层斩的
stop 暂不进 trait**——两者签名带台账连接与回报回调，core trait 现在
吸收不诚实；试点落位时按环境接线（见下文映射表）。

现有实现：

| impl | 位置 | 行为 |
|------|------|------|
| `TmuxExecutor` | `executor.rs` | 委托既有自由函数，单一事实源 |
| `ContainerExecutor` | `container.rs` | argv 构造器真实可用，守护进程面显式 not-wired |
| `UnimplementedExecutor` | `executor.rs` | native/vm/stream=登记事实，显式报错（同 `route_executor` 契约） |
| `StubExecutor` | `executor.rs` | 测试桩：罐头答案 + 调用序列记录，无 tmux/docker 可测 |

## 容器面设计：宿主编排回合（关键选型）

容器席位**不在容器里跑常驻 agent**。fleetd 每回合起一条

```
docker run --rm -i --name <seat> --workdir /workspace \
  -v <workdir>:/workspace -v <channel>:/channel \
  -v <cred>:...:ro -e FLEETD_SELF_HOST=<seat> \
  <image> claude -p --output-format stream-json
```

prompt 走 stdin（绝不 argv——前导横杠坑 2026-12-04 实捕），无 `-t`
（JSONL 流走管道，tty 会毁流），读 stdout 与 `run_one_turn` 同构。

**为什么**：transcript 仍由宿主从 JSONL 流写、stop 事件仍由宿主在进程
退出后合成（与 tmux Stop hook 字节兼容）——`SEAT-CHANNEL-STREAM` 的
整条链原样复用，容器只是 agent 进程的沙箱。验收点名的「Stop hook /
transcript volume 链完整」由此成立：channel 目录 bind-mount 即卷链证明。

### 挂载约定（容器内路径固定，agent 侧工具零配置）

| 容器路径 | 宿主 | 权限 | 用途 |
|----------|------|------|------|
| `/workspace` | 席位 workdir（repo checkout） | rw | 工作区 |
| `/channel` | `~/.fleetd/channels/<seat>` | rw | 通道/transcript 卷链 |
| `/creds/<name>` | 凭据文件（`.claude.json` 等） | ro | 凭据挂载 |

### 镜像矩阵（缺省兜底，任务声明优先）

镜像优先级：任务书 `env-runtime: container@<image>`（D-14 EnvSpec）>
席位登记镜像（试点加列）> 语言族缺省：

```
rust → fleetd/seat-rust:pilot    go → fleetd/seat-go:pilot
node/ts → fleetd/seat-node:pilot python → fleetd/seat-python:pilot
```

钉版 tag、禁 `latest`（D-14：容器 runtime 的 tools 必须可复现）。
`:pilot` tag 由实弹半张构建落定——Go/TS/Rust/Node + claude CLI 预装。

### 生命周期映射

| 操作 | 容器面 | tmux 面（对照） |
|------|--------|----------------|
| 探活 | `inspect -f {{.State.Running}} <seat>`，答按 stdout 解析（容器缺失≠守护进程挂，两种 Err） | `has-session`（`tmux_session_alive`） |
| 起回合 | `run --rm -i …`（上式） | pane 内 claude 常驻 |
| 送 prompt | 回合 stdin | `paste-buffer -p` |
| 停（三层斩容器侧） | `stop <seat>` 宽限；`--hard` 用 `kill`（SIGKILL） | `kill-session` |
| 读面 | 宿主侧 transcript tail（**不是** `docker logs`） | `capture-pane` |

容器名=席位名（一席一容器，约定）。`exec -i` 保留给活席诊断。

## 边界（不做，与票面一致）

- Windows 席维持 tmux（容器面 unix 试点）；
- native/vm 不动（`UnimplementedExecutor` 显式占位）；
- stream 席位保持既有 channel 面（它是 trait 的第一个对齐目标，接线
  随试点）；`route_executor` 本单**不翻闸**——container 仍是显式占位
  报错，翻闸=实弹半张的第一步；
- 数据卷（D-14 DataSpec `data-volume`）挂载点接口已留（`ContainerSpec`
  可扩），本单不实现——产物蒸发防线照 D-14 由派单闸把守。

## 实弹半张清单（试点票开工顺序）

1. 构建 `:pilot` 镜像 ×4（claude CLI + 工具链预装，钉版）；
2. `ContainerExecutor` 守护进程面接真（探活/stop/run），`route_executor`
   翻 container 闸；
3. seep 或 fishpond 单席位登记 executor=container，跑一张单；
4. 验收=容器席完成一张单 + Stop hook/transcript 卷链完整（stop 事件
   进账、transcript 落 channel 目录）。
