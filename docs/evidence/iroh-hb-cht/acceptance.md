# IROH-HB-CHT · cuihaitao 船侧 iroh liveness 实弹接入 — 验收

单：j1796096288fleetd（任务书 iroh-hb-cht-task.md，src=user pri=1）。代码 09f7d5a（route 事实）；旗舰跑 `0.1.0+g09f7d5a`；cuihaitao 船 `0.1.0+gb01b1e2`（已含 IROH-HB-PERIODIC，无需升版）。

## 做了什么（按任务书顺序）
1. **旗舰 pin**：`fleetd iroh trust cuihaitao f482ca246bc22ad828f8cd106a9008615919a9673a7fc564384169281bfe0ccd` → `pinned cuihaitao -> f482… (1 name)`。走账本面（任务书允许的替代路径）：生产 fleet.toml **未动**，旗舰无需为此重启。`fleetd iroh status` 出现 cuihaitao 行（初始 via=down，pin 本身不冒充目击）。见 `flagship-pin.log`。
2. **船侧 env 注入**（全部经 `fleetd host run|ps1 cuihaitao …`，零手写远端脚本）：`C:\Users\admin\.fleetd\fleetd-run.bat` 在 serve 行前加
   ```
   set FLEETD_SELF_HOST=cuihaitao
   set FLEETD_FLAGSHIP_URL=http://192.168.5.188:3790
   set FLEETD_IROH_TRUST=coding=a9f645a40f7955baab13a25eeeb1d33b3da74d5528707c50352012d377aa5ffd
   ```
   `FLEETD_IROH_TRUST` 的键=船对旗舰的称呼（parse_pins：`host=<id>` 对，host 是本地台账里该对端的名字，旗舰 fleet.toml name=coding）；值=旗舰 EndpointId。原 bat 两行备份为 `fleetd-run.bat.bak-pre-hb`（回滚=Copy-Item 回去 + Stop/Start 任务）。`Stop-ScheduledTask FleetD` 干净停掉 SYSTEM serve（pid 18228，无残留），`Start-ScheduledTask FleetD` 起新 serve pid 36072（session 0，12:11:18）；session 1 的 `fleetd tray`（pid 37068）未动。见 `ship-side.log`。
3. **顺带修 route 事实（09f7d5a）**：pin 后首拍落地，`iroh status` 却显示 via=relay——`route_state::facts_with` 的可达事实只认 infra-watch，而 `infra::REGISTERED_HOSTS` 是硬编码表（local/work-runner/imac），cuihaitao 永远不在里面。改：窗口内的 pinned 行 liveness 戳 = 机器应答了直连 QUIC dial（relay 未部署，IROH-003 待做），同时算 agent_seen 与 infra 可达；新增单测 `a_fresh_iroh_stamp_counts_as_reachable`（未 heard → down、戳新鲜 → direct、出窗 → down；infra-watch 路径 wr1/wr2 不变），scheduler 121 绿。旗舰 `systemctl --user restart fleetd` 后两面都 direct。via 只用于展示（events.rs /v1/host、main.rs status），不影响任何传输选择。

## 验证（任务书 3 条，全部实测）
| 条目 | 结果 | 证据 |
|---|---|---|
| cuihaitao run-log 出现 iroh hb 周期日志，无报错 | 通过 | ship-side.log：`fleetd iroh face: 1 pinned peer(s) from config/env`、`listening as f482… bound=[0.0.0.0:53687, [::]:53689]`、`fleetd iroh liveness: cuihaitao -> http://192.168.5.188:3790 every 120s (retry 15s)`、`fleetd iroh liveness: cuihaitao -> flagship up (79 ms)`；error/fail/panic 零命中。后续拍按设计只在状态变化时打日志（无报错=安静）。 |
| 旗舰 iroh_endpoints.cuihaitao last_seen_at 刷新 | 通过 | flagship-seen.log：30s 采样，last_seen_at 1796098759(12:19:19) → 1796098879(12:21:19)，步长 120s，期间 via 恒 direct；此前实读 1796098278(12:11:18) → 1796098519(12:15:19) → 1796098639(12:17:19) 同样 120s 一拍；pin 当时 last_seen_at=0，每一戳都是 hb 写的。 |
| 旗舰 `fleetd iroh status` cuihaitao via=direct | 通过 | flagship-pin.log：`cuihaitao  f482ca246bc2…  direct`（09f7d5a 前 relay，见上 3）。 |
| 旗舰 /v1/routes cuihaitao via=direct | 通过 | flagship-pin.log：`{"hosts":{"cuihaitao":"direct",…,"work-runner":"direct"}}`；route-state.json `cuihaitao: direct since 1796098587`。 |

## 观察（不在本单范围，如实记）
- 船 serve 的 `job queue-snapshot: exit=1` / `job load-sample: exit=1` 在改动前就每分钟刷（SYSTEM 账户下 HOME/账本路径问题，疑与 serve 以 SYSTEM 跑有关），与 liveness 无关，未动。
- 旗舰重启会换 UDP 口，船侧每拍 `GET /v1/iroh` 重新发现，本单旗舰重启 3 次（c8a1047/09f7d5a）期间无失拍。
- todo.md 新增 `- [ ] IROH-HB-CHT` 一行（未勾，按任务书由编排方勾），IROH-HB-IMAC 原条目未动。同款 env 注入法对 imac 的适用性：imac 是 `service install` 的 Windows 服务而非计划任务，env 要走服务注册表/`service install` 参数，仍是 IROH-HB-IMAC 的事。
