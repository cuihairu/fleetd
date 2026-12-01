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
//! when serve comes back. The native panel window drawn from the same socket
//! is a hidden path since TRAY-MENU-DEDUP (2026-12-01): no menu row opens
//! it, the code stays for a one-revert rollback. The menu itself is the pure
//! plan in menu.rs: status | — | board (browser, flagship board) | — |
//! quit.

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
    KillTimer, PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetTimer, TrackPopupMenu,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, HICON, HMENU, ICONINFO, MF_DISABLED, MF_SEPARATOR,
    MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_PAINT,
    WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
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

/// Status text shown as the disabled first row of the menu, e.g.
/// (Chinese) "fleetd 0.1.0 — 2 in flight". Written by the tick before the menu opens.
static G_STATUS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Panel body lines, rebuilt from the `board` socket answer every refresh.
static G_PANEL_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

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

/// Build the native panel's text from one `board` socket answer. Pure for
/// the same reason; the panel is plain text rows, socket data straight in.
fn board_lines(json: &str) -> Vec<String> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return vec!["flagship 未运行 — flagship.sock 无应答".into()],
    };
    let mut lines = Vec::new();
    let version = v["status"]["version"].as_str().unwrap_or("?");
    let busy = v["status"]["in_flight"].as_i64().unwrap_or(0);
    lines.push(format!("fleetd {version} — {busy} 在飞"));
    lines.push(String::new());
    lines.push("── 席位 ──".into());
    if let Some(arr) = v["seats"].as_array() {
        if arr.is_empty() {
            lines.push("（无席位）".into());
        }
        for s in arr {
            lines.push(format!(
                "{:<14} {:<10} open:{} blocked:{} notes:{} review:{}",
                s["seat"].as_str().unwrap_or("?"),
                s["state"].as_str().unwrap_or("?"),
                s["open"].as_i64().unwrap_or(0),
                s["blocked"].as_i64().unwrap_or(0),
                s["notes"].as_i64().unwrap_or(0),
                s["review"].as_i64().unwrap_or(0),
            ));
        }
    }
    lines.push(String::new());
    lines.push("── 派单（最近）──".into());
    if let Some(arr) = v["dispatches"].as_array() {
        for d in arr.iter().take(12) {
            let id = match &d["id"] {
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::String(s) => s.clone(),
                _ => "?".into(),
            };
            lines.push(format!(
                "{:<18} {:<12} {:<8} {}",
                id,
                d["repo"].as_str().unwrap_or("?"),
                d["status"].as_str().unwrap_or("?"),
                d["seat"].as_str().unwrap_or("-"),
            ));
        }
    }
    lines.push(String::new());
    lines.push("── 事件（最近）──".into());
    if let Some(arr) = v["events"].as_array() {
        for e in arr.iter().take(10) {
            let note: String = e["note"].as_str().unwrap_or("").chars().take(56).collect();
            lines.push(format!("{}  {}", e["kind"].as_str().unwrap_or("?"), note));
        }
    }
    lines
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

/// Build the context menu by rendering the pure plan (menu::menu_rows, pinned
/// by a unit test on every platform). Returns the menu; caller destroys it.
unsafe fn build_menu() -> HMENU {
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
    for row in crate::menu::menu_rows() {
        match row {
            MenuRow::Status => {
                let wide = utf16(&status);
                AppendMenuW(menu, MF_DISABLED, 0, wide.as_ptr());
            }
            MenuRow::Separator => {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            }
            // The board in the browser, not the native panel — the web board
            // carries the dual views + host drilldown (DASH-3a).
            MenuRow::Board => {
                let wide = utf16(row.label());
                AppendMenuW(menu, MF_STRING, MENU_BOARD, wide.as_ptr());
            }
            MenuRow::Quit => {
                let wide = utf16(row.label());
                AppendMenuW(menu, MF_STRING, MENU_QUIT, wide.as_ptr());
            }
        }
    }
    menu
}

