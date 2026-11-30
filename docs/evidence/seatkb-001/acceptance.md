# SEATKB-001 acceptance evidence (machine-written, 2026-11-30)

## ① kb init generates the five mandatory sections

`fleetd kb init fleetd` → `/home/cui/.claude/kb/fleetd/KB.md` with
项目 / 关键命令 / 关键命令 guessed from Cargo.toml+package.json manifests /
坑 TOP5 / 决策 / 当前状态 (seeded with the seat's last 20 ledger events).
This seat's KB was then enriched with the real pits from this session
(pkill self-match, HOME-expansion tilde, include_str! staleness, awk gsub
escaping, derive(Default) zero thresholds). Unit tests: init seeds all
five sections, init never overwrites, lesson/decision append+search
round-trip, absent KB reads None (kb::tests, 4 green).

## ② MCP tools visible and callable

JSON-RPC over stdio against `fleetd mcp`:
- tools/list → `kb_read: True | kb_search: True`
- tools/call kb_search {seat: fleetd, query: pkill} →
  `KB.md: - pkill -f 自匹配杀自己 shell（144）→ 模式加 [] 断字面匹配或分步杀`

## ③ seat fire injects the KB into the first message

Temp seat kbtest with its own KB → `fleetd seat fire kbtest …` →
DELIVERED → capture-pane shows the KB.md sections as the very first
message lines (fire-pane-capture.txt in this dir). A seat WITHOUT a KB
skips the injection silently (also verified live: first fire attempt on
a KB-less seat pasted only the task text).

bootstrap: same injection wired (2.5 s after claude starts, paste-buffer
+ Enter); not fired live — it would spawn a real claude session; the
paste path is the exact code proven by ③.

## ④ Write chain in place

- Task-book template: assets/coding-standards.md item 6 (closeout
  sedimentation; "无新增" line required even with no new pit) — rides
  into every dispatch via the standards auto-injection.
- Global protocol: ~/.claude/CLAUDE.md gained the 席位知识库 section
  (update KB before queue done; reviewers write bounce reasons into the
  seat KB).

## ⑤ Tests + commit

cargo test --workspace green (kb module 4 tests + the 313 prior).
`fleetd kb show|search` CLI faces work (search shown live above).
