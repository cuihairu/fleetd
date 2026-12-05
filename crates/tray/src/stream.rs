//! Flagship HTTP + SSE data plane for the tray's seat-stream view
//! (FLEET-REMOTE-VIEW-001 face 2, 2026-12-05 task order: a tray panel over
//! the flagship's 3790 SSE faces, same shape on Windows and Linux).
//!
//! The tray's original data plane (afunix.rs, FLEETD-TRAY-002) is the local
//! flagship socket — that only works when the tray runs on the flagship box
//! itself. A ship's tray (imac acceptance: watch kode/falcon live from another
//! machine) has no local socket, so this module speaks the flagship's open
//! HTTP faces instead:
//!   GET /v1/health                — the same doc the `health` socket verb
//!                                   returns (open per DASHBOARD-001)
//!   GET /v1/seats/<seat>/stream   — the SSE transcript tail the CLI attach
//!                                   consumes (ATTACH-REMOTE-001)
//! The base URL follows the one flagship address the tray already resolves
//! for the board row (`board::resolve_flagship`: FLEETD_FLAGSHIP_URL env >
//! dashboard.conf `flagship=` > loopback). Only http:// is supported — no
//! TLS stack lives in the tray; the data plane rides the LAN/ZeroTier face,
//! with `FLEETD_FLAGSHIP_AUTH` (a complete header value, the attach face's
//! convention) forwarded verbatim when the edge demands credentials.
//!
//! The wire fns are pure std (no windows-sys, no serde) so Linux CI compiles
//! and tests the framing everywhere; the JSON-shaping helpers are gated like
//! board.rs (`#[cfg(any(target_os = "windows", target_os = "linux", test))]`) so non-Windows
//! runtime builds still carry no JSON crate.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Connect bound for every dial: a dead flagship must cost the caller at
/// most this, never a hang.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Per-read socket timeout once connected: the SSE tail loop slices time
/// with short reads; a stalled peer costs one slice, not the window.
const READ_SLICE: Duration = Duration::from_millis(400);
/// Response-body cap (the health doc for a large fleet is tens of KB).
const MAX_BODY: usize = 4 * 1024 * 1024;

/// The flagship HTTP base the tray's stream plane dials: the board row's
/// resolution order, but only http:// (https needs TLS the tray does not
/// carry — a https address yields None and the panel keeps its socket-first
/// message). None also when the address carries no host.
pub fn base_url() -> Option<String> {
    let conf = board_conf_flagship();
    let env = std::env::var("FLEETD_FLAGSHIP_URL").ok();
    let base = crate::board::resolve_flagship(env.as_deref(), conf.as_deref());
    let rest = base.strip_prefix("http://")?;
    let host = rest.split('/').next().unwrap_or_default();
    (!host.is_empty()).then(|| base.trim_end_matches('/').to_string())
}

/// The configured REMOTE flagship, when the operator pointed the tray at
/// one: `FLEETD_FLAGSHIP_URL` or dashboard.conf `flagship=`, http only, and
/// not loopback — loopback means "this box", where the socket face is the
/// better wire and stays the tray's data plane. When this returns Some,
/// the whole tray (status line, menu seats, stream panel) watches that
/// flagship over HTTP: a satellite box that runs its own local serve keeps
/// showing the fleet it belongs to, not its own private ledger.
pub fn remote_flagship() -> Option<String> {
    let conf = board_conf_flagship();
    let env = std::env::var("FLEETD_FLAGSHIP_URL").ok();
    remote_flagship_from(env.as_deref(), conf.as_deref())
}

/// The pure core of `remote_flagship`: the configured address wins over the
/// conf file (same precedence as `resolve_flagship`), http only, non-empty
/// host, and loopback never counts as remote.
fn remote_flagship_from(env: Option<&str>, conf: Option<&str>) -> Option<String> {
    let configured = env
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| conf.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))?;
    let rest = configured.trim().trim_end_matches('/').strip_prefix("http://")?;
    let host = rest.split('/').next()?;
    if host.is_empty() {
        return None;
    }
    let host_only = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    let loopback = matches!(host_only, "127.0.0.1" | "localhost" | "::1");
    if loopback {
        return None;
    }
    Some(format!("http://{host}"))
}

