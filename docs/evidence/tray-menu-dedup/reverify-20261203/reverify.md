# TRAY-MENU-DEDUP · re-verification at HEAD (2026-12-03)

Dispatch j1796096962fleetd re-arrived at HEAD=2517562. Per the review-stale
reclaim protocol (lessons/review-stale-reclaim-verification.md): the work
already landed as c98bb82 ("tray: one board entry in the context menu,
native panel hidden", ancestor of main, pushed to origin/main) with its own
acceptance evidence in `docs/evidence/tray-menu-dedup/`. This pass re-runs
the acceptance at the current HEAD, because two later commits touched
crates/tray (3f8e9ad i18n comment translation, 1f2318a GUI-subsystem link)
and the original evidence predates them.

## Semantic drift check

`git diff c98bb82 -- crates/tray/` = comment text only (Chinese comments
translated to English in menu.rs/board.rs) plus main.rs link flags. Menu
shape, command ids, board.rs single-URL contract and every test assertion
are byte-identical in behavior. No re-implementation needed.

## Fresh evidence at 2517562 (all in this directory)

| acceptance item | result | log |
|---|---|---|
| release build (`cargo build --release -p tray --target x86_64-pc-windows-gnu`, the linux-seat type gate; CI windows.yml builds the same crate msvc) | rc=0, `Finished release`, 0 warnings | build-release-windows-gnu.log |
| host tests (`cargo test -p tray`, linux) | 5/5 (board 3 + menu 2) | cargo-test-tray.log |
| windows test binary under wine64 (incl. real HMENU traversal `build_menu_renders_the_pure_plan`: 5 rows, ids [MENU_BOARD, MENU_QUIT], no 101) | 13/13, rc=0 | wine-test-tray.log |
| release exe literal scan | `打开看板 (flagship)`=1, `退出 fleetd`=1, retired rows (`打开面板`/`打开本机看板`/`打开全局看板`)=0, `FleetdPanelHost`=1 (panel kept whole as hidden path) | exe-literal-scan.log |

(The stray doubled "0" lines in exe-literal-scan.log are grep -c printing
0 plus the fallback echo — both mean zero hits.)

Menu structure at HEAD (unchanged from c98bb82):

    status row (disabled), 0
    ---
    打开看板 (flagship), 103
    ---
    退出 fleetd, 102

No code change in this re-verification pass; this directory is the only
addition.
