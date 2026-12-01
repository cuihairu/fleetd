# Fleet 看板 2.0 设计分析（用户 2026-11-30 需求整理）

## 用户需求原话归纳
1. **双模式看板**：任务模式（从任务角度整体进度）+ 机器模式（单机视角，看一台机器上的状态）
2. **workbuddy 手机模式**：手机上看具体哪台机子的情况
3. **模型中心**：自己添加模型（各种 coding plan）
4. **技能管理**：席位技能的登记/管理
5. **定时任务**：管理 cron/job
6. **任意电脑的 agent 都能通信**（跨机通信）
7. **Tray 集成**（只做 Windows，macOS 先不做）：tray 右键打开看板，可切换"本机看板"和"全局看板"

## 可行性分析（逐项）

### ① 双模式看板 ✅ 可行（改现有 dashboard-002）
现有看板五区块（机器矩阵/队列管道/席位实时/i18n/异常）是"任务模式"雏形。
- **任务模式**：以 task 为行（id/repo/状态/席位/耗时/证据），支持按 repo/状态/来源过滤——数据源 `/v1/fleet/summary`+queue list 已有
- **机器模式**：以 host 为页（单机：CPU/内存/磁盘水位、上面跑的席位及其 token/spinner、在跑任务、tool 能力 caps、在线状态）——数据源 host facts+resources+seats，已有；补一个 `/v1/host/<name>` 聚合端点
- 切换器：页头 Tab（任务视图/机器视图），机器视图点矩阵任一机器下钻

### ② 手机模式（workbuddy）✅ 可行（响应式已有 375px 断点）
- 手机默认进机器模式精简版：选一台机→看水位+在跑任务+席位
- 无需单独 App，同一页面按 UA/视口自适应；掌上交互（大按钮/单列布局）

### ③ 模型中心 ⚠️ 可行但分两步
- **第一步（配置面）**：看板页展示已配渠道（bifrost/litellm 的 providers+models，读 gateway-fleet fleet.yaml+bifrost /api/providers）+ "添加模型"表单→写入 fleet.yaml materials/bifrost virtual-key 配置（经 fleet-apply 校验）
- **第二步（额度面）**：等 Bifrost 密钥解锁（PERSONA_CONNECT_TOKEN）后接 LIMITS 探针（deepseek/moonshot balance、codex 窗口）
- coding plan 类（Claude Pro/Codex plus 等）本质是"渠道+配额窗口"，用 virtual-key 的 budgets/rate_limits 表达

### ④ 技能管理 ✅ 可行
- 数据源：~/.claude/skills/（Hermes）+ 各仓 .claude/skills/（席位）+ SEATKB（席位知识库）
- 看板页：技能清单（名字/描述/归属席/最近使用）；管理操作=增删改走文件系统+git（MCP ops 工具已可写文件）

### ⑤ 定时任务 ✅ 可行
- 数据源：~/.hermes/cron/jobs.json（Hermes cron）+ fleetd jobs 表
- 看板页：任务列表（名字/schedule/最近跑/下次跑/enabled）+ 启停/立即触发（走 cronjob_manage 同源 API）

### ⑥ 跨机 agent 通信 ✅ 已有（不用新做）
- fleetd serve 的 MCP+HTTP 就是这个面；任意机器 agent 已可通过 fleetd host run / queue submit / MCP ops 跨机操作
- 缺的只是把"通信面"暴露进看板（比如从看板直接给某席发消息=queue submit 的 UI 化）

### ⑦ Windows Tray ✅ 可行（fleetd 仓已有 crates/tray！）
- 仓库现状：`crates/tray/src/main.rs` 存在（Windows tray 原型已有代码）
- 方案：tray 常驻托盘→右键菜单：
  - 「打开看板」→ 默认浏览器开旗舰看板裸根 `http://<flagship>:<port>/`（地址 `FLEETD_FLAGSHIP_URL` > `dashboard.conf` > 本机 loopback；旗舰上就是本机 serve，server 端自知 host 身份，**不需要 host 参数**）
  - 历史：2026-11-30 曾是「打开本机看板」(`127.0.0.1:<port>`)+「打开全局看板」两项，2026-12-01 TRAY-MENU-DEDUP（用户令「面板重复」）合并为一项——旗舰上三项全是同一份 serve，船上两项是同一份数据的两个皮；结构由 `crates/tray/src/menu.rs` 纯函数钉死（状态行 | — | 打开看板 | — | 退出 fleetd）
  - 仅"远程指定某台机器"的场景才需要 `?host=<name>`（如从手机看 cuihaitao）；tray 菜单项不带参数
  - 「席位状态」「队列概览」等快捷项（可选二期）