/// `flagship=` from %USERPROFILE%\.fleetd\dashboard.conf — the same file the
/// board row reads, so one setting points both faces at the flagship.
fn board_conf_flagship() -> Option<String> {
    crate::board::dashboard_conf_flagship()
}

/// The credential header value for the flagship's edge (FLEETD_FLAGSHIP_AUTH,
/// sent verbatim as `Authorization: <value>` — e.g. `Basic <b64>`). Same
/// variable and shape the CLI attach face honors.
pub fn auth_header() -> Option<String> {
    std::env::var("FLEETD_FLAGSHIP_AUTH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Split `http://host[:port]` into its dial target, defaulting the port to
/// the flagship's 3790 (board::DEFAULT_PORT).
fn dial_target(base: &str) -> Option<(String, u16)> {
    let rest = base.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok()?)),
        None => Some((authority.to_string(), crate::board::DEFAULT_PORT)),
    }
}

/// One HTTP/1.1 GET with Connection: close; the full body as a String.
/// None on any dial/timeout/status failure — the tray renders
/// disconnected, it never crashes on the network.
pub fn http_get(base: &str, path: &str, auth: Option<&str>, read_window: Duration) -> Option<String> {
    let (host, port) = dial_target(base)?;
    let addr = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
        .ok()?
        .next()?;
    let mut s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).ok()?;
    s.set_read_timeout(Some(READ_SLICE)).ok()?;
    s.set_write_timeout(Some(READ_SLICE)).ok()?;
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).ok()?;
    // Bounded read: deadline-checked slices until the peer closes or the
    // window (or the body cap) runs out.
    let deadline = Instant::now() + read_window;
    let mut body = Vec::new();
    let mut buf = [0u8; 16384];
    while body.len() < MAX_BODY {
        if Instant::now() >= deadline {
            break;
        }
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(_) => break, // timeout slice with no data — treat as done
        }
    }
    let text = String::from_utf8_lossy(&body).to_string();
    // Status line + header/body split.
    let head_end = text.find("\r\n\r\n")?;
    let head = &text[..head_end];
    let status_ok = head.split_whitespace().nth(1) == Some("200");
    if !status_ok {
        return None;
    }
    Some(text[head_end + 4..].to_string())
}

/// SSE frame accumulator: feed raw bytes, get completed frames as
/// `(event_name, data)` pairs (event_name empty when the frame carried no
/// `event:` line — transcript frames look exactly like that). Handles frames
/// split across TCP reads; `:`-comment lines (pings) and `id:` cursors are
/// skipped.
#[derive(Default)]
pub struct SseBuf {
    buf: Vec<u8>,
}

impl SseBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        // Frames end with a blank line; find complete ones from the front.
        loop {
            let Some(rel) = find_frame_end(&self.buf) else { break };
            let frame: Vec<u8> = self.buf.drain(..rel).collect();
            if let Some(f) = parse_frame(&frame) {
                frames.push(f);
            }
        }
        frames
    }
}

/// Length in bytes of one complete frame (everything up to the first blank
/// line), the blank line included. SSE separates frames with `\n\n`; a
/// trailing `\r` before the newline is tolerated.
fn find_frame_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

/// Parse one complete frame's text into (event, data). Comment-only frames
/// (`: ping`) yield None.
fn parse_frame(frame: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(frame);
    let mut event = String::new();
    let mut data: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix(':') {
            let _ = rest; // comment (ping / keepalive)
        } else if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
        // `id:` and anything else: not consumed by this reader.
    }
    if data.is_empty() {
        return None;
    }
    Some((event, data.join("\n")))
}

