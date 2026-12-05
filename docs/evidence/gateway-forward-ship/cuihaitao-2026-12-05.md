# GATEWAY-FORWARD-004 — cuihaitao（Windows）三件套验收（2026-12-05）

前提：船 serve 已由 IROH-HB-CHT 复活（Windows 服务 FleetD RUNNING @ g29c1619 ≥ c689dd8 免升级，
FLAGSHIP_URL 机器 env，旗舰 pin 在账）。gateway face = 船 127.0.0.1:8081 → ship serve iroh 隧道 →
旗舰 gateway face → Bifrost。

方法：`ssh cuihaitao "powershell -NoProfile -EncodedCommand <b64>"`（脚本 UTF-16LE→base64）；
VK 只走 ssh stdin（脚本首行 `[Console]::In.ReadLine()`），零 argv / 零日志 / 零落盘 / 零本文件。

## 腿① VK 隧道 /v1/models — PASS

船本地 curl（带 x-bf-vk）`http://127.0.0.1:8081/v1/models` → **HTTP=200 完整模型列表**（两轮）。
Bifrost 侧独立核对：本机 200、docker Up healthy —— 链路每一环都活。

## 腿② 流式 chat — PASS

POST /v1/chat/completions（stream:true）→ **curl rc=0、30 行输出、多条
`data: {"object":"chat.completion.chunk",...}`**（deepseek/deepseek-flash，extra_fields.routing_info
可见 provider/key，chunk_index 0..N 连 reasoning delta 流回）。

- 坑①：PS 5.1 原生参数引号吃掉 `-d '{"..."}'` 的内嵌双引号 → 400 Invalid request payload；
  修 = `Set-Content -NoNewline` 落临时 body 文件 + `curl.exe --data-binary "@$f"`，用后删。

## 腿③ stop 30s 拒连 / start 恢复 — PASS

Windows 语义：serve = 服务 FleetD（非计划任务、非 systemctl）。

- `Stop-Service FleetD` → `(Get-Service FleetD).Status = Stopped` → **t+3s 直连探针 http=000 rc=7
  （拒连，远小于 30s）**，t+3s 复测同。
- `Start-Service FleetD` → 25s 后 Running → 探针 **HTTP=200**（VK 认证原样有效）。
- 恢复后旗舰 journal `LOAD cuihaitao cpu=31.0 … gate=OPEN`（18:08:59）＝心跳/采样复活。

- 坑②（关键）：船 PowerShell 会话带 **`HTTP_PROXY=http://127.0.0.1:7897`** —— 未加 `--noproxy` 的
  探针全走本机代理：stop 期间看到的 502 是**代理替 8081 回的**（拒连被代理吸收，假阴性）。
  验收探针一律 `--noproxy '*'` 才见真语义。

## 如实偏差

1. 腿①② 的 200/chunk 走了船本机代理一跳（7897→8081→隧道→旗舰→Bifrost，后三环不变）；模型列表与
   SSE chunk 只能由 fleetd face + Bifrost 产出，链路判定不受影响。抖动窗内直连探针 rc=7（见下条），
   直连 200 数据点未捕到。
2. 验收窗口船网络（ZT/iroh 隧道）剧烈抖动：多次观察到 ship face listener 关（直连 rc=7）→ 心跳/探针
   成功后自动重开（scheduler/gateway.rs：3 次拨号失败只关监听、probe 成功重开＝自愈语义），
   502→200 循环与抖动窗吻合。该自愈属设计内行为，非本次改动。
3. ssh 会话两次中途断（输出通道死、脚本服务端继续跑完）：stop/start 循环实际完成，事后核
   `svc-now: Running`；教训＝远程破坏性脚本必须自带状态回读，不能信输出通道。
4. 旗舰侧 16:59:15 发生 iroh face 首例死亡（accept loop 退出、无自愈，手动 restart 恢复），独立事件，
   证据 docs/evidence/dash-truth-001/iroh-face-death-169915.md；自愈补法已登记 todo IROH-FACE-HEAL。
   另发现 relay HTTP 心跳面 pull 分发死路（token 从未设置），登记 todo RELAY-PULL-TOKEN。

## 证据行摘录

- 腿①：`HTTP=200`（模型列表，两轮）
- 腿②：`body-len: 120` / `curl-rc: 0 lines: 30` / 多条 chat.completion.chunk
- 腿③：`svc-stopped: Stopped` → `t+3s http=000 rc=7` ×2 → Start → `svc-after: Running` →
  `post-start http=200`；旗舰 journal `LOAD cuihaitao … gate=OPEN`
- VK 全程 ssh stdin，未进 argv/日志/本文件。