- 本机看板 vs 全局看板：同一个 serve 的页面，URL 参数区分（本机模式锁定 host=自己；全局=flagship 上的 serve）；tray 只开旗舰那一个
- Windows 打包：现有 cargo-wix/nightly 管道复用
- macOS：明确不做（用户令），代码里留 cfg(windows) 门

## 架构判断

**单页应用+双视图+URL 路由**（dashboard-002 的演进，不推翻）：
- 前端：现有内联 HTML/CSS/JS 加 Tab 切换+视图组件化（零构建链原则不变）
- 后端：serve 补 3 个只读端点（/v1/host/<name>、/v1/models、/v1/cron）+1 个 webhook（已派 WEBHOOK-001）
- tray：crates/tray 激活（Windows only），菜单两项开浏览器 URL
- 模型/技能/定时三页数据源都是现成的 JSON 面，看板只是渲染+操作转发

## 实施批次（建议）

| 批次 | 内容 | 依赖 |
|---|---|---|
| DASH-3a | 双模式视图+机器下钻+手机精简版 | RES-DISCOVER(host caps 数据更全后更好看) |
| DASH-3b | 模型中心页(配置面)+技能管理页+定时任务页 | Bifrost 密钥解锁额度面 |
| TRAY-001 | Windows tray 双入口(本机/全局) | DASH-3a 完成；crates/tray 激活 |

## 红线
- 零构建链（内联 HTML/CSS/JS，不引前端框架）
- 大文件红线（单文件≤2000 行）
- macOS tray 不做（cfg(windows)）
- 凭据不入前端（模型中心只显 masked）

## 补充：全局看板的数据面实测（2026-11-30）

用户要求"全局看到机子的 CPU/内存/硬盘/任务队列"。实测 serve 现有端点**全部具备**，无需新后端：

| 需求 | 现成端点 | 实测返回 |
|---|---|---|
| CPU/内存/硬盘/水位门 | GET /v1/load | hosts[]: cpu_pct/mem_pct/disk_pct/gate(open\|slow\|paused\|frozen)/age_secs |
| 机器清单/OS/slots | GET /v1/machines | id/channel/os/executors/tags/slots/procs/running/queued |
| 路由决策（via 徽章，IROH-005） | GET /v1/routes | self/generated_at/hosts{host: direct\|relay\|local\|down}，与 `fleetd iroh status` 同一决策 |
| 任务队列 | GET /v1/queue | active[] (id/repo/status/claimed_by/dedup_key/evidence_path...) |
| 席位态 | GET /v1/fleet/summary | seats[] (status/current_tag/updated_at) |
| 在途/版本 | GET /v1/status | in_flight/version |

**全局看板布局建议**（任务模式顶部）：机器资源矩阵（每机一卡：OS+在线+CPU/MEM/DISK 条+gate 徽章+在跑/排队数），下接任务队列管道+席位实时+异常区。机器视图点卡片下钻（/v1/host/<name> 补端点聚合）。

**必须处理的数据时效**：实测 /v1/load 中远程机 age_secs 达 8437（2.3h 前采样），dev 磁盘 99% frozen 是旧数据——
①每张资源卡显示"采样于 X 秒前"，>600s 标灰+提示"数据陈旧"；②LOADGUARD 远程采集间隔（300s）若因机器离线未更新，看板如实标陈旧而非显示假实时值。

**前端技术栈变更**（用户 11-30 令）：界面复杂度已超内联 HTML 承载范围——DASH-3a/3b 改用 Vite+React 构建静态产物、fleetd serve embed（运行时仍单二进制、零新依赖，静态资源构建期产出）；保留双视图+URL 参数+tray 联动设计。设计红线"零构建链"作废，替换为"运行时单二进制、构建期 Node 工具链"。