/// One bounded SSE tail read: connect to `/v1/seats/<seat>/stream`, replay
/// whatever the server sends within `window_ms` (the face replays the last
/// 200 transcript lines on connect, then follows), return the last
/// `max_lines` transcript lines. Connection-lifecycle events
/// (`ready`/`waiting`/`unavailable`) and empty payloads are dropped — the
/// caller sees transcript text only. The seat name is charset-gated to the
/// same safe set the serve's route uses.
pub fn sse_tail_once(
    base: &str,
    seat: &str,
    auth: Option<&str>,
    window_ms: u64,
    max_lines: usize,
) -> Vec<String> {
    if seat.is_empty()
        || seat.len() > 128
        || !seat.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Vec::new();
    }
    let (host, port) = match dial_target(base) {
        Some(t) => t,
        None => return Vec::new(),
    };
    let addr = match std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
        .ok()
        .and_then(|mut i| i.next())
    {
        Some(a) => a,
        None => return Vec::new(),
    };
    let mut s = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    if s.set_read_timeout(Some(READ_SLICE)).is_err() || s.set_write_timeout(Some(READ_SLICE)).is_err()
    {
        return Vec::new();
    }
    let mut req = format!(
        "GET /v1/seats/{seat}/stream HTTP/1.1\r\nHost: {host}\r\nAccept: text/event-stream\r\nConnection: close\r\n"
    );
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return Vec::new();
    }

    let deadline = Instant::now() + Duration::from_millis(window_ms);
    let mut sse = SseBuf::new();
    let mut lines: Vec<String> = Vec::new();
    let mut buf = [0u8; 16384];
    while Instant::now() < deadline {
        match s.read(&mut buf) {
            Ok(0) => break, // server hung up (30 min bound never hit here)
            Ok(n) => {
                for (event, data) in sse.feed(&buf[..n]) {
                    // Named frames are connection lifecycle, not transcript.
                    if !event.is_empty() || data.is_empty() {
                        continue;
                    }
                    if data == "connected" || data.starts_with("Waiting for a transcript.") {
                        continue;
                    }
                    for l in data.split('\n') {
                        if !l.trim().is_empty() {
                            lines.push(l.to_string());
                        }
                    }
                }
            }
            Err(_) => {
                // Read slice expired; keep consuming until the window closes.
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
        if lines.len() > 4096 {
            break; // absurd tail — stop reading, keep the last lines below
        }
    }
    if lines.len() <= max_lines {
        lines
    } else {
        lines.split_off(lines.len() - max_lines)
    }
}

/// The tray's whole HTTP health fetch: GET /v1/health with the resolved
/// base + auth. None on any failure.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn health_fetch() -> Option<String> {
    let base = base_url()?;
    http_get(&base, "/v1/health", auth_header().as_deref(), Duration::from_millis(4000))
}

/// Busy seat count from a `/v1/health` doc: seats with in-flight work
/// (`inflight > 0`), a busy level, or a live stream turn (`state ==
/// "active"` — the stream-seat runner's channel state, which queue dispatch
/// counters do not see). The remote status line's number — /v1/status itself
/// is loopback-only, so a ship's tray counts from here.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn busy_count(health_json: &str) -> i64 {
    let v: serde_json::Value = match serde_json::from_str(health_json) {
        Ok(v) => v,
        Err(_) => serde_json::Value::Null,
    };
    v["seats"]
        .as_array()
        .map(|arr| arr.iter().filter(|s| seat_busy(s)).count() as i64)
        .unwrap_or(0)
}

/// One health seat row's busy test, shared by the counter and the tail
/// picker (a seat only gets an SSE tail read when it is doing something).
#[cfg(any(target_os = "windows", target_os = "linux", test))]
fn seat_busy(s: &serde_json::Value) -> bool {
    s["inflight"].as_i64().unwrap_or(0) > 0
        || s["level"].as_str() == Some("busy")
        || s["state"].as_str() == Some("active")
}

