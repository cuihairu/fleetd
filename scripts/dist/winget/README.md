# winget manifest 模板（DIST-SH-WINGET ③，红线内模板稿）

**状态：模板，未发布。** 两道闸都在用户手里：

1. **仓库未定**：manifest 进 `kilo-fleetd/fleetd` 还是 `cuihairu/winget-pkgs`
   的 `manifests/c/cuihairu/fleetd/` 子目录，等用户拍板（2026-12-04 记录）。
2. **版号红线**：正式版产物（版本号 tag + Release）只能由用户给出并触发
   ——winget manifest 的 `PackageVersion` 必须与 Release tag 一致，所以
   模板里是 `X.Y.Z` 占位，发布脚本在用户给定版号后替换。

## 发布流程（闸开之后）

1. 用户给版号 vX.Y.Z，正式 release 跑出 `fleetd-windows.zip`
   （fleetd.exe + tray.exe + SHA256SUMS-windows.txt）。
2. 复制本目录三个 yaml 到所选仓库
   `manifests/c/cuihairu/fleetd/X.Y.Z/`，`X.Y.Z` 按版号替换。
3. installer.yaml 里三处 sha256 用 release 的 SHA256SUMS-windows.txt 实值
   填入（zip 与内层 exe 各一处，见注释）。
4. `winget install --manifest .` 本机验证（⑥ 干净 Windows 验收的
   manifest 半张），再提 PR/推送所选仓。
5. `winget source update && winget install cuihairu.fleetd` 端到端复验。

## 模板对应面

- installer：zip 静默解压（NestedInstallerType: portable，免 EXE 包装器；
  winget portable 不支持 post-install 命令，`fleetd.exe install-service`
  的提示写进 locale 的 release notes / 文档，不由安装器执行——Windows
  服务面走 `install.sh` 的 linux 对应路径或手工 `sc create`，与
  c0716f1 修正后的 binPath 形状一致）。
- zip 内层相对路径按 windows.yml 产物布局（根层两个 exe）。
- 升级链：后续版本加新 `<version>/` 目录 + InstallerSha256 更新即可；
  卸载=portable 清理（zip 解出来的文件被 winget 登记）。
