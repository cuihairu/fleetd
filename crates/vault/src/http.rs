//! Minimal HTTP GET over a local socket, for the persona Connect API (std
//! only — the tree has no HTTP client crate, and the callback face made the
//! same choice). One request per connection: `HTTP/1.0` in the request line
//! so the server answers with a plain body; a chunked answer is still
//! decoded, defensively.
//!
//! Unix (std UnixStream) and Windows (raw WinSock AF_UNIX — std's windows
//! UnixStream is still nightly-only, E0658 verified on rustc 1.100; same
//! approach as the tray's afunix face) share `parse`/`dechunk` verbatim.

use std::path::Path;
use std::time::Duration;

/// Status code plus body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

/// `GET path` on the socket with a bearer token; 10 s per attempt.
#[cfg(unix)]
pub fn get(socket: &Path, path: &str, token: &str, timeout: Duration) -> Result<Response, String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream =
        UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: persona\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write {}: {e}", socket.display()))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", socket.display()))?;
    parse(&buf).ok_or_else(|| format!("unparsable answer from {}", socket.display()))
}

/// Windows: AF_UNIX through raw WinSock (std has no stable windows
/// UnixStream). Same wire behavior as the unix branch.
#[cfg(windows)]
pub fn get(socket: &Path, path: &str, token: &str, timeout: Duration) -> Result<Response, String> {
    use std::os::windows::ffi::OsStrExt;

    // WinSock must be initialized once per process before any socket call.
    fn ensure_wsa() {
        use windows_sys::Win32::Networking::WinSock::{WSAStartup, WSADATA};
        static WSA: std::sync::Once = std::sync::Once::new();
        WSA.call_once(|| unsafe {
            let mut data: WSADATA = std::mem::zeroed();
            WSAStartup(0x0202, &mut data);
        });
    }

    // Local protocol constants — same reasoning as the tray face: no
    // dependence on which windows-sys release exports which alias.
    const AF_UNIX: i32 = 1;
    const SOCK_STREAM: i32 = 1;
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_RCVTIMEO: i32 = 0x1006;
    /// WinSock sockaddr_un sun_path length.
    const PATH_LEN: usize = 108;

    #[repr(C)]
    struct SockaddrUn {
        family: u16,
        path: [u8; PATH_LEN],
    }

    ensure_wsa();
    let sock =
        unsafe { windows_sys::Win32::Networking::WinSock::socket(AF_UNIX, SOCK_STREAM, 0) };
    if sock == windows_sys::Win32::Networking::WinSock::INVALID_SOCKET {
        return Err(format!("{}: socket() failed", socket.display()));
    }

    // A socket path is bytes on unix and UTF-16 on Windows; the persona
    // face on Windows uses the same short ASCII paths as the tray's
    // flagship.sock, so encode wide and truncate to the sun_path limit.
    let mut bytes = socket
        .as_os_str()
        .encode_wide()
        .flat_map(|c| c.to_ne_bytes())
        .collect::<Vec<u8>>();
    bytes.truncate(PATH_LEN - 1); // leave a NUL terminator
    let mut addr = SockaddrUn {
        family: AF_UNIX as u16,
        path: [0u8; PATH_LEN],
    };
    addr.path[..bytes.len()].copy_from_slice(&bytes);

    let rc = unsafe {
        windows_sys::Win32::Networking::WinSock::connect(
            sock,
            &addr as *const SockaddrUn
                as *const windows_sys::Win32::Networking::WinSock::SOCKADDR,
            std::mem::size_of::<SockaddrUn>() as i32,
        )
    };
    if rc != 0 {
        unsafe { windows_sys::Win32::Networking::WinSock::closesocket(sock) };
        return Err(format!("{}: connect failed", socket.display()));
    }

    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as u32;
    unsafe {
        windows_sys::Win32::Networking::WinSock::setsockopt(
            sock,
            SOL_SOCKET,
            SO_RCVTIMEO,
            &(timeout_ms as i32) as *const i32 as *const u8,
            4,
        );
    }

    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: persona\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    let req_bytes = req.as_bytes();
    let mut sent = 0usize;
    while sent < req_bytes.len() {
        let n = unsafe {
            windows_sys::Win32::Networking::WinSock::send(
                sock,
                req_bytes[sent..].as_ptr(),
                (req_bytes.len() - sent) as i32,
                0,
            )
        };
        if n <= 0 {
            unsafe { windows_sys::Win32::Networking::WinSock::closesocket(sock) };
            return Err(format!("write {}: send failed", socket.display()));
        }
        sent += n as usize;
    }

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = unsafe {
            windows_sys::Win32::Networking::WinSock::recv(
                sock,
                chunk.as_mut_ptr(),
                chunk.len() as i32,
                0,
            )
        };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        if buf.len() > 4 * 1024 * 1024 {
            break; // sane cap: the Connect API answers are tiny
        }
    }
    unsafe { windows_sys::Win32::Networking::WinSock::closesocket(sock) };
    parse(&buf).ok_or_else(|| format!("unparsable answer from {}", socket.display()))
}

/// Split a raw answer into status and (de-chunked) body.
pub fn parse(raw: &[u8]) -> Option<Response> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let status = lines
        .next()?
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())?;
    let chunked = lines.any(|l| {
        l.split_once(':')
            .map(|(k, v)| {
                k.eq_ignore_ascii_case("transfer-encoding")
                    && v.trim().eq_ignore_ascii_case("chunked")
            })
            .unwrap_or(false)
    });
    let body = if chunked {
        dechunk(body)?
    } else {
        body.to_string()
    };
    Some(Response { status, body })
}

/// Decode a chunked body: `<hex size>\r\n<data>\r\n…` until a 0 size.
pub fn dechunk(body: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let (size_line, tail) = rest.split_once("\r\n")?;
        let size = usize::from_str_radix(size_line.trim().split(';').next()?.trim(), 16).ok()?;
        if size == 0 {
            return Some(out);
        }
        if tail.len() < size {
            return None;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].strip_prefix("\r\n")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_status_plain_and_chunked_bodies() {
        let r = parse(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}")
            .unwrap();
        assert_eq!((r.status, r.body.as_str()), (200, "{\"ok\":true}"));
        let r = parse(b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"ok\"\r\n7\r\n:false}\r\n0\r\n\r\n").unwrap();
        assert_eq!(r.status, 401);
        assert_eq!(r.body, "{\"ok\":false}");
        assert!(parse(b"garbage").is_none());
        assert!(parse(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nx\r\n0\r\n\r\n"
        )
        .is_none());
    }
}
