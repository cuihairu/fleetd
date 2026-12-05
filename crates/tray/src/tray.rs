//! Windows system tray for fleetd: a wood-colored gear slowly rotating so the
//! person at the machine can see fleetd is running.
//!
//! Frames are baked into the binary as raw RGBA bytes (24 frames, 64x64,
//! 150 ms each = one slow revolution every 3.6 s), generated from the
//! user-supplied gear SVG in `assets/tray/`:
//!   `gen_frames.py` renders the rotations -> PNGs -> `frames.bin`.
//!
//! Icons are built straight from those pixels via a DIB section +
//! `CreateIconIndirect` (same proven path as meshlet's tray host), so there is
//! no PNG/zlib decoder at runtime. Only the Windows build compiles this; other
//! platforms run fleetd headless. Any tray failure is silent — the daemon must
//! never die because of the tray.
//!
//! Data plane (FLEETD-TRAY-002, 2026-11-29 user ruling: loopback HTTP rejected):
//! everything the tray shows is read from the flagship's local AF_UNIX
//! socket (`flagship.sock`) with a one-line command protocol — no TCP, no
//! ports, no HTTP anywhere on this wire. The gear spins by live in-flight
//! count; a dead flagship grays the gear and the tray recovers on its own
//! when serve comes back. The menu itself is the pure plan in menu.rs:
//! status | — | seat stream | — | board (browser, flagship board) | — |
//! quit.
//!
//! Remote face (FLEET-REMOTE-VIEW-001 face 2, 2026-12-05 task order: a
//! ship's tray must watch the fleet's seats live): when the local socket
//! answers nothing — the tray runs on a machine that is not the flagship —
//! the socket-first reads fall back to the flagship's open HTTP faces
//! (`/v1/health`, the per-seat SSE transcript stream) via stream.rs, over
//! the same flagship address the board row already resolves. The socket
//! stays first so the flagship-box tray behaves exactly as before; the
//! HTTP plane only ever fills a socket silence. The seat stream panel (the
//! stream row) renders live transcript lines under the busy seats — the
//! one view the web board does not carry, which is what keeps it in the
//! menu beside the board row (TRAY-MENU-DEDUP retired only duplicate
//! views).

// Windows-only desktop face. serve is a pure service on every platform;
// macOS/Linux desktop indicators are future UDS-socket faces (not "tray").
#![cfg(target_os = "windows")]

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateBitmap, CreateDIBSection, CreateSolidBrush, DeleteObject, DrawTextW,
    EndPaint, FillRect, InvalidateRect, SelectObject, SetBkMode, SetTextColor, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBRUSH, HDC, HGDIOBJ, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos, GetMessageW,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetTimer,
    SetWindowTextW, ShowWindow, TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HICON,
    HMENU, SW_SHOWNORMAL,
    ICONINFO, MF_DISABLED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN,
    TPM_RIGHTBUTTON, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_PAINT, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSEXW,
};

use crate::afunix;
use crate::menu::MenuRow;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 64;
const FRAME_LEN: usize = (WIDTH as usize) * (HEIGHT as usize) * 4;
const FRAME_COUNT: usize = 24;
const FRAME_DATA: &[u8] = include_bytes!("tray_frames/frames.bin");

const TIMER_ID: usize = 1;
const PANEL_TIMER_ID: usize = 2;
const WM_APP: u32 = 0x8000;
/// Retry cadence while the flagship socket is unreachable — gentle polling,
/// never a retry storm (FLEETD-TRAY-002 disconnect behaviour).
const RETRY_MS: u32 = 5000;

/// Rotation cadence by in-flight dispatch count (2026-11-27 user order: more
/// tasks spin faster, but the top speed must stay readable): 0 tasks = idle
/// drift (1.2 s/frame), each running task speeds the gear up, clamped at
/// 400 ms/frame (2.5 rev/min — clearly readable, never a blur). The WM_TIMER
/// tick re-arms itself with the current cadence, so the speed tracks live
/// load with no extra thread.
fn cadence_ms(in_flight: i64) -> u32 {
    if in_flight <= 0 {
        1200
    } else {
        // 1 task = 800 ms, 2 = 600, 3 = 480 ... floor at 400 ms so the
        // rotation always stays legible to a human eye.
        (800 / in_flight).max(400) as u32
    }
}

static G_NID: AtomicIsize = AtomicIsize::new(0);
static G_EXIT: AtomicBool = AtomicBool::new(false);
/// Live socket link state: drives the gray-out and the tooltip.
static G_CONNECTED: AtomicBool = AtomicBool::new(false);
static G_PANEL_OPEN: AtomicBool = AtomicBool::new(false);

// --- Right-click menu (2026-11-27 user order: right-click shows status) ------
// Status line lives in a global set by the tick (UTF-16 ready); the status
// row is disabled with id 0 (never matched in WM_COMMAND), menu ids are
// small consts so WM_COMMAND can act on them. The rows themselves are the
// pure plan in menu.rs (TRAY-MENU-DEDUP, 2026-12-01): status | — | board
// | — | quit.
/// Native panel (TRAY-002). Retired from the menu by TRAY-MENU-DEDUP (12-01
/// user order "duplicate panels": it showed what the board rows show). No row
/// sends this id; the WM_COMMAND arm stays so one added row brings the panel back.
const MENU_OPEN_PANEL: usize = 101;
const MENU_QUIT: usize = 102;
/// Board row (Chinese label, "open board"): the flagship board in the browser.
/// Before TRAY-MENU-DEDUP this was two rows — 103 local board (127.0.0.1) and
/// 104 global board (flagship) — over the same data; one row is left and takes
/// the 103 slot.
const MENU_BOARD: usize = 103;
/// Seat stream row (FLEET-REMOTE-VIEW-001 face 2): opens the native panel
/// on the fleet's seat lines with live SSE transcript tails under the busy
/// seats. The old 104 (the retired global board row) is long gone, so the
/// slot is free.
const MENU_STREAM: usize = 104;
/// Posted by the panel's HTTP fetch worker (stream.rs) when fresh lines
/// have landed in G_PANEL_LINES — the UI thread only invalidates, it never
/// waits on the network.
const WM_PANEL_DATA: u32 = WM_APP + 2;
/// One HTTP panel fetch at a time: the panel timer fires every 5 s, a slow
/// flagship must not pile up workers.
static G_FETCH_INFLIGHT: AtomicBool = AtomicBool::new(false);
/// Epoch second until which the local socket is known-silent: once a fetch
/// answers None, further socket attempts pause for this long and go
/// straight to the HTTP plane (a ship pays no repeated timeout on the UI
/// thread; the flagship box rediscovers its socket within the window).
static G_SOCKET_DOWN_UNTIL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
const SOCKET_RETRY_SECS: i64 = 60;