/// Open the native panel window (FLEETD-TRAY-002: socket data drawn by the
/// process itself — no browser, no URL, nothing to shell out to). Retired
/// from the menu by TRAY-MENU-DEDUP (12-01 user order "duplicate panels"); kept whole so
/// the rollback is adding one row, not rewriting the panel.
unsafe fn open_panel() {
    if G_PANEL_OPEN.load(Ordering::SeqCst) {
        return; // one panel at a time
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
    let title: Vec<u16> = "fleetd 面板\0".encode_utf16().collect();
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
    refresh_panel(hwnd);
    // First repaint lands immediately; the timer keeps the data fresh.
    SetTimer(hwnd, PANEL_TIMER_ID, RETRY_MS, None);
}

/// Pull one `board` answer off the socket and queue a repaint. Runs on the
/// UI thread (the socket answers in milliseconds locally; the 2 s recv
/// timeout is the worst case while the flagship is down).
unsafe fn refresh_panel(hwnd: HWND) {
    let lines = match afunix::fetch("board") {
        Some(json) => board_lines(&json),
        None => vec![
            "flagship 未运行 — 5 秒后重试 flagship.sock".into(),
            String::new(),
            "（serve 起来后面板自动恢复，无需重开窗口）".into(),
        ],
    };
    if let Ok(mut slot) = G_PANEL_LINES.lock() {
        *slot = lines;
    }
    InvalidateRect(hwnd, std::ptr::null(), 1);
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
    afunix::fetch("status").and_then(|json| parse_status(&json))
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
            // One socket round trip drives everything: rotation speed,
            // tooltip, menu status line. The tray must never die because
            // the flagship hiccuped — failure just means "disconnected".
            match fetch_status() {
                Some((version, busy)) => {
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
                    let line = format!("fleetd {version} — {busy} 在飞");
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
            match wparam & 0xffff {
                // Hidden path since TRAY-MENU-DEDUP: no row sends 101, the
                // arm stays so the native panel is one menu row away.
                MENU_OPEN_PANEL => open_panel(),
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
    fn board_lines_renders_all_sections() {
        let json = r#"{
            "status": {"version":"0.1.0","in_flight":2},
            "seats": [{"seat":"fleetd","state":"busy","open":1,"blocked":0,
                       "notes":3,"review":0,"executor":"tmux"}],
            "dispatches": [{"id":181,"repo":"fleetd","status":"delivered","seat":"fleetd"}],
            "events": [{"kind":"task.watch.stall","note":"job=x no progress"}]
        }"#;
        let lines = board_lines(json);
        assert!(lines[0].contains("fleetd 0.1.0"), "{lines:?}");
        assert!(lines[0].contains("2 在飞"));
        assert!(lines.iter().any(|l| l.contains("席位")));
        assert!(lines
            .iter()
            .any(|l| l.contains("fleetd") && l.contains("busy")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("181") && l.contains("delivered")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("task.watch.stall")));
    }

    #[test]
    fn board_lines_garbage_reads_as_disconnected() {
        let lines = board_lines("<html>not ours</html>");
        assert!(lines[0].contains("未运行"), "{lines:?}");
    }

    #[test]
    fn build_menu_renders_the_pure_plan() {
        // Walk the real HMENU (Windows CI, and wine on the Linux seats): the
        // shell menu must be exactly the pure plan in menu.rs — disabled
        // status row, separator, one board row carrying MENU_BOARD,
        // separator, one quit row carrying MENU_QUIT — and never the native
        // panel's id (TRAY-MENU-DEDUP: the panel is a hidden path).
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, MF_BYPOSITION,
        };
        unsafe {
            let menu = build_menu();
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
            assert_eq!(acting_ids, vec![MENU_BOARD, MENU_QUIT]);
            assert!(
                !acting_ids.contains(&MENU_OPEN_PANEL),
                "the native panel stays hidden"
            );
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
