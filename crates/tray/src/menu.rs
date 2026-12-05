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
    /// Seat stream view (FLEET-REMOTE-VIEW-001 face 2, 2026-12-05 task
    /// order): opens the native panel on the fleet's seat lines with live
    /// SSE transcript tails under the busy seats — content the web board
    /// does not carry (TRAY-MENU-DEDUP retired a panel that only duplicated
    /// the board's rows; this view is the stream, not a copy).
    SeatStream,
    /// Quit (Chinese label, "exit fleetd").
    Quit,
    /// The seats popup (TRAY-HEALTH-001): one nested submenu per seat, one per
    /// row below it. Carries no id itself — it is a container.
    Seats,
    /// Open one seat's detail panel (the view-details row): task brief,
    /// evidence, last pane capture. Index into the seat snapshot the menu
    /// was built from.
    SeatDetail(usize),
    /// Attach one seat's pane (Chinese "attach"): tmux locally, ssh+tmux
    /// remotely. Index into the same snapshot as SeatDetail.
    SeatAttach(usize),
    /// Copy the attach command line to the clipboard (FLEET-DESKTOP-UI-001
    /// leg 3, 2026-12-05) instead of executing it — the operator pastes it
    /// into whatever terminal they like. Index into the same snapshot.
    SeatCopyAttach(usize),
    /// Disabled note when the seat list was truncated to MAX_MENU_SEATS —
    /// the rest stay on the board.
    SeatNote,
}

impl MenuRow {
    /// The text the shell shows. Status is filled in at open time and a
    /// separator has none, so both carry an empty label here.
    pub fn label(self) -> &'static str {
        match self {
            MenuRow::Status => "",
            MenuRow::Separator => "",
            MenuRow::Board => "打开看板 (flagship)",
            MenuRow::SeatStream => "席位流 (实时)",
            MenuRow::Quit => "退出 fleetd",
            MenuRow::Seats => "席位",
            MenuRow::SeatDetail(_) => "查看详情",
            MenuRow::SeatAttach(_) => "attach",
            MenuRow::SeatCopyAttach(_) => "复制 attach 命令",
            MenuRow::SeatNote => "……（更多席位看看板）",
        }
    }
}

/// The whole menu, top to bottom: status | — | seat stream | — | board | — | quit.
pub fn menu_rows() -> Vec<MenuRow> {
    use MenuRow::*;
    vec![Status, Separator, SeatStream, Separator, Board, Separator, Quit]
}

/// The menu when the flagship answers `health` with seats (TRAY-HEALTH-001):
/// the base plan, then — | seats popup, one seat per nested submenu carrying
/// a detail row and an attach row. Truncated at board::MAX_MENU_SEATS with a
/// disabled note; empty seats answer = exactly the base plan, so a flagship
/// that does not know the health face looks like today's menu. Gated like
/// SeatView itself (serde_json is not a non-Windows runtime dependency).
#[cfg(any(target_os = "windows", test))]
pub fn menu_rows_for(views: &[crate::board::SeatView]) -> Vec<MenuRow> {
    use MenuRow::*;
    let mut rows = menu_rows();
    if views.is_empty() {
        return rows;
    }
    rows.push(Separator);
    rows.push(Seats);
    let shown = views.len().min(crate::board::MAX_MENU_SEATS);
    for i in 0..shown {
        rows.push(SeatDetail(i));
        rows.push(SeatAttach(i));
        rows.push(SeatCopyAttach(i));
    }
    if views.len() > shown {
        rows.push(SeatNote);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{board_url, resolve_flagship};

    #[test]
    fn menu_is_status_stream_board_quit() {
        // TRAY-MENU-DEDUP: one board row, no duplicate panels — the 12-01
        // complaint was three rows over the same data. FLEET-REMOTE-VIEW-001
        // face 2 (2026-12-05) adds exactly one row, the seat stream view:
        // live SSE transcript lines, content the board does not carry.
        assert_eq!(
            menu_rows(),
            vec![
                MenuRow::Status,
                MenuRow::Separator,
                MenuRow::SeatStream,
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
        assert_eq!(
            labeled,
            vec!["席位流 (实时)", "打开看板 (flagship)", "退出 fleetd"]
        );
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

    #[test]
    fn menu_rows_for_extends_the_base_plan_with_seat_pairs() {
        // No seats = exactly today's menu (a flagship without the health
        // face must not change the menu's shape).
        assert_eq!(menu_rows_for(&[]), menu_rows());
        let seats = vec![
            crate::board::SeatView {
                seat: "kode".into(),
                host: "coding".into(),
                level: "busy".into(),
                inflight: 1,
                stuck_review: 0,
                idle_min: Some(0),
                state: Some("busy".into()),
                task: None,
            },
            crate::board::SeatView {
                seat: "falcon".into(),
                host: "-".into(),
                level: "dead".into(),
                inflight: 0,
                stuck_review: 0,
                idle_min: None,
                state: None,
                task: None,
            },
        ];
        let rows = menu_rows_for(&seats);
        assert_eq!(
            rows,
            vec![
                MenuRow::Status,
                MenuRow::Separator,
                MenuRow::SeatStream,
                MenuRow::Separator,
                MenuRow::Board,
                MenuRow::Separator,
                MenuRow::Quit,
                MenuRow::Separator,
                MenuRow::Seats,
                MenuRow::SeatDetail(0),
                MenuRow::SeatAttach(0),
                MenuRow::SeatCopyAttach(0),
                MenuRow::SeatDetail(1),
                MenuRow::SeatAttach(1),
                MenuRow::SeatCopyAttach(1),
            ]
        );
        // Container and action rows all speak (from the Seats row on).
        let seats_i = rows
            .iter()
            .position(|r| matches!(r, MenuRow::Seats))
            .unwrap();
        let labels: Vec<_> = rows[seats_i..].iter().map(|r| r.label()).collect();
        assert_eq!(
            labels,
            vec![
                "席位",
                "查看详情",
                "attach",
                "复制 attach 命令",
                "查看详情",
                "attach",
                "复制 attach 命令"
            ]
        );
    }

    #[test]
    fn menu_rows_for_truncates_at_the_cap_with_a_note() {
        let many: Vec<crate::board::SeatView> = (0..crate::board::MAX_MENU_SEATS as u32 + 10)
            .map(|i| crate::board::SeatView {
                seat: format!("s{i}"),
                host: "-".into(),
                level: "idle".into(),
                inflight: 0,
                stuck_review: 0,
                idle_min: None,
                state: None,
                task: None,
            })
            .collect();
        let rows = menu_rows_for(&many);
        assert_eq!(
            rows.last(),
            Some(&MenuRow::SeatNote),
            "overflow note closes the seats block"
        );
        let details = rows
            .iter()
            .filter(|r| matches!(r, MenuRow::SeatDetail(_)))
            .count();
        assert_eq!(details, crate::board::MAX_MENU_SEATS);
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r, MenuRow::SeatAttach(_)))
                .count(),
            crate::board::MAX_MENU_SEATS
        );
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r, MenuRow::SeatCopyAttach(_)))
                .count(),
            crate::board::MAX_MENU_SEATS
        );
        // Exactly at the cap there is no note.
        let exact: Vec<crate::board::SeatView> = many
            .into_iter()
            .take(crate::board::MAX_MENU_SEATS)
            .collect();
        assert_ne!(menu_rows_for(&exact).last(), Some(&MenuRow::SeatNote));
    }
}