/// The socket fetch every local read goes through: honors the quiet window
/// so a ship's tray (socket file present, serve long gone — the 2 s recv
/// timeout case) does not stall the UI thread on every tick. When the
/// operator pointed the tray at a remote flagship (dashboard.conf
/// `flagship=` or FLEETD_FLAGSHIP_URL, non-loopback), the socket answers for
/// no fleet the tray should show — a satellite box's local serve would win
/// the race and mask the flagship (the 12-05 imac acceptance hit exactly
/// that: imac runs its own serve, its ProgramData socket exists) — so the
/// whole tray goes HTTP-only.
fn socket_fetch(cmd: &str) -> Option<String> {
    if crate::stream::remote_flagship().is_some() {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if now < G_SOCKET_DOWN_UNTIL.load(Ordering::SeqCst) {
        return None;
    }
    match afunix::fetch(cmd) {
        Some(json) => {
            G_SOCKET_DOWN_UNTIL.store(0, Ordering::SeqCst);
            Some(json)
        }
        None => {
            G_SOCKET_DOWN_UNTIL.store(now + SOCKET_RETRY_SECS, Ordering::SeqCst);
            None
        }
    }
}

/// One tick's status line + busy count: the local socket answer first
/// (version on the wire), else the flagship's HTTP health face (no version
/// remotely — /v1/status stays loopback-only, so a ship counts from the
/// health doc).
fn tick_status() -> Option<(String, i64)> {
    if let Some((version, busy)) = fetch_status() {
        return Some((format!("fleetd {version} — {busy} 在飞"), busy));
    }
    let health = crate::stream::health_fetch()?;
    let busy = crate::stream::busy_count(&health);
    Some((format!("fleetd — {busy} 在飞 (远程)"), busy))
}
/// Seat rows (TRAY-HEALTH-001): each seat's submenu carries a detail row at
/// `MENU_SEAT_BASE + i`, an attach row at `MENU_SEAT_ATTACH_BASE + i`, and a
/// copy-the-attach-command row at `MENU_SEAT_COPY_BASE + i` (FLEET-DESKTOP-
/// UI-001 leg 3), i < board::MAX_MENU_SEATS — all bands stay far below the
/// 16-bit id cap.
const MENU_SEAT_BASE: usize = 200;
const MENU_SEAT_ATTACH_BASE: usize = 400;
const MENU_SEAT_COPY_BASE: usize = 600;

/// Status text shown as the disabled first row of the menu, e.g.
/// (Chinese) "fleetd 0.1.0 — 2 in flight". Written by the tick before the menu opens.
static G_STATUS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Panel body lines, rebuilt from the socket answer every refresh.
static G_PANEL_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

// --- Seat health view (TRAY-HEALTH-001) --------------------------------------
/// The seat snapshot the right-click menu was built from, refreshed off the
/// `health` socket answer every time the menu opens. Menu ids index into
/// this vector; the whole UI runs on one thread, so an id can never see a
/// different snapshot than the menu it came from.
static G_SEATS: std::sync::Mutex<Vec<crate::board::SeatView>> = std::sync::Mutex::new(Vec::new());
/// The serve's own host name from the same answer — the local/remote split
/// in the attach command.
static G_SELF_HOST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// The panel's mode: None = the board view, Some(name) = that seat's detail
/// view (the retired board panel reused as the seat detail face).
static G_PANEL_SEAT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// The panel window's hwnd, so opening a seat while it is up switches its
/// content instead of refusing ("one panel at a time").
static G_PANEL_HWND: AtomicIsize = AtomicIsize::new(0);

/// Refresh the seat snapshot off the `health` answer. A dead flagship just
/// empties the snapshot — the menu loses its seats block, it never fails.
/// Socket first; a ship's tray (no local flagship) falls back to the
/// flagship's open HTTP health face over the resolved board address.
fn refresh_seats() {
    let json = match socket_fetch("health") {
        Some(json) => Some(json),
        None => crate::stream::health_fetch(),
    };
    let (views, self_host) = match json {
        Some(json) => {
            let self_host = serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| v["self_host"].as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            (crate::board::seat_views(&json), self_host)
        }
        None => (Vec::new(), String::new()),
    };
    if let Ok(mut slot) = G_SEATS.lock() {
        *slot = views;
    }
    if let Ok(mut slot) = G_SELF_HOST.lock() {
        *slot = self_host;
    }
}

pub fn set_status(line: String) {
    if let Ok(mut slot) = G_STATUS.lock() {
        *slot = Some(line);
    }
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Parse the `status` socket answer. Pure so the windows-only tests can pin
/// the tray's one critical JSON contract.
fn parse_status(json: &str) -> Option<(String, i64)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let version = v.get("version")?.as_str()?.to_string();
    let in_flight = v.get("in_flight")?.as_i64()?;
    Some((version, in_flight))
}

// --- Browser board entry (TRAY-001, 2026-11-30; one row since TRAY-MENU-DEDUP)
// Board URL contract (user 2026-11-30 ruling): bare root, no URL params —
// serve knows this machine's own host identity. `?host=<name>` is a
// remote/phone concern (peering into one machine), never the tray's. The one
// board row (MENU_BOARD) opens the flagship address: env > dashboard.conf > loopback
// (board::resolve_board_url; on the flagship that is this machine's own
// serve). The pure builders live in board.rs (tested on every platform);
// this side only shells out to the browser.

/// Open a URL in the default browser. ShellExecuteW with "open" — the
/// shell picks the user's browser; no browser process is spawned here.
#[cfg(target_os = "windows")]
unsafe fn open_url(url: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb = utf16("open");
    let file = utf16(url);
    windows_sys::Win32::UI::Shell::ShellExecuteW(
        std::ptr::null_mut(),
        verb.as_ptr(),
        file.as_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        SW_SHOWNORMAL as _,
    );
}

/// Build the context menu by rendering the pure plan (menu::menu_rows_for
/// over the seat snapshot, pinned by unit tests on every platform). Returns
/// the menu; caller destroys it.
unsafe fn build_menu_with(seats: &[crate::board::SeatView]) -> HMENU {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return std::ptr::null_mut();
    }
    // Admiral framing (2026-11-27 user order): the human running this fleet is the
    // admiral; the menu speaks to them in fleet vocabulary.
    let status = G_STATUS
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_else(|| "fleetd — running".into());
    // The pure plan lists the seat rows flat (SeatDetail/SeatAttach follow
    // Seats); here they render nested: one submenu per seat under the seats
    // container, each submenu carrying the pair with that seat's ids.
    let rows = crate::menu::menu_rows_for(seats);
    let shown = seats.len().min(crate::board::MAX_MENU_SEATS);
    let mut i = 0usize;
    while i < rows.len() {
        match rows[i] {
            MenuRow::Seats => {
                let container = CreatePopupMenu();
                for (n, v) in seats.iter().enumerate().take(shown) {
                    let sub = CreatePopupMenu();
                    let detail = utf16(MenuRow::SeatDetail(n).label());
                    AppendMenuW(sub, MF_STRING, MENU_SEAT_BASE + n, detail.as_ptr());
                    let attach = utf16(MenuRow::SeatAttach(n).label());
                    AppendMenuW(sub, MF_STRING, MENU_SEAT_ATTACH_BASE + n, attach.as_ptr());
                    let copy = utf16(MenuRow::SeatCopyAttach(n).label());
                    AppendMenuW(sub, MF_STRING, MENU_SEAT_COPY_BASE + n, copy.as_ptr());
                    let label = utf16(&crate::board::seat_label(v));
                    AppendMenuW(container, MF_POPUP, sub as usize, label.as_ptr());
                }
                let wide = utf16(rows[i].label());
                AppendMenuW(menu, MF_POPUP, container as usize, wide.as_ptr());
                // Consume the flat seat rows the container swallowed.
                i += 1 + shown * 3 + usize::from(seats.len() > shown);
            }
            MenuRow::Status => {
                let wide = utf16(&status);
                AppendMenuW(menu, MF_DISABLED, 0, wide.as_ptr());
                i += 1;
            }
            MenuRow::Separator => {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                i += 1;
            }
            // The seat stream panel: the fleet's seat lines with live SSE
            // transcript tails under the busy seats — the one view the web
            // board does not carry (FLEET-REMOTE-VIEW-001 face 2).
            MenuRow::SeatStream => {
                let wide = utf16(rows[i].label());
                AppendMenuW(menu, MF_STRING, MENU_STREAM, wide.as_ptr());
                i += 1;
            }
            // The board in the browser, not the native panel — the web board
            // carries the dual views + host drilldown (DASH-3a).
            MenuRow::Board => {
                let wide = utf16(rows[i].label());
                AppendMenuW(menu, MF_STRING, MENU_BOARD, wide.as_ptr());
                i += 1;
            }
            MenuRow::Quit => {
                let wide = utf16(rows[i].label());
                AppendMenuW(menu, MF_STRING, MENU_QUIT, wide.as_ptr());
                i += 1;
            }
            // Seat rows never render at the top level — the Seats arm
            // consumes them above.
            MenuRow::SeatDetail(_)
            | MenuRow::SeatAttach(_)
            | MenuRow::SeatCopyAttach(_)
            | MenuRow::SeatNote => {
                i += 1;
            }
        }
    }
    menu
}

