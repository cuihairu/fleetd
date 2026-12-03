//! Dispatch callbacks (CLI-002, agent-support.md §6 item 8): a dispatch
//! may carry `--callback <url>`; when the seat's next terminal event
//! (stop / session_end / subagent_stop / teammate_idle) is ingested by
//! serve, the verdict is POSTed to that URL once, as JSON.
//!
//! Registration is a sidecar file under `~/.fleetd/callbacks/<seat>.json`,
//! not a ledger row: the `events` table is keyed by seat and every
//! seat-keyed consumer (`route_state`'s agent-seen window, the per-seat
//! event list) would read a registration row as the seat's agent being
//! alive. The outcome of the delivery *is* a ledger event
//! (`callback.sent` / `callback.failed`) — it lands at the same moment as
//! the seat's own terminal event, so it adds no liveness of its own.
//!
//! Fire once per registration: the file is consumed before the POST, so a
//! dead endpoint does not turn every later Stop into a retry loop; an
//! upstream that missed the call polls `fleetd status` / `/v1/dispatches`.
//! A second dispatch on the same seat replaces the registration (the
//! latest dispatch owns the seat's next terminal event).

use anyhow::{Context, Result};
use fleetd_core::verdict::{SeatEvent, Verdict};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One POST attempt gets this long (connect, write and read each).
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// What a dispatch left behind for the seat's next terminal event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registered {
    pub seat: String,
    pub url: String,
    /// Epoch seconds, for the record.
    pub registered_at: i64,
    /// Which face registered it (`dispatch-file`, `dispatch`, `seat fire`).
    pub source: String,
    /// The task text (short), so the upstream can match the call back.
    #[serde(default)]
    pub task: Option<String>,
}

/// How the one delivery went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub registered: Registered,
    pub result: Result<u16, String>,
}

/// The registry directory (`~/.fleetd/callbacks/`).
pub fn dir() -> PathBuf {
    fleetd_core::paths::fleetd_home().join("callbacks")
}

/// `http://` and `https://` only; anything else is refused at registration
/// time so the failure surfaces at dispatch, not at the seat's Stop.
pub fn check_url(url: &str) -> Result<()> {
    let parsed = parse_url(url).map_err(anyhow::Error::msg)?;
    if parsed.path.is_empty() {
        anyhow::bail!("callback url has no path: {url}");
    }
    Ok(())
}

/// Register (or replace) the callback for `seat`.
pub fn register(seat: &str, url: &str, source: &str, task: Option<&str>) -> Result<Registered> {
    register_in(&dir(), seat, url, source, task)
}

pub fn register_in(
    dir: &Path,
    seat: &str,
    url: &str,
    source: &str,
    task: Option<&str>,
) -> Result<Registered> {
    check_url(url)?;
    anyhow::ensure!(!seat.is_empty(), "callback needs a seat");
    let r = Registered {
        seat: seat.to_string(),
        url: url.to_string(),
        registered_at: now_secs(),
        source: source.to_string(),
        task: task.map(|t| t.chars().take(200).collect()),
    };
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create callback dir {}", dir.display()))?;
    std::fs::write(file_for(dir, seat), serde_json::to_string_pretty(&r)?)
        .with_context(|| format!("write callback for {seat}"))?;
    Ok(r)
}

/// The seat's registration, if any.
pub fn registered(seat: &str) -> Option<Registered> {
    read(&file_for(&dir(), seat))
}

/// Every registration, sorted by seat name.
pub fn list() -> Vec<Registered> {
    list_in(&dir())
}

pub fn list_in(dir: &Path) -> Vec<Registered> {
    let mut out: Vec<Registered> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter_map(|e| read(&e.path())).collect())
        .unwrap_or_default();
    out.sort_by(|a, b| a.seat.cmp(&b.seat));
    out
}

/// Take the registration away (the caller is about to deliver).
pub fn take(seat: &str) -> Option<Registered> {
    take_in(&dir(), seat)
}

pub fn take_in(dir: &Path, seat: &str) -> Option<Registered> {
    let path = file_for(dir, seat);
    let r = read(&path)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Some(r),
        Err(e) => {
            eprintln!("callback: could not consume {} ({e})", path.display());
            None
        }
    }
}

