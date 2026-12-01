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

## Windows 托盘

Windows 版 fleetd 带系统托盘(木色齿轮):

- **空闲**时慢速漂移;**在飞任务越多转得越快**(封顶 0.4 秒/帧,始终清晰可辨)
- 右键菜单:状态行(`fleetd <版本> — <在飞数> 在飞`)、`打开看板`(默认浏览器开旗舰看板,地址取 `FLEETD_FLAGSHIP_URL` > `dashboard.conf` > 本机 loopback;旗舰上就是本机 serve)、`退出 fleetd`。原生「打开面板」与「本机/全局看板」两项 2026-12-01 起合并退役(内容重复,TRAY-MENU-DEDUP;面板代码保留,只是菜单里不再出现)
- `fleetd service install` 同时注册开机自启(ONSTART)+ 登录托盘(ONLOGON)