/// Build the menu from the live seat snapshot.
unsafe fn build_menu() -> HMENU {
    let seats = G_SEATS.lock().ok().map(|s| s.clone()).unwrap_or_default();
    build_menu_with(&seats)
}

/// The panel window's title for its current mode.
fn panel_title(seat: Option<&str>) -> Vec<u16> {
    match seat {
        Some(name) => format!("fleetd 席位 {name}\0").encode_utf16().collect(),
        // The fleet view is the seat stream (FLEET-REMOTE-VIEW-001 face 2).
        None => "fleetd 席位流\0".encode_utf16().collect(),
    }
}

/// Open the native panel window in one mode (FLEETD-TRAY-002: socket data
/// drawn by the process itself — no browser, no URL, nothing to shell out
/// to). The board view was retired from the menu by TRAY-MENU-DEDUP (12-01
/// user order "duplicate panels"); the window itself is back as the seat
/// detail face (TRAY-HEALTH-001): a seat row's detail entry switches the
/// same window to that seat's task brief, evidence and pane capture.
unsafe fn open_panel_for(seat: Option<String>) {
    // One panel at a time — but switching its view is welcome.
    if G_PANEL_OPEN.load(Ordering::SeqCst) {
        let hwnd = G_PANEL_HWND.load(Ordering::SeqCst) as HWND;
        if hwnd.is_null() {
            return;
        }
        if let Ok(mut slot) = G_PANEL_SEAT.lock() {
            *slot = seat.clone();
        }
        let title = panel_title(seat.as_deref());
        SetWindowTextW(hwnd, title.as_ptr());
        refresh_panel(hwnd);
        return;
    }
    if let Ok(mut slot) = G_PANEL_SEAT.lock() {
        *slot = seat.clone();
    }
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    let class_name: Vec<u16> = "FleetdPanelHost\0".encode_utf16().collect();
    if !REGISTERED.swap(true, Ordering::SeqCst) {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(panel_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(std::ptr::null()),
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);
    }
    let title = panel_title(seat.as_deref());
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        0x00CF_0000, // WS_OVERLAPPEDWINDOW
        80,
        80,
        760,
        520,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    if hwnd.is_null() {
        return;
    }
    G_PANEL_OPEN.store(true, Ordering::SeqCst);
    G_PANEL_HWND.store(hwnd as isize, Ordering::SeqCst);
    // CreateWindowExW without WS_VISIBLE makes a hidden window — show it and
    // pull it to the front, or the row "opens" nothing (the 12-05 imac
    // acceptance caught exactly that: the window existed, vis=False).
    ShowWindow(hwnd, SW_SHOWNORMAL);
    SetForegroundWindow(hwnd);
    refresh_panel(hwnd);
    // First repaint lands immediately; the timer keeps the data fresh.
    SetTimer(hwnd, PANEL_TIMER_ID, RETRY_MS, None);
}

