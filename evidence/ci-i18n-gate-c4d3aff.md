job j1796261949fleetd — CI fail on fleetd@b1f63b7f5f4c (windows build) — CLOSED 2026-12-03

Green run (evidence URL):
https://github.com/cuihairu/fleetd/actions/runs/47016111880
  workflow windows, branch main, push 98208ef, completed success 12m50s
  (build + test -p fleetd -p tray, msvc, incl. i18n gate script check_no_cjk_comments.py)

Root cause: i18n gate (scripts/ci/check_no_cjk_comments.py, windows.yml only)
rejected CJK comments 缺面/缺面补齐 in crates/mcp/src/mcp_server.rs:736,1114
— introduced by my commit 88daec3 (MCP dispatch/set_source tools).

Fix lineage (all on main):
- c4d3aff  fix: english comments in mcp set-source docs  (CJK comments -> English)
- 25916c3  feat: libtmux typed pane capture and liveness probe in production
- a686712  feat: clap front door for status hosts seat review load
- aff2a14  fix: english module comment in cli            (one more CJK comment I leaked in src/cli.rs:2)
- 98208ef  test: singleB interface acceptance evidence   <- green run head

Intermediate runs: 47012697533 fail (b1f63b7, original report), 47014363204
success (25916c3, c4d3aff verified green), 47016111880 success (98208ef, HEAD).

Prevention: run `python3 scripts/ci/check_no_cjk_comments.py` locally before
every push — the gate only runs on windows.yml, the local Linux loop gives
zero signal. Recorded in ~/.claude/kb/fleetd/KB.md + lessons.
