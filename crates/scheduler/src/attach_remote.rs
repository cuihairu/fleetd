//! Remote seat attach (ATTACH-REMOTE-001): watch any seat from any machine
//! by consuming the flagship's seat stream over its HTTP face, instead of
//! needing a tmux pane or a local channel dir.
//!
//! The local `seat attach` reads the seat's own channel transcript on the
//! box that runs the seat. From a work computer none of that exists, so
//! the watch rides the flagship's `GET /v1/seats/<seat>/stream` SSE, which
//! replays the transcript tail and then follows live. Attaching is
//! strictly read-only: the stream is a projection of the transcript, so
//! ctrl-c closes a pipe and the seat's own turn keeps running.
//!
//! No HTTP client crate is in the workspace — the board's HTTP is
//! hand-rolled — so this speaks HTTP/1.1 over a plain TCP connection,
//! same shape as `iroh_liveness::http_get`, except it never closes early:
//! the body is an endless event stream.
//!
//! The relay arm (`--via relay`) is the fallback for machines with no
//! route to the flagship's HTTP face at all; it is a thin wrapper over
//! the existing `relay exec` channel.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// One end of the HTTP stream: where to connect, where to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTarget {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Default port of the flagship's public HTTP face.
pub const DEFAULT_PORT: u16 = 3790;

/// Parse `--via <url>` into a stream target. Only plain HTTP is accepted:
/// there is no TLS stack in the workspace, and the flagship's face is an
/// intranet one. HTTPS callers reach it through the board's edge, which
/// terminates TLS upstream.
pub fn target_from_url(url: &str) -> Result<StreamTarget, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported --via url {url:?}: only http:// is accepted"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("unsupported --via url {url:?}: no host"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            if h.is_empty() {
                return Err(format!("unsupported --via url {url:?}: no host"));
            }
            (h.to_string(), p.parse::<u16>().map_err(|_| format!("bad port in {url:?}"))?)
        }
        None => (authority.to_string(), DEFAULT_PORT),
    };
    if !path.starts_with('/') {
        return Err(format!("unsupported --via url {url:?}: no path"));
    }
    Ok(StreamTarget { host, port, path: path.to_string() })
}

/// Read a seat's stream on the flagship's HTTP face and render it into
/// the local terminal. `follow` bounds how long a non-following attach
/// may stay connected: the endpoint replays the tail first, so even a
/// one-shot read lands a useful snapshot.
pub fn attach(
    target: &StreamTarget,
    seat: &str,
    follow: bool,
    timeout: Duration,
    auth: Option<&str>,
) -> Result<(), String> {
    let path = format!("/v1/seats/{}/stream", sanitize_seat(seat)?);
    let path = if target.path.is_empty() || target.path == "/" {
        path
    } else {
        format!("{}{}", target.path.trim_end_matches('/'), path)
    };
    let addrs: Vec<SocketAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {e}", target.host))?
        .collect();
    let mut stream: Option<TcpStream> = None;
    let mut last = String::new();
    for a in &addrs {
        match TcpStream::connect_timeout(a, timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = format!("{a}: {e}"),
        }
    }
    let mut stream = stream.ok_or_else(|| format!("connect {last}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| format!("set write timeout: {e}"))?;
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: fleetd-attach-remote\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\n",
        target.host, target.port
    );
    // A credential header the caller's edge imposes — the public board
    // sits behind nginx basic auth, so a remote attach that carries no
    // Authorization line gets a 401 and never sees the stream. The value
    // is a complete header line's worth (e.g. "Basic <b64>"); anything
    // with a control character is refused rather than smuggled into the
    // head.
    if let Some(value) = auth {
        if value.chars().any(|c| c.is_control()) {
            return Err("the Authorization value contains a control character".to_string());
        }
        request.push_str(&format!("Authorization: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write request: {e}"))?;
    // Read the response head line by line, stopping at the blank line
    // that ends it — the body starts right there, and the reader below
    // picks it up (read_line never crosses a newline, so no SSE frame is
    // swallowed into the head).
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("read status line: {e}"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "no status line in the flagship's answer".to_string())?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "the flagship answered {status}: {seat} stream refused"
        ));
    }
    let mut header = String::new();
    loop {
        header.clear();
        reader
            .read_line(&mut header)
            .map_err(|e| format!("read header: {e}"))?;
        if header.trim().is_empty() {
            break;
        }
    }
    // The body: SSE frames. Read until EOF or, for a non-follow read, a
    // short quiet window — whichever comes first.
    let mut pending = String::new();
    let mut got_any = false;
    let settle = if follow { Duration::from_secs(u64::MAX) } else { Duration::from_secs(5) };
    let started = std::time::Instant::now();
    loop {
        // A zero-capacity buffer makes read() return 0 at once (no byte to
        // fill), so the stream loop would exit before any frame arrived. A
        // real buffer blocks until data or the read timeout instead.
        let mut chunk = [0u8; 8192];
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                pending.push_str(&String::from_utf8_lossy(&chunk[..n]));
                got_any = true;
                while let Some(block) = take_block(&mut pending) {
                    if let Some(data) = sse_data(&block) {
                        println!("{data}");
                        std::io::stdout().flush().ok();
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {
                if !got_any && started.elapsed() < settle {
                    continue;
                }
                break;
            }
            Err(e) => return Err(format!("read stream: {e}")),
        }
        if !follow && started.elapsed() >= settle {
            break;
        }
    }
    if let Some(block) = take_block(&mut pending) {
        if let Some(data) = sse_data(&block) {
            println!("{data}");
        }
    }
    if !got_any {
        return Err(format!("the flagship sent no stream data for {seat}"));
    }
    Ok(())
}

