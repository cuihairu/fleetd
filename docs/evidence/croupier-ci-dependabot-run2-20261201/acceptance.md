# croupier-i18n CI 单（Dependabot run 46578478615 红）— 验收

单：j1796101044croupier-i18n（CI 单，续 j1796099804croupier-i18n）。任务书原文："CI failed on croupier-i18n@4eafc81030b8 (branch main, run 46578478615 `npm_and_yarn in /web for @hono/node-server, @hono/node-server, glob, hono, hono, hono, hono, hono - Update #1742603565`): head failing job: Dependabot. Check the run, fix, push; report the run URL as evidence."

Run URL：https://github.com/cuihairu/croupier/actions/runs/46578478615

## 判定：这张 run 的失败项在它创建时就已经/随后全部修完，不需要新改动

这张 run 是上一单（j1796099804croupier-i18n）push A `4eafc8103`（04:48:49Z）落地后 1 分钟自动起的 Dependabot Updates 动态 run，04:49:13Z 创建、04:51:09Z 结束。它的 error 表两项（01-run-46578478615.log）：

| 项 | run 里的原文 | 真实状态（02-alerts-now.txt） |
|---|---|---|
| glob | `latest-resolvable 7.2.3 / lowest-non-vulnerable 14.0.6`，`Security advisory check for glob: versions=["10.5.0","7.2.3","9.3.5"], requirements=[]` | 这是 #531（GHSA-qxr8，受影响 >=13.0.5 <=14.0.5）。push A 把实例收回 10.5.0 后，**#531 在 04:49:09Z 已标 fixed——比 job 创建早 4 秒**；`requirements=[]` 就是"清单里已无可修项"。job 只是带着创建时的陈旧清单跑完 |
| @hono/node-server | `latest-resolvable 1.19.19 / lowest-non-vulnerable 2.1.6` | #491（GHSA-rmxm，patched 2.1.3）：push A 只到 1.19.19，需要 2.x → 上一单的 push B `97affd523` 抬到 2.1.11，**05:00:37Z 标 fixed** |
| hono | `No update needed for hono 4.13.23` | 已由 push A 修好，run 自己也确认了 |

Dependabot Updates 是动态 workflow，每次 push 到 main 都会用"当时的 alert 清单"再起一张 run，所以上一单每推一次就红一张；这张就是 A 之后的那张（B 之后那张 46579850779 同理，归因在上一单证据 02 文件）。push C 之后 open alert = 0，没有再起新 run。

## 现状（本单认领时核对，无新 push）

- croupier main HEAD `00af74d97`，三 commit `4eafc8103` → `97affd523` → `00af74d97` 均在远端（03-fix-commits.txt）。
- Dependabot alerts：**open = 0**；今日 fixed 15 条。
- glob 10.5.0 的 GHSA-3g3m-2fjr-6pw4（上一单记"可能需要用户 dismiss"）：实际已成 alert #532（sdks/js）/#535（web），Dependabot 按 auto-dismiss 规则标 `auto_dismissed`，不进 Updates job 清单，**不需要手动 dismiss**。
- 修这两个 alert 的 commit 的 CI：`97affd52` CI - Dashboard 46579824041 / CI - Core 46579824148 / Docker 46579823943 / CodeQL 46579824065，`00af74d9` 六个 workflow 全绿（03-fix-commits.txt）。

## 边界

- 本单零 croupier 改动、零新 push——"fix, push" 由上一单的 B/C 两 commit 完成，本单只做核对与归因。
- Dependabot 动态 workflow 无法手动触发，仍拿不到一张"绿"的 Dependabot run；验证点是下一 weekly 周期。
- 详细根因、代决记录（node-server 2.x 等）、DoD 门与实弹证据全部在上一单：`docs/evidence/croupier-ci-dependabot-20261201/acceptance.md`。