/// Deliver after a seat event: terminal kinds only, and only when the seat
/// carries a registration. Best effort — a failure here is recorded, never
/// propagated into the ingest path.
pub fn deliver(c: &Connection, ev: &SeatEvent, verdict: Verdict) -> Option<Outcome> {
    if !store::ledger::is_terminal_kind(&ev.kind) {
        return None;
    }
    let r = take(&ev.seat)?;
    let body = payload(Some(c), &r, ev, verdict);
    let result = post_json(&r.url, &body, TIMEOUT);
    Some(record(c, r, body, result))
}

/// `deliver` over an explicit registry dir and transport (tests drive a
/// local listener through it); `c` may be absent (no outcome row then).
pub fn deliver_with(
    dir: &Path,
    c: Option<&Connection>,
    ev: &SeatEvent,
    verdict: Verdict,
    post: impl FnOnce(&str, &str) -> Result<u16, String>,
) -> Option<Outcome> {
    if !store::ledger::is_terminal_kind(&ev.kind) {
        return None;
    }
    let r = take_in(dir, &ev.seat)?;
    let body = payload(c, &r, ev, verdict);
    let result = post(&r.url, &body);
    let outcome = Outcome {
        registered: r,
        result,
    };
    if let Some(c) = c {
        record_outcome(c, &outcome, &body);
    }
    Some(outcome)
}

/// The JSON body: the seat event, the verdict, the dispatch row it
/// closed (when the seat has one) and the registration facts.
pub fn payload(c: Option<&Connection>, r: &Registered, ev: &SeatEvent, verdict: Verdict) -> String {
    // DISPATCH-ATTEMPT-001: an attempt-stamped event reports its own row —
    // a late stop must not claim the seat's newest dispatch. Legacy events
    // (no attempt) keep the newest-row face.
    let dispatch = c.and_then(|c| match ev.attempt {
        Some(id) => store::ledger::dispatch_by_id(c, id).ok().flatten(),
        None => store::ledger::latest_dispatch(c, &ev.seat).ok().flatten(),
    });
    serde_json::to_string(&serde_json::json!({
        "seat": ev.seat,
        "kind": ev.kind,
        "verdict": verdict.as_str(),
        "head": ev.head,
        "open": ev.open,
        "dirty": ev.dirty,
        "ts": now_secs(),
        "dispatch": dispatch.map(|d| serde_json::json!({
            "id": d.id,
            "tag": d.tag,
            "state": d.state,
            "outcome": d.outcome,
            "fired_at": d.fired_at,
            "finished_at": d.finished_at,
        })),
        "callback": {
            "registered_at": r.registered_at,
            "source": r.source,
            "task": r.task,
        },
    }))
    .unwrap_or_else(|_| "{}".to_string())
}

fn record(c: &Connection, r: Registered, body: String, result: Result<u16, String>) -> Outcome {
    let outcome = Outcome {
        registered: r,
        result,
    };
    record_outcome(c, &outcome, &body);
    outcome
}

fn record_outcome(c: &Connection, o: &Outcome, body: &str) {
    let (kind, status) = match &o.result {
        Ok(code) if (200..300).contains(code) => ("callback.sent", format!("status={code}")),
        Ok(code) => ("callback.failed", format!("status={code}")),
        Err(e) => ("callback.failed", format!("error={e}")),
    };
    let note = format!("{status} url={} bytes={}", o.registered.url, body.len());
    if let Err(e) = store::ledger::record_event(c, &o.registered.seat, kind, None, Some(&note)) {
        eprintln!(
            "callback: could not record {kind} for {}: {e}",
            o.registered.seat
        );
    }
    match &o.result {
        Ok(code) if (200..300).contains(code) => {
            eprintln!(
                "callback: {} -> {} ({code})",
                o.registered.seat, o.registered.url
            )
        }
        _ => eprintln!(
            "callback: {} -> {} failed: {note}",
            o.registered.seat, o.registered.url
        ),
    }
}

