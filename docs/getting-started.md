# 快速上手

fleetd 把你的机器群组织成一支舰队:一台 **flagship**(主舰/控制中心)+ 若干 **ship**(成员舰)。

## 安装

```bash
# flagship(控制中心)——常驻 serve
fleetd service install      # 写入本机原生服务并启动(含 --http 的 serve)
# service install 已起常驻服务;手动前台调试才需要:
fleetd serve --http --port 3790

# ship(成员舰)——心跳入队,只出站流量
fleetd agent --flagship http://<flagship-ip>:3790 --token <token> --seat <ship-name>
```

> `--hub` 是 `--flagship` 的历史别名,两者等价。

## 派单与观测

```bash
# 给某艘 ship 排任务(下一次心跳即送达)
fleetd relay queue <seat> <task.md> <repo>

# 任意一台机器上看全舰队
fleetd fleet overview http://<flagship-ip>:3790 --follow

# 看单任务数据流
fleetd watch <run-id>
```

## 远程看席位(attach)

席位通道 transcript 存在跑席位的机器上。坐在那台机器前面时
`fleetd seat attach <席位>` 直接读文件;**从任意另一台电脑看**用 `--via`:

```bash
# ① HTTP(推荐):消费旗舰的 SSE 面,与看板同源;-f 实时跟推
fleetd seat attach <席位> --via http://<flagship-ip>:3790 -f

# ② relay:HTTP 到不了旗舰时的兜底——经 iroh relay exec 让旗舰那台
# 机器自己跑一条 seat attach 取回输出;-f 也照转(有界超时,不是流)。
fleetd seat attach <席位> --via relay

# 凭据:公网看板面走 nginx basic auth 时,FLEETD_FLAGSHIP_AUTH 放
# 完整的 Authorization 头(如 Basic <base64>);旗舰 relay token 时
# 直接设 FLEETD_RELAY_TOKEN(自动按 Bearer 发送)。
```

读面只读:attach 看不到席位回合里发生的任何写入,Ctrl-C 只断开
观察,席位回合照跑(serve 只当客户端挂断,和关浏览器标签页一样)。

## Windows 托盘

Windows 版 fleetd 带系统托盘(木色齿轮):

- **空闲**时慢速漂移;**在飞任务越多转得越快**(封顶 0.4 秒/帧,始终清晰可辨)
- 右键菜单:状态行(`fleetd <版本> — <在飞数> 在飞`)、`打开看板`(默认浏览器开旗舰看板,地址取 `FLEETD_FLAGSHIP_URL` > `dashboard.conf` > 本机 loopback;旗舰上就是本机 serve)、`退出 fleetd`。原生「打开面板」与「本机/全局看板」两项 2026-12-01 起合并退役(内容重复,TRAY-MENU-DEDUP;面板代码保留,只是菜单里不再出现)
- `fleetd service install` 同时注册开机自启(ONSTART)+ 登录托盘(ONLOGON)
