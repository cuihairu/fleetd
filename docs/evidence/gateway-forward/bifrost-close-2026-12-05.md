# GATEWAY-FORWARD-002/003 — Bifrost 收面：消费者普查 + 收编（2026-12-05）

票面（002）：8081 从 `0.0.0.0` 收回 loopback；LAN 席位先行改 base_url 收编；
VK 仍唯一鉴权；验「LAN 直连不再可达、隧道路径仍通」。
票面假设 LAN 消费者是 cuihaitao/openclaw——**普查证伪**，真实消费者见下。

## 一、消费者普查（bifrost 48h 日志 + 逐机实查）

| 来源 IP | 机器 | 48h 请求 | 内容 | 收编动作 |
|---|---|---|---|---|
| 10.147.19.226 | **imac**（ship, serve 55edef9） | **786** | claude-cli POST `/anthropic/v1/messages` 200 为主 | ✅ 已收编（见二） |
| 10.147.19.166 | **work-runner**（ship） | 0（配置直连但席位闲置 48h） | settings.json 直连 `10.147.19.130:8081` | ✅ 已收编（见三） |
| 10.147.19.248 | **用户个人机**（fleet 无 serve，publickey 拒入） | **98**（今日仍活跃） | claude-cli 2.1.337 messages 200 + Bun 探针 | ⛔ 无法代收编→待用户 |
| 10.147.19.17 | **用户个人机**（同上） | 2 | claude-cli 2.1.334 messages 200 | ⛔ 同上 |
| 10.147.19.241 | **openclaw 箱**（席 disabled） | 11 | claude-cli messages 200×8 + Bun 探针×3 | ⛔ 配置源未找到（见四） |
| 192.168.5.x | cuihaitao | 0 | claude 直连 `open.bigmodel.cn`（settings.json 实查），**不经 bifrost** | 无需收编 |
| 本机各席 | coding | — | 走 `192.168.5.11:8090`（另一网关），不经本机 bifrost | 不涉 |

另有旗舰 gateway 面（001 落地）dial `loopback:8081`，loopback 收面后不受影响。

## 二、imac 收编 ✅

- 前置实查：服务正形 `C:\Users\cui\.fleetd\fleetd.exe serve --service`；
  serve `0.1.0+g55edef9` ≥ c689dd8（gateway face 在）；
  `FLEETD_FLAGSHIP_URL=http://192.168.5.188:3790`（Machine 级）；GATEWAY_LISTEN 空=默认 8081。
- 收编：`~/.claude/settings.json` `ANTHROPIC_BASE_URL`
  `http://10.147.19.130:8081/anthropic` → `http://127.0.0.1:8081/anthropic`
  （备份 `settings.json.bak-gw-20261205`；VK/AUTH_TOKEN 原样未动）。
- 验证（全走船隧道 127.0.0.1:8081 → iroh → 旗舰 → loopback bifrost）：
  `GET /v1/models` **HTTP 200**；真实形状 `POST /anthropic/v1/messages`
  **HTTP 200**。VK 只在机器内存，零落日志。

## 三、work-runner 收编 ✅（顺带拆雷）

- **发现雷**：`~/.fleetd/fleetd`（6b329980…，nightly 通道拉的另一构建）是
  自携带 bundle 形状但 **libpython/runtime 没跟过去**——`--version` 即
  `cannot open shared object file: libpython3.14.so.1.0`。当时 serve 还
  active 是旧进程映像续命，**下次重启即死**（与 KB pit 9-④ 同族）。
- 拆雷（幂等脚本 scp+nohup，防 ssh 断线）：旧件留
  `~/.fleetd/fleetd.broken-nobundle`；整组换成当日容器全链验证过的探针
  bundle（g6ffcee7 ≥ c689dd8，v22 对账）：`fleetd`+`libpython3.14.so.1.0`
  +`runtime/` 三件齐；`env -i --version` 绿。
- 服务重启：`systemctl --user restart fleetd` → active；**8081 在 iroh
  握手完成后才绑**（t+5s 查是 down，t+65s `127.0.0.1:8081 LISTEN`）——
  船面启动顺序坑：重启后必须等 iroh 连上旗舰再验监听。
- 收编：settings.json 同 imac 方式切换 + 备份 `.bak-gw-20261205`。
- 验证：`GET /v1/models` **200**；`POST /anthropic/v1/messages` **200**
  （真实响应体 glm-5.3，全链过隧道）。

## 四、未收编项（如实）

- **openclaw 箱**：消费确认（Administrator 上下文的 claude-cli），但
  Machine/User env、`%USERPROFILE%\.claude\settings.json`、`.claude.json`
  三处均无 ANTHROPIC 配置——配置来自某个启动时注入 env 的进程，箱外
  找不到源。需箱主（用户）指认后收编。
- **.248 / .17 两台个人机**：fleet key 未授权（publickey 拒入）、无
  serve 可搭隧道——只有用户能收编或拍板放弃直连。

## 五、0.0.0.0 → loopback 收面：**BLOCKED（待用户）**

收面程序已备好（docker 重建 `-p 127.0.0.1:8081:8080`），但立即执行会**硬断
三台在用机器的 claude**（.248 今日活跃 98 请求）。票面前置「LAN 席位先行
收编」对这三台不满足。收面后验证清单（待执行）：
1. 本机 `curl 127.0.0.1:8081/v1/models` 200（loopback 保留）；
2. imac/work-runner 隧道 messages 200（收编后主路径）；
3. 从 work-runner `curl http://10.147.19.130:8081/...` 拒连（LAN 直连死）；
4. 旗舰 gateway 面（隧道端）依旧 dial loopback:8081 不受影响。

用户可选：(a) 收编三台后收面；(b) 拍板放弃三台直连即收面；(c) 维持现状。

## 六、003 席位收编清单对账

- imac / work-runner：✅（切换前后证据见上；VK 不变）。
- 直连兜底切回（一行）：`ANTHROPIC_BASE_URL` 改回
  `http://10.147.19.130:8081/anthropic`（imac/work-runner 的
  `settings.json.bak-gw-20261205` 即原样备份）。
- cuihaitao：非消费者（GLM 直连），无需收编。
- openclaw / .248 / .17：见四，待用户。

## 偏差如实

- 票面预设的 cuihaitao/openclaw 收编：cuihaitao 证伪（非消费者）；
  openclaw 配置源未找到。真实主力消费者是 imac（786/48h）——票面没料到。
- 「LAN 直连不再可达」验证未做（收面被阻塞，见五）。
- work-runner 的雷与拆雷过程属本票外发现的生产行问题，已在本票窗口修复，
  故如实并档。