/// POST `body` as `application/json`; returns the HTTP status code.
/// Plain `http://` goes over a `TcpStream` (no client crate in the tree);
/// `https://` shells out to curl, the same tool the ntfy push uses.
pub fn post_json(url: &str, body: &str, timeout: Duration) -> Result<u16, String> {
    let p = parse_url(url)?;
    if p.https {
        return post_via_curl(url, body, timeout);
    }
    http_post(&p, body, timeout)
}

#[derive(Debug)]
struct Parsed {
    host: String,
    port: u16,
    path: String,
    https: bool,
}

fn parse_url(url: &str) -> std::result::Result<Parsed, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("callback url needs a scheme (http:// or https://): {url}"))?;
    let https = match scheme {
        "http" => false,
        "https" => true,
        other => return Err(format!("unsupported callback scheme {other}:// in {url}")),
    };
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err(format!("callback url has no host: {url}"));
    }
    let default_port = if https { 443 } else { 80 };
    let bad_port = || format!("bad port in callback url {url}");
    let (host, port) = if let Some(literal) = authority.strip_prefix('[') {
        // `[::1]` or `[::1]:port`: only the bracketed form is unambiguous.
        let (h, tail) = literal
            .split_once(']')
            .ok_or_else(|| format!("bad ipv6 literal in callback url {url}"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| bad_port())?,
            None if tail.is_empty() => default_port,
            None => return Err(bad_port()),
        };
        (h, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| bad_port())?),
            None => (authority, default_port),
        }
    };
    Ok(Parsed {
        host: host.to_string(),
        port,
        path,
        https,
    })
}

fn http_post(p: &Parsed, body: &str, timeout: Duration) -> Result<u16, String> {
    let addrs: Vec<SocketAddr> = (p.host.as_str(), p.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}:{}: {e}", p.host, p.port))?
        .collect();
    let mut last = format!("no address for {}:{}", p.host, p.port);
    for a in addrs {
        let mut stream = match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => s,
            Err(e) => {
                last = format!("connect {a}: {e}");
                continue;
            }
        };
        let _ = stream.set_write_timeout(Some(timeout));
        let _ = stream.set_read_timeout(Some(timeout));
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: fleetd-callback\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            p.path,
            p.host,
            p.port,
            body.len(),
            body
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("write {}: {e}", a))?;
        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .map_err(|e| format!("read {}: {e}", a))?;
        let head = String::from_utf8_lossy(&buf);
        let line = head
            .lines()
            .next()
            .ok_or_else(|| format!("empty answer from {a}"))?;
        let code = line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| format!("unparsable status line from {a}: {line:?}"))?;
        return Ok(code);
    }
    Err(last)
}

fn post_via_curl(url: &str, body: &str, timeout: Duration) -> Result<u16, String> {
    use std::process::Stdio;
    let mut child = std::process::Command::new("curl")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-m",
            &timeout.as_secs().max(1).to_string(),
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        std::io::Write::write_all(&mut stdin, body.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    let code = String::from_utf8_lossy(&out.stdout).trim().to_string();
    code.parse::<u16>()
        .map_err(|_| format!("curl exited {} with {code:?}", out.status))
}

fn file_for(dir: &Path, seat: &str) -> PathBuf {
    dir.join(format!("{}.json", safe_name(seat)))
}

/// Seat names are workspace dir names; keep the file name inside the
/// registry dir whatever comes in.
fn safe_name(seat: &str) -> String {
    let cleaned: String = seat
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "_".to_string()
    } else {
        cleaned
    }
}