/// Cut one SSE block (separated by a blank line) out of the buffer, if a
/// complete one is present. Buffers span read calls, so a frame split by
/// a TCP boundary still lands.
fn take_block(buf: &mut String) -> Option<String> {
    let sep = if buf.contains("\r\n\r\n") { Some(4) } else { Some(2) };
    let sep = sep?;
    let cut = buf.find("\r\n\r\n").or_else(|| buf.find("\n\n"))?;
    let block = buf[..cut].to_string();
    buf.drain(..cut + sep);
    Some(block)
}

/// The `data:` payload of an SSE block, joined across multi-line payloads.
/// Blocks with no data field (pings) yield nothing.
fn sse_data(block: &str) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in block.lines() {
        let line = raw.trim_end_matches('\r');
        let value = match line.split_once(':') {
            Some(("data", v)) => v.strip_prefix(' ').unwrap_or(v),
            _ => continue,
        };
        out.push(value.to_string());
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("\n"))
    }
}

/// The seat name lands in a URL path; the board's route table is
/// charset-gated, so keep this in the same safe set.
fn sanitize_seat(seat: &str) -> Result<String, String> {
    if seat.is_empty()
        || seat.len() > 64
        || !seat
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("unsafe seat name in the stream path: {seat:?}"));
    }
    Ok(seat.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parse_defaults_port_and_owns_the_path() {
        let t = target_from_url("http://10.147.19.130").unwrap();
        assert_eq!(t.host, "10.147.19.130");
        assert_eq!(t.port, DEFAULT_PORT);
        assert_eq!(t.path, "/");
        let t = target_from_url("http://flagship.local:4000/base").unwrap();
        assert_eq!(t.host, "flagship.local");
        assert_eq!(t.port, 4000);
        assert_eq!(t.path, "/base");
    }

    #[test]
    fn url_parse_rejects_https_and_hostless() {
        assert!(target_from_url("https://flagship:3790/").is_err());
        assert!(target_from_url("http:///base").is_err());
        assert!(target_from_url("http://flagship:notaport/").is_err());
    }

    #[test]
    fn blocks_and_data_frames_split_across_reads() {
        let mut buf = String::from("event: ready\ndata: connected\n\nid\n: 1\ndata: line one");
        assert_eq!(
            take_block(&mut buf).as_deref().and_then(sse_data).as_deref(),
            Some("connected")
        );
        // no blank line yet: the block is still open
        assert_eq!(take_block(&mut buf), None);
        buf.push_str("\ndata: line two\n\n");
        assert_eq!(
            take_block(&mut buf).as_deref().and_then(sse_data).as_deref(),
            Some("line one\nline two")
        );
    }

    #[test]
    fn ping_blocks_have_no_payload() {
        assert_eq!(sse_data("id: 9\n"), None);
    }

    #[test]
    fn seat_path_is_charset_gated() {
        assert!(sanitize_seat("kode").is_ok());
        assert!(sanitize_seat("kode/../admin").is_err());
        assert!(sanitize_seat("").is_err());
        assert!(sanitize_seat("a/b").is_err());
    }

    /// A real loopback serve: the credential the caller's edge imposes
    /// (the public board is nginx basic auth) must ride the request head,
    /// and a control character in the value must be refused rather than
    /// smuggled into the head.
    #[test]
    fn http_route_carries_the_authorization_header() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: hello\n\n")
                .unwrap();
            head
        });
        let target = StreamTarget { host: "127.0.0.1".into(), port, path: "/".into() };
        attach(&target, "kode", false, Duration::from_secs(5), Some("Basic a29kZQ==")).unwrap();
        let head = handle.join().unwrap();
        assert!(
            head.contains("Authorization: Basic a29kZQ==\r\n"),
            "credential missing from the request head: {head:?}"
        );
        // A control character cannot ride a header line.
        assert!(attach(&target, "kode", false, Duration::from_secs(5), Some("x\ny")).is_err());
    }
}