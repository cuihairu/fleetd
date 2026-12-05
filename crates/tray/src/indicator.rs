//! Linux desktop face (FLEET-DESKTOP-UI-001 leg 2): the fleet view as a
//! StatusNotifierItem over DBus (ksni, no GTK). Same data plane as the
//! Windows tray's HTTP face — `stream::health_fetch` + `fleet_stream_lines`
//! — so both desktops render one fleet vocabulary (FLEET-REMOTE-VIEW-001
//! face 2 shipped the data plane; this module gives Linux the shell icon).
//!
//! Hard rule mirrored from the Windows side: no network read ever happens
//! inside a `Tray` method. `menu()`/`title()` are DBus calls made by the
//! shell — a 4 s health read there would hang the menu open. A tick thread
//! refreshes the cache through `Handle::update` every
//! [`TICK_SECS`] seconds (deliberately slower than the Windows panel's 5 s:
//! the 12-05 serve wedge was triggered by rapid SSE churn — see
//! docs/evidence/fleet-remote-view-001/README.md face 2).

use crate::stream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Refresh cadence for the title + seat rows. Slow on purpose (serve-wedge
/// lesson above); the menu is a status glance, not a live tail.
const TICK_SECS: u64 = 15;
/// Seat rows shown in the menu before a truncation note; matches the shape
/// of the Windows seats block (board::MAX_MENU_SEATS is the win32 submenu
/// cap — a flat menu can carry a few more before it turns into a scroll).
const MAX_SEAT_ROWS: usize = 25;
/// The icon source: the same 24 gear frames the Windows tray animates
/// (64x64 RGBA each). The Linux indicator is static — frame 0.
const FRAME_LEN: usize = 64 * 64 * 4;
const FRAME_DATA: &[u8] = include_bytes!("tray_frames/frames.bin");

/// The tray's whole cached state, refreshed by the tick thread.
pub struct FleetTray {
    /// Menu's disabled first row and the icon tooltip (title).
    pub status: String,
    /// Seat rows under the status row (the fleet view without tails).
    pub seat_lines: Vec<String>,
    /// Where the board row opens.
    pub board_url: String,
    /// Set by the menu's quit row; the tick loop watches it and shuts down.
    pub quit: Arc<AtomicBool>,
}

/// Frame 0 of the shared gear sprite as an ARGB32 ksni icon (network byte
/// order is [a, r, g, b] per pixel; the file stores RGBA — the same order
/// tray.rs converts to BGRA for win32).
pub fn icon_from_frames() -> ksni::Icon {
    let rgba = &FRAME_DATA[..FRAME_LEN];
    let mut argb = Vec::with_capacity(FRAME_LEN);
    for px in rgba.chunks_exact(4) {
        argb.push(px[3]);
        argb.push(px[0]);
        argb.push(px[1]);
        argb.push(px[2]);
    }
    ksni::Icon {
        width: 64,
        height: 64,
        data: argb,
    }
}

/// The menu plan as pure data — `(label, enabled)` per row — so the shape is
/// unit-testable without a DBus session (mirrors menu.rs's pure plan on the
/// Windows side). Blank lines from the fleet view become separators and are
/// not in this list; the caller maps rows 1:1 onto ksni items.
pub fn menu_plan(status: &str, seat_lines: &[String]) -> Vec<(String, bool)> {
    let mut plan = vec![(status.to_string(), false)];
    let shown = seat_lines.len().min(MAX_SEAT_ROWS);
    for l in &seat_lines[..shown] {
        plan.push((l.clone(), false));
    }
    if seat_lines.len() > shown {
        plan.push(("……（更多席位看看板）".to_string(), false));
    }
    plan.push(("打开看板 (flagship)".to_string(), true));
    plan.push(("退出 fleetd".to_string(), true));
    plan
}

impl ksni::Tray for FleetTray {
    fn id(&self) -> String {
        "fleetd".into()
    }

    fn title(&self) -> String {
        self.status.clone()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![icon_from_frames()]
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::MenuItem::*;
        let mut menu = Vec::new();
        menu.push(Separator);
        for (label, enabled) in menu_plan(&self.status, &self.seat_lines) {
            menu.push(Standard(ksni::menu::StandardItem {
                label,
                enabled,
                ..Default::default()
            }));
        }
        let board = self.board_url.clone();
        menu.push(Separator);
        // Board row: the shell opens the default browser via xdg-open —
        // detached Child handle dropped here on purpose (it reparents).
        menu.push(Standard(ksni::menu::StandardItem {
            label: "打开看板 (flagship)".into(),
            activate: Box::new(move |_tray| {
                let _ = std::process::Command::new("xdg-open").arg(&board).spawn();
            }),
            ..Default::default()
        }));
        let quit = self.quit.clone();
        menu.push(Standard(ksni::menu::StandardItem {
            label: "退出 fleetd".into(),
            activate: Box::new(move |_tray| {
                quit.store(true, Ordering::SeqCst);
            }),
            ..Default::default()
        }));
        menu
    }
}

/// One refresh: the flagship's health face over HTTP (loopback on a
/// flagship box, the configured flagship on a ship — `stream::base_url`),
/// composed into the same fleet view the Windows panel renders. Cached
/// through the handle; never touches the shell's thread.
pub fn refresh(handle: &ksni::blocking::Handle<FleetTray>) {
    let health = stream::health_fetch();
    handle.update(|tray| match health {
        Some(json) => {
            let lines = stream::fleet_stream_lines(&json, &[]);
            // lines[0] = status header, lines[1] = blank, rest = seat rows.
            tray.status = lines.first().cloned().unwrap_or_default();
            tray.seat_lines = lines.into_iter().skip(2).collect();
        }
        None => {
            tray.status = "fleetd — 旗舰不可达".into();
            tray.seat_lines = Vec::new();
        }
    });
}

/// Run the indicator until the menu's quit row fires. Blocking: the caller
/// (the `tray` binary's main on Linux) treats a return as process exit, the
/// same contract as the Windows `wait_forever`. A missing DBus session
/// (headless box) returns an error instead of hanging — ksni 0.3 registers
/// with StatusNotifierWatcher during `spawn`, so that failure surfaces here
/// before any thread is started.
pub fn run() -> Result<(), String> {
    use ksni::blocking::TrayMethods;
    let quit = Arc::new(AtomicBool::new(false));
    let tray = FleetTray {
        status: "fleetd — 连接旗舰…".into(),
        seat_lines: Vec::new(),
        board_url: crate::board::board_url(&crate::board::resolve_flagship(
            std::env::var("FLEETD_FLAGSHIP_URL").ok().as_deref(),
            None,
        )),
        quit: quit.clone(),
    };
    // Handle is Clone in 0.3: the tick thread gets its own and keeps the
    // 0.2 shape — refresh, watch the quit row, call shutdown. There is no
    // blocking "wait for the service to end" on Handle (wait() lives on the
    // ShutdownAwaiter returned by shutdown()), so this thread polls
    // is_closed() until the tick thread's shutdown lands — a 200 ms sleep
    // on an atomic in a tray process is nothing.
    let handle = tray.spawn().map_err(|e| e.to_string())?;
    let tick = {
        let handle = handle.clone();
        std::thread::Builder::new()
            .name("fleetd-indicator-tick".into())
            .spawn(move || loop {
                refresh(&handle);
                if quit.load(Ordering::SeqCst) {
                    handle.shutdown();
                    return;
                }
                std::thread::sleep(Duration::from_secs(TICK_SECS));
            })
            .map_err(|e| e.to_string())?
    };
    while !handle.is_closed() {
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = tick.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_plan_is_status_rows_board_quit() {
        let plan = menu_plan(
            "fleetd — 5 在飞 (远程 @ coding)",
            &["falcon · busy".to_string(), "kode · busy".to_string()],
        );
        assert_eq!(
            plan,
            vec![
                ("fleetd — 5 在飞 (远程 @ coding)".to_string(), false),
                ("falcon · busy".to_string(), false),
                ("kode · busy".to_string(), false),
                ("打开看板 (flagship)".to_string(), true),
                ("退出 fleetd".to_string(), true),
            ],
            "status and seat rows are disabled glances; board and quit act"
        );
        let unreachable = menu_plan("fleetd — 旗舰不可达", &[]);
        assert_eq!(unreachable.len(), 3, "status + board + quit, no seat rows");
    }

    #[test]
    fn menu_plan_truncates_seat_rows_with_a_note() {
        let rows: Vec<String> = (0..MAX_SEAT_ROWS + 5)
            .map(|i| format!("s{i} · idle"))
            .collect();
        let plan = menu_plan("fleetd — 0 在飞", &rows);
        assert_eq!(plan.len(), MAX_SEAT_ROWS + 4); // status + rows + note + board + quit
        assert_eq!(plan[MAX_SEAT_ROWS + 1].0, "……（更多席位看看板）");
    }

    #[test]
    fn icon_converts_frame0_rgba_to_argb() {
        let icon = icon_from_frames();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.data.len(), FRAME_LEN);
        // First opaque pixel of the gear sprite: rgba c8 a1 65 ed → argb
        // ed c8 a1 65 (alpha moves to the front, network byte order).
        assert_eq!(&icon.data[31 * 4..31 * 4 + 4], &[0xed, 0xc8, 0xa1, 0x65]);
    }
}