/// The seat-stream fleet view (the panel's fleet face): one line per seat
/// (worst first, the same vocabulary as the menu labels), and under every
/// seat with live transcript lines, those lines indented — the realtime
/// progress the web board does not carry. `live` maps seat name → the tail
/// lines fetched for it (empty for idle seats).
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn fleet_stream_lines(health_json: &str, live: &[(String, Vec<String>)]) -> Vec<String> {
    let views = crate::board::seat_views(health_json);
    if views.is_empty() {
        return vec!["旗舰不可达 — 本机 socket 与远程 HTTP 均无应答".into()];
    }
    let busy = busy_count(health_json);
    let self_host: String = serde_json::from_str::<serde_json::Value>(health_json)
        .ok()
        .and_then(|v| v["self_host"].as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "?".into());
    let mut lines = vec![format!("fleetd — {busy} 在飞 (远程 @ {self_host})"), String::new()];
    for v in &views {
        lines.push(crate::board::seat_label(v));
        if let Some((_, tail)) = live.iter().find(|(name, _)| *name == v.seat) {
            for l in tail {
                lines.push(format!("    {l}"));
            }
        }
    }
    lines
}

/// One seat's stream-detail view: that seat's health row, then its live
/// transcript tail. Used by the seats submenu's view-details row when the
/// local socket has no flagship for it.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn seat_stream_lines(health_json: &str, seat: &str, tail: &[String]) -> Vec<String> {
    let views = crate::board::seat_views(health_json);
    let Some(v) = views.iter().find(|v| v.seat == seat) else {
        return vec![format!("{seat}: 旗舰健康面里没有这个席位")];
    };
    let mut lines = vec![
        crate::board::seat_label(v),
        format!("host: {}", v.host),
        String::new(),
        "── 实时流 ──".into(),
    ];
    if tail.is_empty() {
        lines.push("（无实时输出 — 席位空闲或通道未建）".into());
    } else {
        lines.extend(tail.iter().cloned());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEALTH: &str = r#"{
        "self_host": "coding",
        "seats": [
            {"seat":"falcon","host":"-","level":"dead","inflight":0,"stuck_review":0,"idle_min":null,"state":null,"task":null},
            {"seat":"kode","host":"coding","level":"busy","inflight":2,"stuck_review":1,"idle_min":0,"state":"busy","task":null},
            {"seat":"beacon","host":"coding","level":"idle","inflight":0,"stuck_review":0,"idle_min":12,"state":"idle","task":null},
            {"seat":"stream","host":"coding","level":"idle","inflight":0,"stuck_review":0,"idle_min":0,"state":"active","task":null}
        ],
        "alerts": []
    }"#;

    // --- dial target / base url -------------------------------------------

    #[test]
    fn remote_flagship_needs_a_configured_nonloopback_address() {
        // Nothing configured → local face (socket) stays the data plane.
        assert_eq!(remote_flagship_from(None, None), None);
        // Loopback = "this box": the socket face is the better wire there.
        assert_eq!(remote_flagship_from(Some("http://127.0.0.1:3790"), None), None);
        assert_eq!(remote_flagship_from(None, Some("http://localhost:3790")), None);
        // A configured satellite flagship wins over the conf file, env first.
        assert_eq!(
            remote_flagship_from(Some("http://192.168.5.188:3790"), Some("http://10.0.0.9:3790")),
            Some("http://192.168.5.188:3790".to_string())
        );
        assert_eq!(
            remote_flagship_from(None, Some("http://192.168.5.188:3790")),
            Some("http://192.168.5.188:3790".to_string())
        );
        // Blank, https, hostless: no remote plane.
        assert_eq!(remote_flagship_from(Some("  "), None), None);
        assert_eq!(remote_flagship_from(Some("https://fleet.lan"), None), None);
        assert_eq!(remote_flagship_from(Some("http://"), None), None);
    }

    #[test]
    fn dial_target_parses_host_port_and_defaults_3790() {
        assert_eq!(
            dial_target("http://10.0.0.5:3790"),
            Some(("10.0.0.5".into(), 3790))
        );
        assert_eq!(
            dial_target("http://flagship.lan"),
            Some(("flagship.lan".into(), 3790))
        );
        assert_eq!(dial_target("https://flagship.lan"), None);
        assert_eq!(dial_target("http://"), None);
    }

    // --- SSE framing -------------------------------------------------------

    #[test]
    fn sse_frames_split_across_reads_still_land() {
        let mut sse = SseBuf::new();
        assert!(sse.feed(b"id: 1:20:4:12\nda").is_empty());
        // Second read completes the first frame; the trailing `: ping` has
        // no blank line yet, so it stays buffered.
        let frames = sse.feed(b"ta: turn 12 reply line\n\n: ping");
        assert_eq!(frames, vec![("".into(), "turn 12 reply line".into())]);
        assert!(sse.feed(b"").is_empty());
        let frames = sse.feed(b"\n\nevent: ready\ndata: connected\n\n");
        assert_eq!(frames, vec![("ready".into(), "connected".into())]);
    }

    #[test]
    fn sse_comments_and_named_events_are_separated_from_transcript() {
        let mut sse = SseBuf::new();
        let chunk = format!(": ping\n\nevent: ready\ndata: connected\n\ndata: \u{25c6} turn text\n\n");
        let frames = sse.feed(chunk.as_bytes());
        assert_eq!(
            frames,
            vec![
                ("ready".into(), "connected".into()),
                ("".into(), "\u{25c6} turn text".into())
            ]
        );
    }

    #[test]
    fn sse_tail_once_gates_the_seat_charset() {
        assert!(sse_tail_once("http://127.0.0.1:1", "bad seat/", None, 10, 5).is_empty());
        assert!(sse_tail_once("http://127.0.0.1:1", "", None, 10, 5).is_empty());
    }

    // --- health shaping ----------------------------------------------------

    #[test]
    fn busy_count_reads_inflight_level_and_active_stream_state() {
        // kode is busy by level+inflight; "stream" shows the stream-seat
        // mid-turn shape (queue counters zero, channel state active) — it
        // counts, or the tray would call a turning seat idle.
        assert_eq!(busy_count(HEALTH), 2);
        assert_eq!(busy_count("not json"), 0);
        assert_eq!(busy_count(r#"{"seats":[]}"#), 0);
    }

    #[test]
    fn fleet_stream_lines_renders_seats_and_indents_live_tails() {
        let live = vec![(
            "kode".to_string(),
            vec![
                "\u{25c6} parity check running".to_string(),
                "\u{25b7} Bash".to_string(),
            ],
        )];
        let lines = fleet_stream_lines(HEALTH, &live);
        assert_eq!(lines[0], "fleetd — 2 在飞 (远程 @ coding)");
        assert!(lines.iter().any(|l| l.contains("kode")));
        assert!(lines.iter().any(|l| l.contains("falcon")));
        let kode_pos = lines.iter().position(|l| l.contains("kode")).unwrap();
        assert_eq!(
            lines[kode_pos + 1..kode_pos + 3],
            ["    \u{25c6} parity check running", "    \u{25b7} Bash"],
            "live lines indent right under their seat"
        );
    }

    #[test]
    fn fleet_stream_lines_says_unreachable_on_garbage() {
        assert_eq!(
            fleet_stream_lines("not json", &[]),
            vec!["旗舰不可达 — 本机 socket 与远程 HTTP 均无应答"]
        );
    }

    #[test]
    fn seat_stream_lines_renders_row_then_tail() {
        let tail = vec!["\u{25b7} Bash".to_string(), "\u{25a0} result success".to_string()];
        let lines = seat_stream_lines(HEALTH, "kode", &tail);
        assert!(lines[0].contains("kode"));
        assert_eq!(
            &lines[4..6],
            &["\u{25b7} Bash".to_string(), "\u{25a0} result success".to_string()]
        );
        let idle = seat_stream_lines(HEALTH, "falcon", &[]);
        assert!(idle.last().unwrap().contains("无实时输出"));
        assert!(seat_stream_lines(HEALTH, "nope", &[])[0].contains("没有这个席位"));
    }
}