/// The board view (the hidden pre-DEDUP path, unchanged).
unsafe fn open_panel() {
    open_panel_for(None);
}

/// One seat's detail view: the same panel window switched to that seat.
unsafe fn open_seat_detail(seat: &str) {
    open_panel_for(Some(seat.to_string()));
}

/// Pull the panel's answer off the socket (board, or one seat's detail) and
/// queue a repaint. Socket reads run on the UI thread exactly as before
/// (the socket answers in milliseconds locally; the 2 s recv timeout is the
/// worst case while the flagship is down). When the socket is silent — a
/// ship's tray — the HTTP plane composes the lines on a worker thread so
/// the UI thread never waits on a network read; the worker posts
/// WM_PANEL_DATA and the repaint happens then.
unsafe fn refresh_panel(hwnd: HWND) {
    let seat = G_PANEL_SEAT.lock().ok().and_then(|s| s.clone());
    let lines = match seat.as_deref() {
        None => socket_fetch("board").map(|ref json| crate::board::board_lines(json)),
        Some(name) => {
            socket_fetch(&format!("seat {name}")).map(|ref json| crate::board::seat_detail_lines(json))
        }
    };
    if let Some(lines) = lines {
        set_panel_lines(lines);
        InvalidateRect(hwnd, std::ptr::null(), 1);
        return;
    }
    spawn_panel_fetch(hwnd, seat);
}

fn set_panel_lines(lines: Vec<String>) {
    if let Ok(mut slot) = G_PANEL_LINES.lock() {
        *slot = lines;
    }
}

/// Compose the panel's lines over the flagship HTTP plane (stream.rs) and
/// queue a repaint. One worker at a time; the panel timer just skips a
/// round when one is already in flight. A panic in the compose path still
/// clears the inflight flag — the panel must never wedge itself off.
fn spawn_panel_fetch(hwnd: HWND, seat: Option<String>) {
    if G_FETCH_INFLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    // HWND is a raw pointer (not Send); the address travels as isize and is
    // cast back on the worker thread — PostMessageW is cross-thread safe,
    // and the window outlives the worker (it is destroyed only on WM_CLOSE,
    // on the UI thread).
    let hwnd_addr = hwnd as isize;
    let spawned = std::thread::Builder::new()
        .name("fleetd-tray-panel-fetch".into())
        .spawn(move || {
            let hwnd = hwnd_addr as HWND;
            let lines = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                panel_fetch_lines(seat.as_deref())
            }))
            .unwrap_or_else(|_| {
                vec![
                    "远程旗舰数据读取失败 — 下个刷新周期自动重试".into(),
                    String::new(),
                    "（面板每 5 秒重试，无需重开窗口）".into(),
                ]
            });
            set_panel_lines(lines);
            unsafe {
                PostMessageW(hwnd, WM_PANEL_DATA, 0, 0);
            }
            G_FETCH_INFLIGHT.store(false, Ordering::SeqCst);
        })
        .is_ok();
    if !spawned {
        G_FETCH_INFLIGHT.store(false, Ordering::SeqCst);
    }
}

/// The HTTP-plane panel body: the fleet stream view (every seat's line,
/// live transcript tails under the busy ones) or one seat's detail view.
/// Every network read is bounded (health ≤4 s; each SSE tail ≤1.2 s, at
/// most three per refresh) so the worst case stays ~8 s on a dead link.
fn panel_fetch_lines(seat: Option<&str>) -> Vec<String> {
    let Some(health) = crate::stream::health_fetch() else {
        return vec![
            "旗舰不可达 — 本机 socket 与远程 HTTP 均无应答".into(),
            String::new(),
            "（任何一侧恢复后面板自动刷新，无需重开窗口）".into(),
        ];
    };
    let base = crate::stream::base_url();
    let auth = crate::stream::auth_header();
    match seat {
        None => {
            // Live tails for the working seats only — idle seats have
            // nothing to stream, and the health doc is worst-first so the
            // working ones lead the list. Three tails cap the refresh cost.
            // state "active" is the stream-seat runner's channel state,
            // invisible to inflight (queue counters) — the 12-05 imac
            // acceptance caught kode mid-turn reading as idle there.
            let busy: Vec<String> = crate::board::seat_views(&health)
                .into_iter()
                .filter(|v| v.inflight > 0 || v.level == "busy" || v.state.as_deref() == Some("active"))
                .map(|v| v.seat)
                .take(3)
                .collect();
            let live: Vec<(String, Vec<String>)> = match base.as_deref() {
                Some(b) => busy
                    .iter()
                    .map(|s| {
                        (
                            s.clone(),
                            crate::stream::sse_tail_once(b, s, auth.as_deref(), 1200, 4),
                        )
                    })
                    .collect(),
                None => Vec::new(),
            };
            crate::stream::fleet_stream_lines(&health, &live)
        }
        Some(name) => {
            let tail = match base.as_deref() {
                Some(b) => crate::stream::sse_tail_once(b, name, auth.as_deref(), 1200, 10),
                None => Vec::new(),
            };
            crate::stream::seat_stream_lines(&health, name, &tail)
        }
    }
}