fn read(path: &Path) -> Option<Registered> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!(
                "callback: unreadable registration {} ({e}); removing it",
                path.display()
            );
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-callback-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn ev(kind: &str) -> SeatEvent {
        SeatEvent {
            seat: "kode".into(),
            head: Some("abc1234".into()),
            open: Some(0),
            blocked: None,
            dirty: Some(0),
            kind: kind.into(),
            attempt: None,
        }
    }

    #[test]
    fn register_refuses_bad_urls_and_replaces_per_seat() {
        let dir = scratch("register");
        assert!(register_in(&dir, "kode", "ftp://x/y", "dispatch-file", None).is_err());
        assert!(register_in(&dir, "kode", "http://", "dispatch-file", None).is_err());
        assert!(register_in(&dir, "", "http://127.0.0.1:1/cb", "dispatch-file", None).is_err());
        let r = register_in(
            &dir,
            "kode",
            "http://127.0.0.1:3999/cb",
            "dispatch-file",
            Some("fix the login"),
        )
        .unwrap();
        assert_eq!(r.seat, "kode");
        assert_eq!(
            registered_in(&dir, "kode").unwrap().task.as_deref(),
            Some("fix the login")
        );
        // A second dispatch on the same seat owns the next terminal event.
        let r2 = register_in(
            &dir,
            "kode",
            "http://127.0.0.1:3999/other",
            "dispatch",
            None,
        )
        .unwrap();
        assert_eq!(registered_in(&dir, "kode").unwrap().url, r2.url);
        assert_eq!(list_in(&dir).len(), 1);
        // Odd seat names stay inside the registry dir.
        register_in(
            &dir,
            "../evil",
            "http://127.0.0.1:3999/cb",
            "dispatch",
            None,
        )
        .unwrap();
        assert!(list_in(&dir).iter().all(|r| r.seat != "evil"));
        assert!(std::fs::read_dir(&dir)
            .unwrap()
            .all(|e| e.unwrap().path().starts_with(&dir)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn registered_in(dir: &Path, seat: &str) -> Option<Registered> {
        read(&file_for(dir, seat))
    }

    #[test]
    fn take_removes_the_registration_once() {
        let dir = scratch("take");
        assert!(take_in(&dir, "kode").is_none());
        register_in(
            &dir,
            "kode",
            "http://127.0.0.1:3999/cb",
            "dispatch-file",
            None,
        )
        .unwrap();
        assert_eq!(take_in(&dir, "kode").unwrap().seat, "kode");
        assert!(take_in(&dir, "kode").is_none(), "fire once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-shot HTTP server: answers 200, hands the request to `check`.
    fn listener(
        status: &'static str,
        check: impl FnOnce(&str) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<()>) {
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/cb", srv.local_addr().unwrap().port());
        let handle = std::thread::spawn(move || {
            let (mut s, _) = srv.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut req = String::new();
            // headers
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    req.push_str(&line); // the blank line ends the headers
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                req.push_str(&line);
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            req.push_str(&String::from_utf8_lossy(&body));
            check(&req);
            let _ = s.write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
        });
        (url, handle)
    }

    #[test]
    fn deliver_posts_the_verdict_once_and_records_sent() {
        let dir = scratch("deliver");
        let (url, srv) = listener("200 OK", |req| {
            assert!(req.starts_with("POST /cb HTTP/1.1\r\n"), "{req}");
            assert!(req.contains("Content-Type: application/json\r\n"), "{req}");
            let body = req.split("\r\n\r\n").nth(1).unwrap();
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["seat"], "kode");
            assert_eq!(v["verdict"], "completed");
            assert_eq!(v["head"], "abc1234");
            assert_eq!(v["kind"], "stop");
            assert_eq!(v["callback"]["source"], "dispatch-file");
            assert!(
                v["dispatch"].is_object(),
                "the closed dispatch row rides along: {body}"
            );
        });
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        store::ledger::record_dispatch(&c, "kode", "t1", Some("aaa")).unwrap();
        register_in(&dir, "kode", &url, "dispatch-file", None).unwrap();
        let out = deliver_with(&dir, Some(&c), &ev("stop"), Verdict::Completed, |u, b| {
            post_json(u, b, TIMEOUT)
        })
        .expect("a registration + a terminal event delivers");
        assert_eq!(out.result, Ok(200));
        srv.join().unwrap();
        // The outcome is a ledger event, and the registration is gone.
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE seat='kode' AND kind='callback.sent' AND note LIKE 'status=200 url=%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        assert!(registered_in(&dir, "kode").is_none(), "fire once");
        // A second stop on the same seat: nothing registered, nothing sent.
        assert!(deliver_with(
            &dir,
            Some(&c),
            &ev("stop"),
            Verdict::Completed,
            |_, _| panic!("no registration, no POST")
        )
        .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deliver_skips_observational_kinds() {
        let dir = scratch("kinds");
        register_in(&dir, "kode", "http://127.0.0.1:3999/cb", "dispatch", None).unwrap();
        for kind in ["notification", "session_start", "compact", "pane_died"] {
            assert!(
                deliver_with(&dir, None, &ev(kind), Verdict::Untracked, |_, _| panic!(
                    "{kind} must not POST"
                ))
                .is_none(),
                "{kind}"
            );
        }
        // Still registered: the terminal event has not happened yet.
        assert!(registered_in(&dir, "kode").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_endpoint_is_recorded_as_failed_and_not_retried() {
        let dir = scratch("dead");
        // A port nothing listens on (bind, read the port, drop the socket).
        let port = {
            let s = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            s.local_addr().unwrap().port()
        };
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        register_in(
            &dir,
            "kode",
            &format!("http://127.0.0.1:{port}/cb"),
            "dispatch",
            None,
        )
        .unwrap();
        let out = deliver_with(
            &dir,
            Some(&c),
            &ev("session_end"),
            Verdict::Stalled,
            |u, b| post_json(u, b, TIMEOUT),
        )
        .unwrap();
        assert!(out.result.is_err(), "{:?}", out.result);
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE seat='kode' AND kind='callback.failed' AND note LIKE 'error=connect%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        assert!(
            registered_in(&dir, "kode").is_none(),
            "no retry on the next stop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_2xx_answer_is_a_failure_with_its_status() {
        let dir = scratch("status");
        let (url, srv) = listener("503 Service Unavailable", |_| {});
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        register_in(&dir, "kode", &url, "dispatch", None).unwrap();
        let out = deliver_with(&dir, Some(&c), &ev("stop"), Verdict::Partial, |u, b| {
            post_json(u, b, TIMEOUT)
        })
        .unwrap();
        assert_eq!(out.result, Ok(503));
        srv.join().unwrap();
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='callback.failed' AND note LIKE 'status=503 %'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urls_parse_into_host_port_path() {
        let p = parse_url("http://127.0.0.1:3999/cb").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port, p.path.as_str(), p.https),
            ("127.0.0.1", 3999, "/cb", false)
        );
        let p = parse_url("https://hooks.example.com/x?y=1").unwrap();
        assert_eq!((p.port, p.path.as_str(), p.https), (443, "/x?y=1", true));
        let p = parse_url("http://[::1]:8080/").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("::1", 8080));
        let p = parse_url("https://[::1]/cb").unwrap();
        assert_eq!((p.host.as_str(), p.port, p.https), ("::1", 443, true));
        assert!(parse_url("http://[::1/cb").is_err());
        assert!(parse_url("http://[::1]x/cb").is_err());
        assert_eq!(
            parse_url("http://h:bad/").unwrap_err(),
            "bad port in callback url http://h:bad/"
        );
        assert!(parse_url("http://h").unwrap().path.is_empty());
        assert!(parse_url("gopher://h/1").is_err());
    }

    #[test]
    fn payload_reports_the_attempt_row_not_the_newest() {
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        let old = store::ledger::record_dispatch(&c, "kode", "old-tag", Some("aaa")).unwrap();
        store::ledger::record_dispatch(&c, "kode", "new-tag", Some("aaa")).unwrap();
        let r = Registered {
            seat: "kode".into(),
            url: "http://127.0.0.1:1/cb".into(),
            source: "test".into(),
            task: None,
            registered_at: 0,
        };
        let mut ev = ev("stop");
        ev.attempt = Some(old);
        let v: serde_json::Value =
            serde_json::from_str(&payload(Some(&c), &r, &ev, Verdict::Completed)).unwrap();
        assert_eq!(v["dispatch"]["id"], old, "the attempt's own row rides");
        assert_eq!(v["dispatch"]["tag"], "old-tag");
        // Legacy event (no attempt): newest row, the old face.
        ev.attempt = None;
        let v: serde_json::Value =
            serde_json::from_str(&payload(Some(&c), &r, &ev, Verdict::Completed)).unwrap();
        assert_ne!(v["dispatch"]["id"], old, "newest row when unstamped");
    }
}
