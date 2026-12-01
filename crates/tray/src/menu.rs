//! Right-click menu plan (TRAY-MENU-DEDUP, 2026-12-01 user order: the tray
//! right-click menu showed duplicate panels). Pure rows + labels so the
//! menu's shape is pinned by a unit test on every platform; the Windows
//! `build_menu` only renders what this module says, so the shell menu
//! cannot drift from the test.
//!
//! Before 12-01 the menu carried three overlapping entries — the native panel
//! (TRAY-002), a "local board" row and a "global board" row (TRAY-001; the
//! labels are Chinese). On the flagship all three were the same serve; on a
//! ship the two boards were two skins over the same data. Now there is one
//! board row (MenuRow::Board): the flagship address via
//! `board::resolve_board_url` (env > dashboard.conf > loopback), which on the
//! flagship is this machine's own serve. The native panel code stays in
//! tray.rs as a hidden path (no row sends its id), so the retirement is one
//! revert away.

/// One row of the context menu, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuRow {
    /// Disabled first row: the live status text written by the tick
    /// (a Chinese "fleetd 0.1.0 — 2 in flight" line); id 0, never matched
    /// in WM_COMMAND.
    Status,
    Separator,
    /// Board (Chinese label, "open board"): opens the flagship's web board
    /// in the default browser. Was two rows (local / global) before TRAY-MENU-DEDUP.
    Board,
    /// Quit (Chinese label, "exit fleetd").
    Quit,
}

impl MenuRow {
    /// The text the shell shows. Status is filled in at open time and a
    /// separator has none, so both carry an empty label here.
    pub fn label(self) -> &'static str {
        match self {
            MenuRow::Status => "",
            MenuRow::Separator => "",
            MenuRow::Board => "打开看板 (flagship)",
            MenuRow::Quit => "退出 fleetd",
        }
    }
}

/// The whole menu, top to bottom: status | — | board | — | quit.
pub fn menu_rows() -> Vec<MenuRow> {
    use MenuRow::*;
    vec![Status, Separator, Board, Separator, Quit]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{board_url, resolve_flagship};

    #[test]
    fn menu_is_status_board_quit_only() {
        // TRAY-MENU-DEDUP: the exact shape, top to bottom. No native panel
        // row and exactly one board row — the 12-01 complaint was three rows
        // over the same data.
        assert_eq!(
            menu_rows(),
            vec![
                MenuRow::Status,
                MenuRow::Separator,
                MenuRow::Board,
                MenuRow::Separator,
                MenuRow::Quit,
            ]
        );
        assert_eq!(
            menu_rows()
                .iter()
                .filter(|r| matches!(r, MenuRow::Board))
                .count(),
            1
        );
        // Only rows that act carry a visible label.
        let labeled: Vec<_> = menu_rows()
            .into_iter()
            .filter(|r| !r.label().is_empty())
            .map(|r| r.label())
            .collect();
        assert_eq!(labeled, vec!["打开看板 (flagship)", "退出 fleetd"]);
    }

    #[test]
    fn board_row_is_the_flagship_board() {
        // The row's target is the flagship address (env > dashboard.conf >
        // loopback) with one trailing slash and no parameters; on the
        // flagship (the default deployment) that is this machine's own serve.
        assert_eq!(resolve_flagship(None, None), "http://127.0.0.1:3790");
        assert_eq!(
            board_url(&resolve_flagship(None, None)),
            "http://127.0.0.1:3790/"
        );
        assert_eq!(
            board_url(&resolve_flagship(Some("http://192.0.2.10:3790"), None)),
            "http://192.0.2.10:3790/"
        );
    }
}
