# Gateway Forward — AI 模型请求经 fleet mesh 转发到统一网关

状态: 设计定稿（2026-12-01 用户拍板「先写入文档和 todo.md，然后开始实现」）
关联: iroh-transport.md（传输层）、remote-exec-route.md（路由决策）

## 问题

席位（Windows/mac/任意网络环境的机器）的 LLM 请求目前直连各家 provider。
统一管理的诉求：key/配额/成本/审计单点收口到一个模型网关（Bifrost，
127.0.0.1:8081，已管理 90 模型 + 虚拟密钥 VK 分账 + 限流）。

## 分层方案（两步走）

### Phase 1 — LAN 统一（零代码，配置面）

Bifrost 已监听 0.0.0.0:8081。LAN 内席位 base_url 直改
`http://192.168.5.188:8081/v1`，VK 不变。

### Phase 2 — Mesh 统一（本设计主体，新 gateway 转发面）

任意网络环境（跨网/无 VPN）下，ship 经 iroh 隧道使用旗舰网关。

```
ship 席位 → 127.0.0.1:8081 (ship 本地 fleetd 监听)
         → iroh QUIC 流 (ALPN fleetd/gateway/1, 公钥寻址)
         → flagship fleetd accept → dial 127.0.0.1:8081 (旗舰本机 Bifrost)
```

## 设计要点（定案）

1. **原始字节管道，不碰 L7**。LLM 响应是 SSE 长流，转发面按 TCP-over-iroh
   实现（每连接一条 QUIC 双向流，双向 pump 到 EOF），不解析 HTTP、不缓存。
2. **ship 侧监听 `127.0.0.1:8081`**（默认，`FLEETD_GATEWAY_LISTEN` 可配）；
   只有当 `FLEETD_FLAGSHIP_URL`/pin 的旗舰存在时才启动（ship 无旗舰=不上）。
3. **旗舰侧仅 dial 本机 loopback:8081**（Bifrost 本来就在），不新开对外端口。
4. **并发上限**（默认 16 路，env 可配）：超限返回连接拒绝，防打满旗舰。
5. **零知识保持**：iroh relay 只见公钥头+密文，网关流量不出旗舰。
6. **直连优先**：iroh 自动升级 direct，TTFT 敏感流量不额外加一跳 L7 处理。
7. **故障半径**：旗舰/网关不可达时，ship 网关监听自动降级关闭（不假应答）；
   席位兜底=base_url 切回直连 provider（VK 分发不变，切换是纯配置）。
8. **顺手收 Bifrost 裸奔**：Bifrost 监听从 0.0.0.0 收回 loopback+LAN 白名单
   （部署面操作，不属本 crate 改动，见 todo 项 2）。

## 不做

- 不做请求改写/审计/计费（Bifrost 已有 VK 分账与限流，不重复造）。
- 不做多网关路由/故障转移（单旗舰架构，跟 remote-exec-route 同语义）。

## 验收

1. ship 无 LAN（防火墙挡直连 192.168.5.188:8081）时，席位 base_url 指
   `127.0.0.1:8081` 仍能完成 chat completion（非流式+流式 SSE 各一）。
2. 席位不可见旗舰时（stop flagship serve），ship 监听在 30s 内降级关闭，
   新连接被拒而非挂起。
3. 并发 17 路时第 17 路被拒，前 16 路正常。
4. relay 视角抓包（dev relay 日志）只见 EndpointId+密文长度，无明文请求。