/// Run a seat's attach command: tmux locally, ssh+tmux remotely (the pure
/// builder in board.rs; it returns None for unplaced seats and refuses any
/// name that is not plain). The console window is the attach session —
/// closing it detaches.
unsafe fn do_attach(idx: usize) {
    let (seats, self_host) = {
        let s = G_SEATS.lock().ok();
        let h = G_SELF_HOST.lock().ok();
        (
            s.map(|s| s.clone()).unwrap_or_default(),
            h.map(|h| h.clone()).unwrap_or_default(),
        )
    };
    let Some(v) = seats.get(idx) else {
        return;
    };
    if let Some(cmd) = crate::board::attach_command(&v.seat, &v.host, &self_host) {
        let params = cmd.strip_prefix("cmd ").unwrap_or(&cmd).to_string();
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let verb = utf16("open");
        let file = utf16("cmd.exe");
        let args = utf16(&params);
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            args.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL as _,
        );
    }
}

/// Copy a seat's attach command line to the clipboard (FLEET-DESKTOP-UI-001
/// leg 3): the exact string the attach row would run, handed to the
/// operator's terminal instead of executed. Silent on purpose — the paste is
/// the confirmation; a refused name (unplaced seat) just does nothing, the
/// same contract as the attach row.
unsafe fn do_copy_attach(idx: usize) {
    let (seats, self_host) = {
        let s = G_SEATS.lock().ok();
        let h = G_SELF_HOST.lock().ok();
        (
            s.map(|s| s.clone()).unwrap_or_default(),
            h.map(|h| h.clone()).unwrap_or_default(),
        )
    };
    let Some(v) = seats.get(idx) else {
        return;
    };
    let Some(cmd) = crate::board::attach_command(&v.seat, &v.host, &self_host) else {
        return;
    };
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    const CF_UNICODETEXT: u32 = 13;
    let mut wide: Vec<u16> = cmd.encode_utf16().collect();
    wide.push(0);
    let handle = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
    if handle.is_null() {
        return;
    }
    let dst = GlobalLock(handle);
    if dst.is_null() {
        GlobalFree(handle);
        return;
    }
    std::ptr::copy_nonoverlapping(wide.as_ptr(), dst as *mut u16, wide.len());
    GlobalUnlock(handle);
    // A null owner works for a write from a hidden tray window; on success
    // the clipboard owns the allocation, on refusal we free it ourselves.
    if OpenClipboard(std::ptr::null_mut()) != 0 {
        EmptyClipboard();
        SetClipboardData(CF_UNICODETEXT, handle as _);
        CloseClipboard();
    } else {
        GlobalFree(handle);
    }
}

/// The panel's own window proc: text drawn straight from socket data.
unsafe extern "system" fn panel_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_TIMER if wparam == PANEL_TIMER_ID => {
            refresh_panel(hwnd);
            0
        }
        // The HTTP fetch worker finished composing fresh lines: repaint
        // from G_PANEL_LINES (the UI thread itself never touched network).
        m if m == WM_PANEL_DATA => {
            InvalidateRect(hwnd, std::ptr::null(), 1);
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc: HDC = BeginPaint(hwnd, &mut ps);
            let white = CreateSolidBrush(0x00FF_FFFF); // COLORREF 0x00BBGGRR
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            FillRect(hdc, &rc, white as HBRUSH);
            DeleteObject(white as HGDIOBJ);
            let font = windows_sys::Win32::Graphics::Gdi::GetStockObject(17); // DEFAULT_GUI_FONT
            let old = SelectObject(hdc, font);
            SetBkMode(hdc, 1); // TRANSPARENT
            SetTextColor(hdc, 0x0020_1010);
            let lines = G_PANEL_LINES
                .lock()
                .ok()
                .map(|s| s.clone())
                .unwrap_or_default();
            for (i, line) in lines.iter().enumerate() {
                let wide = utf16(line);
                let mut rc_line = RECT {
                    left: 16,
                    top: 12 + (i as i32) * 20,
                    right: rc.right - 16,
                    bottom: 12 + (i as i32) * 20 + 20,
                };
                DrawTextW(
                    hdc,
                    wide.as_ptr(),
                    (wide.len() as i32) - 1, // drop the trailing NUL
                    &mut rc_line,
                    0x0000_0020, // DT_SINGLELINE
                );
            }
            SelectObject(hdc, old);
            EndPaint(hwnd, &ps);
            0
        }
        WM_CLOSE => {
            KillTimer(hwnd, PANEL_TIMER_ID);
            G_PANEL_OPEN.store(false, Ordering::SeqCst);
            G_PANEL_HWND.store(0, Ordering::SeqCst);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            // No PostQuitMessage: the panel dies, the tray keeps living.
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Pull version + in-flight off the flagship socket. None = disconnected.
fn fetch_status() -> Option<(String, i64)> {
    socket_fetch("status").and_then(|json| parse_status(&json))
}

/// Write a UTF-16 tooltip (NUL-terminated, 127 chars max) into the tray icon.
unsafe fn set_tooltip(nid: &mut NOTIFYICONDATAW, tip: &str) {
    let wide: Vec<u16> = tip
        .encode_utf16()
        .take(127)
        .chain(std::iter::once(0))
        .collect();
    for (i, w) in wide.iter().enumerate().take(128) {
        nid.szTip[i] = *w;
    }
    Shell_NotifyIconW(NIM_MODIFY, nid);
}

/// One frame's raw RGBA pixels (top-down rows, as PIL writes them).
pub fn frame(idx: usize) -> &'static [u8] {
    let i = idx % FRAME_COUNT;
    &FRAME_DATA[i * FRAME_LEN..(i + 1) * FRAME_LEN]
}

