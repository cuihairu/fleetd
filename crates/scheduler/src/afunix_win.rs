//! Windows AF_UNIX face (FLEETD-TRAY-002, 2026-11-29): flagship.sock must
//! exist on every platform the tray runs on, same path rule as unix
//! (%USERPROFILE%\.fleetd\flagship.sock). std's windows UnixStream is
//! still nightly-only (E0658 verified on rustc 1.100, 2026-11-29), so this
//! goes through raw WinSock — AF_UNIX has been in WinSock since Windows 10
//! 1803+. The named-pipe face (D-1) keeps serving the machines CLI; this
//! face is the tray's: line protocol for the tray, HTTP fallback for other
//! local consumers — the same sniff split as the unix side.

#![cfg(target_os = "windows")]

use std::io::{Read, Write};

// Local protocol constants — defined here so the module does not depend on
// which windows-sys release exports which WinSock alias.
const AF_UNIX: i32 = 1;
const SOCK_STREAM: i32 = 1;
const SOL_SOCKET: i32 = 0xFFFF;
const SO_RCVTIMEO: i32 = 0x1006;
const MSG_PEEK: i32 = 0x2;

/// AF_UNIX address: WinSock's sockaddr_un shape (ws2def/afunix.h).
#[repr(C)]
struct SockAddrUn {
    family: u16,
    path: [u8; 108],
}

/// WinSock must be initialized once per process before any socket call.
fn ensure_wsa() {
    use windows_sys::Win32::Networking::WinSock::{WSAStartup, WSADATA};
    static WSA: std::sync::Once = std::sync::Once::new();
    WSA.call_once(|| unsafe {
        let mut data: WSADATA = std::mem::zeroed();
        WSAStartup(0x0202, &mut data);
    });
}

/// One connected AF_UNIX socket wrapped as a Read+Write stream (same shape
/// as events::NamedPipeStream, for handle_stream/handle_line_conn).
pub struct AfUnixStream {
    sock: usize,
}

impl Read for AfUnixStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use windows_sys::Win32::Networking::WinSock::recv;
        if buf.is_empty() {
            return Ok(0);
        }
        let n = unsafe { recv(self.sock as _, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }
}

impl Write for AfUnixStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use windows_sys::Win32::Networking::WinSock::send;
        if buf.is_empty() {
            return Ok(0);
        }
        let n = unsafe { send(self.sock as _, buf.as_ptr(), buf.len() as i32, 0) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl crate::events::PeerAddr for AfUnixStream {
    fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>> {
        Ok(None) // AF_UNIX carries no peer address; the socket file is the boundary
    }
}

/// Bind `sock_path` and serve forever: accept loop, per-connection protocol
/// sniff (HTTP → handle_stream, else the tray's line protocol). Blocks the
/// caller. Stale socket files from crashed runs are removed before bind.
pub fn serve(sock_path: &std::path::Path) -> anyhow::Result<()> {
    use windows_sys::Win32::Networking::WinSock::{
        accept, bind, closesocket, listen, socket, SOCKADDR,
    };
    ensure_wsa();
    if let Some(dir) = sock_path.parent() {
        std::fs::create_dir_all(dir).with_context(|| "create socket dir")?;
    }
    let _ = std::fs::remove_file(sock_path); // stale socket from a crashed run
    let path_bytes = sock_path
        .to_str()
        .context("socket path must be valid UTF-8 for WinSock AF_UNIX")?
        .as_bytes();
    if path_bytes.len() >= 108 {
        anyhow::bail!("socket path too long for AF_UNIX (108 byte limit)");
    }
    let listener = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
    if listener == usize::MAX || listener == 0 {
        return Err(anyhow::anyhow!("socket(AF_UNIX) failed: {}", last_err()));
    }
    let mut addr = SockAddrUn {
        family: AF_UNIX as u16,
        path: [0u8; 108],
    };
    addr.path[..path_bytes.len()].copy_from_slice(path_bytes);
    let bound = unsafe {
        bind(
            listener as _,
            &addr as *const SockAddrUn as *const SOCKADDR,
            std::mem::size_of::<SockAddrUn>() as i32,
        )
    };
    if bound != 0 {
        unsafe { closesocket(listener as _) };
        return Err(anyhow::anyhow!(
            "bind AF_UNIX {sock_path:?} failed: {}",
            last_err()
        ));
    }
    if unsafe { listen(listener as _, 16) } != 0 {
        unsafe { closesocket(listener as _) };
        return Err(anyhow::anyhow!("listen AF_UNIX failed: {}", last_err()));
    }
    eprintln!("fleetd flagship socket: {sock_path:?} (local tray face)");
    loop {
        let conn = unsafe { accept(listener as _, std::ptr::null_mut(), std::ptr::null_mut()) };
        if conn == usize::MAX || conn == 0 {
            eprintln!("accept error: {}", last_err());
            continue;
        }
        let mut stream = AfUnixStream { sock: conn };
        let res = serve_conn(&mut stream);
        if let Err(e) = res {
            eprintln!("event handling error: {e:#}");
        }
        unsafe { closesocket(conn as _) };
    }
}

/// Protocol sniff + dispatch, mirroring the unix side: HTTP clients keep
/// handle_stream, the tray gets handle_line_conn.
fn serve_conn(stream: &mut AfUnixStream) -> anyhow::Result<()> {
    use windows_sys::Win32::Networking::WinSock::recv;
    let mut probe = [0u8; 4];
    let n = unsafe { recv(stream.sock as _, probe.as_mut_ptr(), 4, MSG_PEEK) };
    let n = if n < 0 { 0 } else { n as usize };
    let relay_token = std::env::var("FLEETD_RELAY_TOKEN").ok().filter(|t| !t.is_empty());
    if crate::events::looks_like_http(&probe[..n.min(4)]) {
        crate::events::handle_stream(stream, relay_token.as_deref())
    } else {
        crate::events::handle_line_conn(stream)
    }
}

fn last_err() -> std::io::Error {
    std::io::Error::last_os_error()
}

use anyhow::Context as _;
