//! AF_UNIX client for the tray (FLEETD-TRAY-002, 2026-11-29): the tray's
//! whole data plane is one local socket file, `%USERPROFILE%\.fleetd\
//! flagship.sock` — no TCP, no ports, no HTTP anywhere. std's windows
//! UnixStream is still nightly-only (E0658 verified on rustc 1.100), so
//! this goes through raw WinSock: AF_UNIX has been in WinSock since
//! Windows 10 1803+, and the tray already ships windows-sys.

#![cfg(target_os = "windows")]

use windows_sys::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, socket, WSAStartup, SOCKADDR, WSADATA,
};

// Local protocol constants — same reasoning as the serve-side module: no
// dependence on which windows-sys release exports which alias.
const AF_UNIX: i32 = 1;
const SOCK_STREAM: i32 = 1;
const SOL_SOCKET: i32 = 0xFFFF;
const SO_RCVTIMEO: i32 = 0x1006;
/// Recv timeout so a half-dead flagship can't freeze the tray thread.
const TIMEOUT_MS: u32 = 2000;
/// WinSock sockaddr_un sun_path length.
const PATH_LEN: usize = 108;

/// WinSock must be initialized once per process before any socket call.
fn ensure_wsa() {
    static WSA: std::sync::Once = std::sync::Once::new();
    WSA.call_once(|| unsafe {
        let mut data: WSADATA = std::mem::zeroed();
        WSAStartup(0x0202, &mut data);
    });
}

/// The socket file the flagship serve face binds (same rule on every
/// platform: <home>\.fleetd\flagship.sock). FLEETD_FLAGSHIP_SOCK overrides.
pub fn socket_path() -> Option<String> {
    if let Ok(p) = std::env::var("FLEETD_FLAGSHIP_SOCK") {
        if !p.is_empty() {
            return Some(p);
        }
    }
    // Same rule as the serve side (events::flagship_socket_path): the
    // flagship service runs as LocalSystem, the tray as the console user —
    // homes differ, so the shared spot is ProgramData, not a profile.
    let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".into());
    Some(format!(
        "{}\\fleetd\\flagship.sock",
        base.trim_end_matches('\\')
    ))
}

/// AF_UNIX address (ws2def/afunix.h shape).
#[repr(C)]
struct SockAddrUn {
    family: u16,
    path: [u8; PATH_LEN],
}

/// One line command in, the whole JSON answer out (the serve side writes
/// one document then closes). None = flagship not listening / timeout —
/// the tray renders disconnected, it never crashes on this.
pub fn fetch(cmd: &str) -> Option<String> {
    let path = socket_path()?;
    let path_bytes = path.as_bytes();
    if path_bytes.len() >= PATH_LEN {
        return None;
    }
    ensure_wsa();
    let sock = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
    if sock == usize::MAX || sock == 0 {
        return None;
    }
    // Recv timeout: a hung flagship must not freeze the tray's UI thread.
    let t = TIMEOUT_MS;
    unsafe {
        setsockopt(
            sock as _,
            SOL_SOCKET,
            SO_RCVTIMEO,
            t.to_ne_bytes().as_ptr(),
            4,
        );
    }
    let mut addr = SockAddrUn {
        family: AF_UNIX as u16,
        path: [0u8; PATH_LEN],
    };
    addr.path[..path_bytes.len()].copy_from_slice(path_bytes);
    let connected = unsafe {
        connect(
            sock as _,
            &addr as *const SockAddrUn as *const SOCKADDR,
            std::mem::size_of::<SockAddrUn>() as i32,
        )
    };
    if connected != 0 {
        unsafe { closesocket(sock as _) };
        return None;
    }
    let mut cmd_b = cmd.as_bytes().to_vec();
    cmd_b.push(b'\n');
    let mut sent = 0usize;
    while sent < cmd_b.len() {
        let n = unsafe {
            send(
                sock as _,
                cmd_b[sent..].as_ptr(),
                (cmd_b.len() - sent) as i32,
                0,
            )
        };
        if n <= 0 {
            unsafe { closesocket(sock as _) };
            return None;
        }
        sent += n as usize;
    }
    let mut body = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = unsafe { recv(sock as _, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n <= 0 {
            break;
        }
        body.extend_from_slice(&buf[..n as usize]);
        if body.len() > 4 * 1024 * 1024 {
            break;
        }
    }
    unsafe { closesocket(sock as _) };
    Some(String::from_utf8_lossy(&body).to_string())
}