/// Build an HICON from one frame: RGBA -> BGRA, blit into a 32-bit DIB section,
/// then CreateIconIndirect with a 1bpp AND mask (alpha drives transparency).
/// `gray` desaturates the pixels first — the disconnected face (FLEETD-TRAY-002:
/// socket unreachable → the gear visibly stops, no color, no rotation).
fn rgba_to_icon(rgba: &[u8], gray: bool) -> HICON {
    let mut bgra = vec![0u8; FRAME_LEN];
    for (src, dst) in rgba.chunks_exact(4).zip(bgra.chunks_exact_mut(4)) {
        let (r, g, b, a) = (src[0], src[1], src[2], src[3]);
        let (r, g, b) = if gray {
            let y = ((r as u32 * 77 + g as u32 * 151 + b as u32 * 28) >> 8) as u8;
            (y, y, y)
        } else {
            (r, g, b)
        };
        dst[0] = b; // B
        dst[1] = g; // G
        dst[2] = r; // R
        dst[3] = a;
    }
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: WIDTH as i32,
            biHeight: -(HEIGHT as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        // Raw pointer type matches the windows-sys CreateDIBSection signature;
        // tray stays free of any fleetd-internal crate dependency.
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(
            std::ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if dib.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        let mut ii: ICONINFO = std::mem::zeroed();
        ii.fIcon = 1;
        ii.hbmColor = dib;
        ii.hbmMask = CreateBitmap(WIDTH as i32, HEIGHT as i32, 1, 1, std::ptr::null());
        let icon = CreateIconIndirect(&ii);

        DeleteObject(ii.hbmMask as HGDIOBJ);
        DeleteObject(dib as HGDIOBJ);
        icon
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_TIMER if wparam == TIMER_ID => {
            let nid_ptr = G_NID.load(Ordering::SeqCst) as *mut NOTIFYICONDATAW;
            if nid_ptr.is_null() {
                return 0;
            }
            let nid = &mut *nid_ptr;
            // One status round trip drives everything: rotation speed,
            // tooltip, menu status line. Local socket first, the flagship's
            // HTTP health face as the ship's fallback. The tray must never
            // die because the flagship hiccuped — failure just means
            // "disconnected".
            match tick_status() {
                Some((line, busy)) => {
                    G_CONNECTED.store(true, Ordering::SeqCst);
                    // Rotate: advance frame, swap HICON, free the previous one.
                    static FRAME_IDX: AtomicIsize = AtomicIsize::new(0);
                    let idx = (FRAME_IDX.load(Ordering::SeqCst) + 1) as usize % FRAME_COUNT;
                    FRAME_IDX.store(idx as isize, Ordering::SeqCst);
                    let next = rgba_to_icon(frame(idx), false);
                    if !next.is_null() {
                        let old = nid.hIcon;
                        nid.hIcon = next;
                        Shell_NotifyIconW(NIM_MODIFY, nid);
                        if !old.is_null() {
                            DestroyIcon(old);
                        }
                    }
                    set_tooltip(nid, &line);
                    set_status(line);
                    SetTimer(hwnd, TIMER_ID, cadence_ms(busy), None);
                }
                None => {
                    if G_CONNECTED.swap(false, Ordering::SeqCst) {
                        // just went down: gray the gear once, stop rotating
                        let gray = rgba_to_icon(frame(0), true);
                        if !gray.is_null() {
                            let old = nid.hIcon;
                            nid.hIcon = gray;
                            Shell_NotifyIconW(NIM_MODIFY, nid);
                            if !old.is_null() {
                                DestroyIcon(old);
                            }
                        }
                        let line = "fleetd — flagship 未运行 (flagship.sock 未连)".to_string();
                        set_tooltip(nid, &line);
                        set_status(line);
                    }
                    // Gentle retry cadence, no rotation, no retry storm.
                    SetTimer(hwnd, TIMER_ID, RETRY_MS, None);
                }
            }
            0
        }
        // Tray icon callback: low word of lparam = mouse message.
        m if m == WM_APP + 1 && (lparam as u32 & 0xffff) == WM_RBUTTONUP => {
            // Foreground trick: the menu needs its owner window foreground or
            // it won't dismiss on outside click (classic Shell_NotifyIcon quirk).
            SetForegroundWindow(hwnd);
            // Refresh the seat snapshot so the seats block shows the fleet as
            // of right now (one socket round trip on this thread, bounded by
            // the 2 s recv timeout — the same cost refresh_panel already pays).
            refresh_seats();
            let menu = build_menu();
            if !menu.is_null() {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                TrackPopupMenu(
                    menu,
                    TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    std::ptr::null(),
                );
                DestroyMenu(menu);
            }
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xffff;
            match id {
                // Hidden path since TRAY-MENU-DEDUP: no row sends 101, the
                // arm stays so the native panel is one menu row away.
                MENU_OPEN_PANEL => open_panel(),
                // The seat stream view (FLEET-REMOTE-VIEW-001 face 2) — the
                // fleet panel with live transcript lines under busy seats.
                MENU_STREAM => open_panel(),
                MENU_BOARD => {
                    let url = crate::board::resolve_board_url();
                    unsafe { open_url(&url) };
                }
                MENU_QUIT => {
                    G_EXIT.store(true, Ordering::SeqCst);
                    // Ask the whole process to leave: tray is advisory only,
                    // and the user clicked Quit — serve should shut down.
                    std::process::exit(0);
                }
                _ => {}
            }
            // Seat rows (TRAY-HEALTH-001): detail opens the panel in that
            // seat's view, attach shells out. Guards re-check the snapshot —
            // an id for a seat the snapshot no longer has just does nothing.
            let idx = id.wrapping_sub(MENU_SEAT_BASE);
            if idx < crate::board::MAX_MENU_SEATS {
                let name = G_SEATS
                    .lock()
                    .ok()
                    .and_then(|s| s.get(idx).map(|v| v.seat.clone()));
                if let Some(name) = name {
                    unsafe { open_seat_detail(&name) };
                }
                return 0;
            }
            let idx = id.wrapping_sub(MENU_SEAT_ATTACH_BASE);
            if idx < crate::board::MAX_MENU_SEATS {
                unsafe { do_attach(idx) };
                return 0;
            }
            let idx = id.wrapping_sub(MENU_SEAT_COPY_BASE);
            if idx < crate::board::MAX_MENU_SEATS {
                unsafe { do_copy_attach(idx) };
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Spawn the tray on a dedicated thread. Returns a handle whose drop asks the
/// tray to remove its icon and exit; failures are silent by design.
/// Window-thread handle for the standalone tray process (main blocks on
/// it: a returning main = process exit = instant tray death, seen live on
/// cuihaitao 2026-11-27).
static TRAY_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

pub fn spawn() -> Option<StopHandle> {
    let handle = std::thread::Builder::new()
        .name("fleetd-tray".into())
        .spawn(move || unsafe {
            let class_name: Vec<u16> = "FleetdTrayHost\0".encode_utf16().collect();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: GetModuleHandleW(std::ptr::null()),
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }

            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_APP + 1;
            nid.hIcon = rgba_to_icon(frame(0), false);
            let tip: Vec<u16> = "fleetd - ship running\0".encode_utf16().collect();
            for (i, &w) in tip.iter().enumerate().take(127) {
                nid.szTip[i] = w;
            }
            Shell_NotifyIconW(NIM_ADD, &nid);
            G_NID.store(&mut nid as *mut _ as isize, Ordering::SeqCst);

            SetTimer(hwnd, TIMER_ID, 1200, None); // start idle; first tick re-arms by load

            // Message loop: serves the timer and keeps the window alive.
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if G_EXIT.load(Ordering::SeqCst) {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            KillTimer(hwnd, TIMER_ID);
            Shell_NotifyIconW(NIM_DELETE, &nid);
            if !nid.hIcon.is_null() {
                DestroyIcon(nid.hIcon);
            }
        })
        .ok()?;
    if let Ok(mut slot) = TRAY_THREAD.lock() {
        let prev = slot.replace(handle);
        if let Some(prev) = prev {
            let _ = prev.join();
        }
    }
    Some(StopHandle)
}

/// Blocks the main thread of the standalone process: the process lives as
/// long as the window thread does; the menu quit path calls process::exit(0)
/// and ends the process directly, no cross-thread coordination needed.
pub fn wait_forever() {
    loop {
        let handle = TRAY_THREAD.lock().ok().and_then(|mut s| s.take());
        if let Some(h) = handle {
            let _ = h.join();
            std::process::exit(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

pub struct StopHandle;

impl Drop for StopHandle {
    fn drop(&mut self) {
        G_EXIT.store(true, Ordering::SeqCst);
        let nid_ptr = G_NID.swap(0, Ordering::SeqCst) as *mut NOTIFYICONDATAW;
        if !nid_ptr.is_null() {
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, nid_ptr);
                PostQuitMessage(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_frames_present_and_distinct() {
        assert_eq!(FRAME_DATA.len(), FRAME_LEN * FRAME_COUNT);
        for i in 0..FRAME_COUNT {
            assert_eq!(frame(i).len(), FRAME_LEN, "frame {i} length");
        }
        let diff = frame(0)
            .iter()
            .zip(frame(1).iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(diff > 100, "rotation must change pixels ({diff} bytes)");
    }

    #[test]
    fn cadence_speeds_up_with_load_and_clamps() {
        assert_eq!(cadence_ms(0), 1200); // idle drift
        assert_eq!(cadence_ms(1), 800);
        assert_eq!(cadence_ms(2), 400);
        assert_eq!(cadence_ms(3), 400); // 800/3=266 → clamp 400
        assert_eq!(cadence_ms(50), 400); // clamp: never faster than legible
        assert_eq!(cadence_ms(-3), 1200); // negative reads as idle
    }

    #[test]
    fn frames_are_wood_colored() {
        // User choice: light oak #C8A165 = (200, 161, 101).
        let woodish = frame(0)
            .chunks_exact(4)
            .filter(|p| {
                (p[0] as i32 - 200).abs() < 40
                    && (p[1] as i32 - 161).abs() < 40
                    && (p[2] as i32 - 101).abs() < 40
            })
            .count();
        assert!(woodish > 500, "expected wood pixels, got {woodish}");
    }

    #[test]
    fn status_json_contract_is_pinned() {
        assert_eq!(
            parse_status(r#"{"version":"0.1.0","in_flight":3}"#),
            Some(("0.1.0".into(), 3))
        );
        assert_eq!(parse_status("not json"), None);
        assert_eq!(parse_status(r#"{"error":"x"}"#), None);
        assert_eq!(parse_status(r#"{"version":"0.1.0"}"#), None);
    }

    #[test]
    fn build_menu_renders_the_pure_plan() {
        // Walk the real HMENU (Windows CI, and wine on the Linux seats): with
        // no seats the shell menu must be exactly the base plan in menu.rs —
        // disabled status row, separator, one board row carrying MENU_BOARD,
        // separator, one quit row carrying MENU_QUIT — and never the native
        // panel's id (TRAY-MENU-DEDUP: the panel is a hidden path).
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, MF_BYPOSITION,
        };
        unsafe {
            let menu = build_menu_with(&[]);
            assert!(!menu.is_null());
            let rows = crate::menu::menu_rows();
            let count = GetMenuItemCount(menu);
            assert_eq!(count as usize, rows.len(), "one HMENU item per planned row");
            let mut acting_ids = Vec::new();
            for pos in 0..count {
                let state = GetMenuState(menu, pos as u32, MF_BYPOSITION);
                let mut buf = [0u16; 128];
                let len = GetMenuStringW(
                    menu,
                    pos as u32,
                    buf.as_mut_ptr(),
                    buf.len() as i32,
                    MF_BYPOSITION,
                );
                let label = String::from_utf16_lossy(&buf[..len as usize]);
                match rows[pos as usize] {
                    MenuRow::Separator => {
                        assert_ne!(state & MF_SEPARATOR, 0, "row {pos} must be a separator");
                    }
                    MenuRow::Status => {
                        assert_ne!(
                            state & MF_DISABLED,
                            0,
                            "row {pos} must be the disabled status line"
                        );
                        assert!(label.starts_with("fleetd"), "status row reads {label:?}");
                    }
                    row => {
                        assert_eq!(
                            state & (MF_SEPARATOR | MF_DISABLED),
                            0,
                            "row {pos} must be clickable"
                        );
                        assert_eq!(label, row.label(), "row {pos} label");
                        acting_ids.push(GetMenuItemID(menu, pos) as usize);
                    }
                }
            }
            assert_eq!(acting_ids, vec![MENU_STREAM, MENU_BOARD, MENU_QUIT]);
            assert!(
                !acting_ids.contains(&MENU_OPEN_PANEL),
                "the bare native panel id stays hidden (the stream row carries its own id)"
            );
            DestroyMenu(menu);
        }
    }

    #[test]
    fn build_menu_with_seats_nests_detail_attach_and_copy() {
        // Walk the real nested popups (wine): the seats container holds one
        // submenu per seat, each carrying the detail row at MENU_SEAT_BASE+i,
        // the attach row at MENU_SEAT_ATTACH_BASE+i, and the copy-attach-
        // command row at MENU_SEAT_COPY_BASE+i (FLEET-DESKTOP-UI-001 leg 3),
        // labeled with the fleet status the pure builder renders.
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, GetSubMenu,
            MF_BYPOSITION,
        };
        let seats = vec![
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
            crate::board::SeatView {
                seat: "kode".into(),
                host: "coding".into(),
                level: "healthy".into(),
                inflight: 2,
                stuck_review: 1,
                idle_min: Some(0),
                state: Some("busy".into()),
                task: Some("j1 fleetd running 25%".into()),
            },
        ];
        unsafe {
            let menu = build_menu_with(&seats);
            assert!(!menu.is_null());
            let rows = crate::menu::menu_rows_for(&seats);
            assert_eq!(
                GetMenuItemCount(menu) as usize,
                rows.len() - seats.len() * 3,
                "flat seat rows collapse into the container"
            );
            // The container is the popup right before the first seat pair.
            let container_pos = (rows
                .iter()
                .position(|r| matches!(r, MenuRow::Seats))
                .unwrap()) as u32;
            let container = GetSubMenu(menu, container_pos as i32);
            assert!(!container.is_null(), "席位 carries a submenu");
            assert_eq!(
                GetMenuItemCount(container) as usize,
                seats.len(),
                "one entry per seat"
            );
            for (n, seat) in seats.iter().enumerate() {
                let sub = GetSubMenu(container, n as i32);
                assert!(!sub.is_null(), "seat {n} has a nested submenu");
                assert_eq!(
                    GetMenuItemCount(sub) as usize,
                    3,
                    "detail + attach + copy attach command"
                );
                let mut buf = [0u16; 128];
                let len = GetMenuStringW(container, n as u32, buf.as_mut_ptr(), 128, MF_BYPOSITION);
                let label = String::from_utf16_lossy(&buf[..len as usize]);
                let want = crate::board::seat_label(seat);
                assert_eq!(label, want, "seat {n} menu label");
                let ids = [
                    (0usize, MENU_SEAT_BASE + n, MenuRow::SeatDetail(n).label()),
                    (1, MENU_SEAT_ATTACH_BASE + n, MenuRow::SeatAttach(n).label()),
                    (
                        2,
                        MENU_SEAT_COPY_BASE + n,
                        MenuRow::SeatCopyAttach(n).label(),
                    ),
                ];
                for (pos, want_id, want_label) in ids {
                    assert_eq!(GetMenuItemID(sub, pos as i32) as usize, want_id);
                    let len = GetMenuStringW(sub, pos as u32, buf.as_mut_ptr(), 128, MF_BYPOSITION);
                    let label = String::from_utf16_lossy(&buf[..len as usize]);
                    assert_eq!(label, want_label);
                    assert_eq!(
                        GetMenuState(sub, pos as u32, MF_BYPOSITION) & MF_DISABLED,
                        0
                    );
                }
            }
            DestroyMenu(menu);
        }
    }

    #[test]
    fn socket_path_follows_the_programdata_rule() {
        // Was socket_path_follows_the_userprofile_rule, asserting
        // %USERPROFILE%\.fleetd\flagship.sock — the TRAY-001 rule. TRAY-002
        // moved the socket to ProgramData (serve runs as LocalSystem, the
        // tray as the console user: homes differ) and this assertion was
        // never followed; the windows CI test step's continue-on-error hid
        // it. Pinned to the real rule now; the env override still wins.
        std::env::set_var("FLEETD_FLAGSHIP_SOCK", "Z:\\tmp\\probe.sock");
        assert_eq!(
            afunix::socket_path().as_deref(),
            Some("Z:\\tmp\\probe.sock")
        );
        std::env::remove_var("FLEETD_FLAGSHIP_SOCK");
        let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".into());
        let expected = format!("{}\\fleetd\\flagship.sock", base.trim_end_matches('\\'));
        assert_eq!(afunix::socket_path().as_deref(), Some(expected.as_str()));
    }
}
