//! Event ingestion surface: the control plane's completion-callback endpoint.
//!
//! Two entry points (same handler body):
//! - `fleetd event` — CLI fallback for hooks that prefer curl-to-self
//! - `fleetd serve` — long-running HTTP listener so Stop hooks stay dumb
//!
//! The Stop hook never classifies anything itself: it only reports
//! {seat, head, open, dirty}; this module compares against the dispatch
//! baseline and records the verdict (completed / partial / stalled /
//! no_progress / untracked). The tmux death hooks (FLEETD-TMUXHOOK-001)
//! post `kind=pane_died` on the same face — observational: recorded, never
//! closes a dispatch; the presence reconcile layer owns death semantics.

use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::sync::{Arc, OnceLock, RwLock};

use fleetd_core::machine::MachineStat;
use fleetd_core::verdict::SeatEvent;
use store::ledger;

/// Live machine registry (FLEETD-SCHED-MACHINE-001): serve's machine pool
/// publishes a caps/load/mailbox snapshot here on its reconcile tick, and
/// GET /v1/machines reads it. A OnceLock keyed to the process, so the route
/// table needs no signature change — the pool face is optional (a serve
/// without a usable fleet.toml simply never publishes; the face reads []).
static LIVE_MACHINES: OnceLock<Arc<RwLock<Vec<MachineStat>>>> = OnceLock::new();

/// Publish the machine-pool snapshot (serve path, once at pool startup).
pub fn publish_machines(snapshot: Arc<RwLock<Vec<MachineStat>>>) {
    let _ = LIVE_MACHINES.set(snapshot);
}

/// CLI side of the machine face: fetch the live snapshot over the flagship
/// UNIX socket. None when no flagship is listening (caller falls back to
/// the static config view).
#[cfg(unix)]
pub fn fetch_machines_via_socket() -> Option<Vec<MachineStat>> {
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(flagship_socket_path()).ok()?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok()?;
    s.write_all(b"GET /v1/machines HTTP/1.1\r\nHost: fleetd\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).to_string();
    let body = raw.split("\r\n\r\n").nth(1)?.trim().to_string();
    serde_json::from_str(&body).ok()
}

#[cfg(not(unix))]
pub fn fetch_machines_via_socket() -> Option<Vec<MachineStat>> {
    None // windows named-pipe face lands with the windows service build
}

/// CLI side of the health face (`fleetd health`): the serve's own answer
/// over the flagship socket — the same body the tray's seats block reads,
/// mirror merge included, so a CLI cannot disagree with the tray.
#[cfg(unix)]
pub fn fetch_health_via_socket() -> Option<String> {
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(flagship_socket_path()).ok()?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok()?;
    s.write_all(b"GET /v1/health HTTP/1.1\r\nHost: fleetd\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).to_string();
    let body = raw.split("\r\n\r\n").nth(1)?.trim().to_string();
    serde_json::from_str::<serde_json::Value>(&body).ok()?;
    Some(body)
}

#[cfg(not(unix))]
pub fn fetch_health_via_socket() -> Option<String> {
    None // windows CLI reads the local ledger (the tray keeps its AF_UNIX face)
}

/// Wall clock in whole seconds, the only form the ledger and the adopted
/// registry use. One helper so call sites stay honest about the unit.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// CLI side of machine-route adoption (MACHINE-ACCOUNTING-001): register a
/// job the one-shot dispatch CLI launched outside the resident pool, so the
/// flagship counts it in /v1/machines until the seat's Stop hook releases
/// it. Best effort: None = no flagship listening (serve down, or the CLI
/// runs somewhere without the socket) — dispatch itself is unaffected.
#[cfg(unix)]
pub fn adopt_via_socket(job_id: &str, machine: &str, seat: &str) -> Option<String> {
    use std::os::unix::net::UnixStream;
    let payload =
        serde_json::json!({ "job_id": job_id, "machine": machine, "seat": seat }).to_string();
    let mut s = UnixStream::connect(flagship_socket_path()).ok()?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok()?;
    s.set_write_timeout(Some(std::time::Duration::from_secs(3)))
        .ok()?;
    let req = format!(
        "POST /v1/machines/adopt HTTP/1.1\r\nHost: fleetd\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).to_string();
    Some(raw.split("\r\n\r\n").nth(1)?.trim().to_string())
}

#[cfg(not(unix))]
pub fn adopt_via_socket(_job_id: &str, _machine: &str, _seat: &str) -> Option<String> {
    None
}

/// Bump the live snapshot's running count for one machine (adopt path):
/// makes the adopted job visible immediately instead of waiting up to a
/// full reconcile tick for the authoritative merge. No snapshot published
/// in this process (plain CLI) = nothing to poke.
fn poke_machine_running(machine: &str, add: usize) {
    if let Some(snap) = LIVE_MACHINES.get() {
        if let Ok(mut v) = snap.write() {
            for m in v.iter_mut().filter(|m| m.id == machine) {
                m.running += add;
            }
        }
    }
}

/// MACHINE-ACCOUNTING-001, flagship-side release drain. On this class of
/// flagship the Stop hook's direct POST to the TCP face fails (serve is
/// UDS-only by default) and its fallback `fleetd event` ingests into the
/// ledger from a one-shot process — the in-process release hook above never
/// sees it. The machines tick therefore also sweeps the ledger: finish-kind
/// events (stop / session_end / stop_failure / pane_died) newer than the
/// watermark release that seat's adopted jobs. The time guard inside
/// release_seat_at keeps history from releasing jobs adopted later.
/// Returns entries released.
pub fn drain_adopt_releases_from_ledger() -> usize {
    static WATERMARK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let since = WATERMARK.load(std::sync::atomic::Ordering::Relaxed);
    let Ok(c) = ledger::open() else {
        return 0;
    };
    let Ok(mut st) = c.prepare(
        "SELECT seat, ts FROM events WHERE ts > ?1 \
         AND kind IN ('stop','session_end','stop_failure','pane_died')",
    ) else {
        return 0;
    };
    let rows = st.query_map(rusqlite::params![since], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    });
    let mut released = 0;
    let mut max_ts = since;
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            let (seat, ts) = row;
            released += fleetd_core::adopt::release_seat_at(&seat, ts);
            if ts > max_ts {
                max_ts = ts;
            }
        }
    }
    WATERMARK.store(max_ts, std::sync::atomic::Ordering::Relaxed);
    released
}

const MAX_BODY: usize = 256 * 1024;

/// Parse a JSON seat event body. Kept strict on the fields the verdict needs.
pub fn parse_body(raw: &str) -> Result<SeatEvent> {
    let ev: SeatEvent = serde_json::from_str(raw).context("parse event JSON")?;
    if ev.seat.is_empty() || ev.seat.contains('/') || ev.seat.contains('\\') {
        bail!("invalid seat name: {}", ev.seat);
    }
    Ok(ev)
}

/// Queue wakeup (WEBHOOK-001 item 4): a seat's Stop-hook POST proves the
/// seat just went idle, so the queue drain should run NOW instead of at the
/// next 5 s tick. The flag is the whole channel — serve's queue loop polls
/// it between tick sleeps. All sources ride the same drain (claim_next has
/// never filtered by source); the hook no longer only continues todo items.
static QUEUE_WAKEUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_queue_wakeup() {
    QUEUE_WAKEUP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// True when a Stop hook asked for an immediate drain; resets the flag.
pub fn take_queue_wakeup() -> bool {
    QUEUE_WAKEUP.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Ingest one event into the ledger and return the verdict.
pub fn ingest(raw: &str) -> Result<String> {
    let ev = parse_body(raw)?;
    // MACHINE-ACCOUNTING-001: a Stop-hook POST is the adopted CLI job's
    // agent finishing — take it back out of the machines snapshot. This
    // process's registry only matters on the flagship; everywhere else the
    // seat has no adopted jobs and the call is a cheap no-op.
    fleetd_core::adopt::release_seat_at(&ev.seat, now_secs());
    let c = ledger::open()?;
    // Stop-hook POST = seat liveness proof (D-4 heartbeat-fix): refresh any
    // queued job the seat holds so reclaim doesn't eat live work.
    let _ = store::queue::heartbeat_for_seat(&c, &ev.seat);
    let verdict = ledger::ingest(&c, &ev)?;
    // CLI-002: a dispatch that registered a callback gets the verdict
    // POSTed now (terminal kinds only; best effort, fire once).
    let _ = crate::callback::deliver(&c, &ev, verdict);
    Ok(verdict.as_str().to_string())
}

/// Ingest + run the auto-dispatch decision (serve path only).
/// Returns (verdict, decision_summary).
pub fn ingest_and_dispatch(raw: &str, auto: bool) -> Result<(String, String)> {
    let ev = parse_body(raw)?;
    // Same adopted-job release as ingest(): both faces carry Stop hooks.
    fleetd_core::adopt::release_seat_at(&ev.seat, now_secs());
    let c = ledger::open()?;
    // Stop-hook POST = seat liveness proof (D-4 heartbeat-fix), same as the
    // plain ingest face: refresh any queued job the seat holds so reclaim
    // doesn't eat live work.
    let _ = store::queue::heartbeat_for_seat(&c, &ev.seat);
    let verdict = ledger::ingest(&c, &ev)?;
    // CLI-002 callback rides on the same path as the plain ingest face.
    let _ = crate::callback::deliver(&c, &ev, verdict);
    if !auto {
        return Ok((verdict.as_str().into(), "auto disabled".into()));
    }
    let v = verdict; // Copy since 2026-11-27 derive
    let open = ev.open.unwrap_or(0);
    let blocked = ev.blocked.unwrap_or(0);
    let dirty = ev.dirty.unwrap_or(0);
    // No queued tag source yet (queue lands later); nudge todo when open.
    let decision =
        fleetd_core::dispatcher::decide(v, open, blocked, None, dirty, true, true, false);
    // R5 execution (2026-11-29 user order): when a round completes and the repo
    // still has actionable todo items, the seat continues. This is the
    // "completion -> continuation" loop that ends manual re-dispatch.
    // SEAT-CHANNEL-STREAM slice 2 + SEAT-FEED-TMUX-001: both faces ride the
    // same trigger and the same todo source — the delivery channel is the
    // only difference. Stream seats feed in-process (their own runner);
    // tmux seats get the continuation order pasted into their pane — the
    // face the retired fleet-idle-watch watcher used to own, and the
    // consumer the hook POSTs had none of (auto_continue below was dead:
    // its only caller runs for stream seats).
    let mut executed = String::new();
    if matches!(v, fleetd_core::verdict::Verdict::Completed) && open > blocked {
        match ledger::executor_of(&c, &ev.seat).ok().as_deref() {
            Some("stream") => {
                executed = match crate::seatstream::feed(&c, &ev.seat) {
                    Ok(Some(how)) => format!(" auto-fed({how})"),
                    Ok(None) => " auto-feed gated (noauto)".into(),
                    Err(e) => format!(" auto-feed failed: {e:#}"),
                };
            }
            Some("tmux") => {
                executed = match crate::seatfeed::request(&ev.seat) {
                    Ok(()) => " auto-feed(tmux) requested".into(),
                    Err(e) => format!(" auto-feed failed: {e:#}"),
                };
            }
            other => {
                executed = format!(" auto-feed skipped (executor {other:?})");
            }
        }
    }
    let summary = match &decision {
        fleetd_core::dispatcher::Decision::Noop { reason } => format!("noop: {reason}{executed}"),
        _ => format!("would: {:?}{executed}", decision),
    };
    // The auto-feed verdicts ride the HTTP response body, which the hook
    // discards — a feed that failed to spawn its runner was invisible
    // everywhere (found live 2026-12-04: beacon's session_end feed wrote
    // dispatch 117 + turn.md, the runner spawn died, and the only record
    // of it was this string handed to a curl that throws stdout away).
    if !executed.is_empty() {
        eprintln!("EVENTS feed {}: {}{}", ev.seat, verdict.as_str(), executed);
    }
    Ok((verdict.as_str().into(), summary))
}

/// Minimal HTTP/1.1 handler — no framework. Reads one request, answers JSON.
/// Peer-address abstraction: TCP streams expose a peer IP for the loopback
/// gate; UDS carries none — the socket file itself is the local boundary.
pub(crate) trait PeerAddr {
    fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>>;
}

impl PeerAddr for std::net::TcpStream {
    fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>> {
        std::net::TcpStream::peer_addr(self).map(Some)
    }
}

#[cfg(unix)]
impl PeerAddr for std::os::unix::net::UnixStream {
    fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>> {
        Ok(None)
    }
}

/// Loopback gate shared by the local-only faces (/v1/status, /v1/fleet,
/// /v1/memory): TCP peers must be loopback; UDS carries no peer address —
/// the socket file itself is the local boundary, so a successful connect
/// already proves same-machine.
fn loopback_peer<S: Read + Write + PeerAddr>(stream: &S) -> bool {
    PeerAddr::peer_addr(stream)
        .ok()
        .flatten()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(true)
}

/// One `?key=value` from the request line's path (None when absent).
fn query_param(request_line: &str, key: &str) -> Option<String> {
    let path = request_line.split_whitespace().nth(1)?;
    let q = path.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

/// /v1/resources body (FLEETD-RES-002): per-host summary cells plus the raw
/// rows backing them — the same data the CLI `resources summary/list` reads
/// (store::resources::summarize is the single rendering source).
fn resources_json(c: &rusqlite::Connection) -> Result<String> {
    store::resources::init(c)?;
    let rows = store::resources::query(c, None, None)?;
    let hosts: Vec<serde_json::Value> = store::resources::summarize(&rows)
        .iter()
        .map(|s| {
            serde_json::json!({
                "host": s.host,
                "tools": s.tools,
                "docker": s.docker,
                "podman": s.podman,
                "carrier": s.carrier,
                "vm": s.vm,
            })
        })
        .collect();
    let row_json: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "kind": r.kind,
                "host": r.host,
                "name": r.name,
                "detail": r.detail,
                "state": r.state,
                "holder": r.holder,
                "updated_at": r.updated_at,
            })
        })
        .collect();
    Ok(serde_json::json!({ "hosts": hosts, "rows": row_json }).to_string())
}

/// Read-face policy (FLEETD-DASHBOARD-001): fleet-status GET faces serve any
/// connected peer so the board renders from ZT/LAN devices. Exposure is
/// decided by the bind address (loopback bind = still local-only); write
/// faces keep the strict `loopback_peer` gate — the control plane (dispatch,
/// review pass/fail, memory, ledger ingest) is not web-exposed.
fn read_face_peer<S: Read + Write + PeerAddr>(_stream: &S) -> bool {
    true
}

/// Agent heartbeat admission: only a REAL token match admits a remote peer;
/// loopback always admits (local faces never carry the token). `tokened`
/// is false both when the header is missing and when NO token is configured
/// — the pull channel hands out task text, so the old "open when untokened"
/// default (fine while serve was loopback-only) is now fail-closed. Set
/// FLEETD_RELAY_TOKEN to admit remote agents.
fn heartbeat_admit(tokened: bool, peer_loopback: bool) -> bool {
    tokened || peer_loopback
}

/// Store one agent-pushed bundle (relay F2): the id must name an existing
/// relay task (only exec requests get bundles), stay within the task-id
/// alphabet so a path segment can never become a path, and the bytes land
/// verbatim in `<bundle_dir>/<id>.tgz` with the landing audited on the
/// event stream.
fn store_agent_bundle_for(
    c: &rusqlite::Connection,
    bundle_dir: &std::path::Path,
    request_line: &str,
    body: &[u8],
) -> Result<String> {
    use rusqlite::OptionalExtension;
    let raw = request_line
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.split("/v1/agent/bundle/").nth(1))
        .and_then(|p| p.split('?').next())
        .unwrap_or("")
        .trim_matches('/');
    let safe: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe.is_empty() || safe.len() > 128 || safe != raw {
        bail!("bad bundle id");
    }
    if body.is_empty() {
        bail!("empty bundle body");
    }
    let seat: String = c
        .query_row("SELECT host FROM tasks WHERE id = ?1", [raw], |r| r.get(0))
        .optional()
        .with_context(|| "look up bundle task")?
        .ok_or_else(|| anyhow::anyhow!("unknown bundle task {raw}"))?;
    std::fs::create_dir_all(bundle_dir)?;
    let path = bundle_dir.join(format!("{safe}.tgz"));
    std::fs::write(&path, body)?;
    let note = serde_json::json!({
        "id": safe,
        "bytes": body.len(),
        "path": path.display().to_string()
    });
    ledger::record_event(c, &seat, "agent.bundle", None, Some(&note.to_string()))?;
    Ok(format!(
        r#"{{"ok":true,"path":"{}","bytes":{}}}"#,
        path.display(),
        body.len()
    ))
}

/// Generic over Read+Write: HTTP parsing only reads and writes, so the
/// UnixListener and socket faces reuse the same path (2026-11-27 UNIX
/// socket default face split).
/// Replay a transcript tail, then follow it using resumable SSE cursors.
fn seat_stream_sse<S: Write>(
    stream: &mut S,
    seat: &str,
    last_event_id: Option<&str>,
) -> Result<()> {
    if seat.is_empty()
        || seat.len() > 128
        || !seat
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        let body = r#"{"error":"bad seat"}"#;
        write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())?;
        return Ok(());
    }
    let transcript = crate::seatstream::channel_dir(seat).join("transcript.txt");
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;
    let mut cursor = last_event_id.and_then(crate::transcript::Cursor::parse);
    let mut resume = last_event_id.is_some();
    let mut ready = false;
    let mut waiting = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30 * 60);
    while std::time::Instant::now() < deadline {
        match std::fs::File::open(&transcript) {
            Ok(file) => {
                if !ready {
                    stream.write_all(b"event: ready\ndata: connected\n\n")?;
                    ready = true;
                    waiting = false;
                }
                crate::transcript::write_batch(file, stream, &mut cursor, resume)?;
                resume = false;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !waiting {
                    let executor = store::ledger::open()
                        .and_then(|c| store::ledger::executor_of(&c, seat))
                        .unwrap_or_else(|_| "tmux".to_string());
                    if executor != "stream" {
                        write!(
                            stream,
                            "event: unavailable\ndata: Seat {seat} has no stream channel.\n\n"
                        )?;
                        stream.flush()?;
                        return Ok(());
                    }
                    stream.write_all(b"event: waiting\ndata: Waiting for a transcript.\n\n")?;
                    ready = false;
                    waiting = true;
                }
            }
            Err(e) => return Err(e.into()),
        }
        stream.write_all(b": ping\n\n")?;
        stream.flush()?;
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    Ok(())
}

pub fn handle_stream<S: Read + Write + PeerAddr>(
    stream: &mut S,
    relay_token: Option<&str>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > MAX_BODY {
            bail!("request too large");
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let content_len: usize = lines
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.trim().parse().unwrap_or(0))
        .next()
        .unwrap_or(0);

    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    // Raw bytes are kept for HMAC verification (WEBHOOK-001): the signature
    // covers the exact octets GitHub sent, not a lossy UTF-8 re-encoding.
    let body_bytes = buf[body_start..(body_start + content_len).min(buf.len())].to_vec();
    let body = String::from_utf8_lossy(&body_bytes).to_string();

    // Relay-face auth (relay-design F5). Two different admission semantics
    // share one header check:
    // - `token_ok` (fleet/summary GET): a READ face, open when no token is
    //   configured at all.
    // - `heartbeat_tokened` (agent heartbeat POST, DASHBOARD-001): the pull
    //   channel hands out task text, so "no token configured" must NOT mean
    //   open — it fails closed to loopback (see heartbeat_admit).
    // /v1/events POST is loopback-only regardless of tokens (DASHBOARD-001
    // tightening): hooks (the only writers) run on the flagship, and the
    // server was loopback-bound before this change, so no remote writer
    // ever existed to break.
    let auth_header_ok = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("authorization:")
            && l.contains(relay_token.unwrap_or(""))
    });
    let token_ok = relay_token.is_none() || auth_header_ok;
    let heartbeat_tokened = relay_token.is_some() && auth_header_ok;

    // SEAT-CHANNEL-STREAM slice 3: the board's seat stream face. SSE — the
    // channel transcript increments as `data:` events (the human digest the
    // CLI attach tail reads). Handled before the tuple match below: this
    // face streams until the client hangs up (or the bound expires,
    // EventSource then reconnects), so it never returns a (status, payload).
    let req_path = request_line.split_whitespace().nth(1).unwrap_or("");
    if let Some(seat) = req_path
        .strip_prefix("/v1/seats/")
        .and_then(|r| r.strip_suffix("/stream"))
        .filter(|_| request_line.starts_with("GET "))
    {
        let last_event_id = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("last-event-id"))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty());
        return seat_stream_sse(stream, seat, last_event_id);
    }

    // The oplog full-text face (/v1/oplog/<id>.log) answers text/plain —
    // everything else stays JSON (board HTML below keeps its sentinel).
    let text_face = std::cell::Cell::new(false);
    // FLEET-MOBILE-001 phase 2: PWA install faces. The manifest rides the
    // String payload but needs its own content type; the icons are true
    // binary and would corrupt through a lossy String re-encode — a side
    // channel hands (bytes, ctype) straight to the writer below.
    let manifest_face = std::cell::Cell::new(false);
    let bin_face: std::cell::Cell<Option<(&'static [u8], &'static str)>> =
        std::cell::Cell::new(None);
    let pwa_hit = crate::pwa::face(req_path.split('?').next().unwrap_or(""));
    let (status, payload) = match request_line.split_whitespace().next() {
        // GitHub webhook intake (WEBHOOK-001). The shared secret is read
        // at call time from FLEETD_WEBHOOK_SECRET; verification covers the
        // raw body bytes. No peer gate: GitHub posts from outside the LAN,
        // and an unset secret fails closed with 503.
        Some("POST") if request_line.contains("/v1/hooks/github") => {
            if let Some(g) = schema_write_guard() {
                g
            } else {
                let secret = std::env::var("FLEETD_WEBHOOK_SECRET").ok();
                let signature = head.lines().find_map(|l| {
                    l.split_once(':')
                        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("x-hub-signature-256"))
                        .map(|(_, v)| v.trim())
                });
                crate::webhook::handle(secret.as_deref(), signature, &body_bytes)
            }
        }
        Some("POST") if request_line.contains("/v1/events") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                // SEAT-FEED-TMUX-001: the hook POST runs the full consumer
                // decision now (the tmux continuation face included) — the
                // plain ingest left every tmux stop with no consumer, the
                // vacuum since the fleet-idle-watch watcher retired. The
                // pane work itself runs on a detached worker (the hook's
                // curl only waits 3 s); the handler stays fast.
                match ingest_and_dispatch(&body, true) {
                    Ok((v, _decision)) => {
                        // Seat went idle: pull queued work from every source
                        // immediately (WEBHOOK-001 item 4), not only the
                        // todo continuation.
                        if v != "pane_died" {
                            request_queue_wakeup();
                        }
                        (200, format!(r#"{{"verdict":"{v}"}}"#))
                    }
                    Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Agent heartbeat (relay F2): ships behind NAT/unstable networks
        // POST {seat, head, dirty} on an outbound timer; the response
        // carries pending pull-dispatches (task text — not web-readable).
        // Auth: relay token (F5); with no token configured the face fails
        // closed to loopback (DASHBOARD-001: the board's 0.0.0.0 bind must
        // not silently open the pull channel).
        Some("POST") if request_line.contains("/v1/agent/heartbeat") => {
            if !heartbeat_admit(heartbeat_tokened, loopback_peer(stream)) {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                match relay::relay::heartbeat(&body) {
                    Ok(reply) => match serde_json::to_string(&reply) {
                        Ok(j) => (200, j),
                        Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    },
                    Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Agent bundle push-back (relay F2): right after reporting the
        // ExecResult, the ship POSTs the request's collect bundle as raw
        // bytes to /v1/agent/bundle/<task-id>. Same admission as the
        // heartbeat (token or loopback). Bytes land verbatim under the
        // ledger's bundles/ dir, the landing is audited on the event
        // stream. Capped by MAX_BODY like every face — bigger artifacts
        // ride `fleetd host get` (D-6), not the heartbeat channel.
        Some("POST") if request_line.contains("/v1/agent/bundle/") => {
            if !heartbeat_admit(heartbeat_tokened, loopback_peer(stream)) {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                match ledger::open().and_then(|c| {
                    let bundles = std::path::Path::new(&ledger::home_dir()).join("bundles");
                    store_agent_bundle_for(&c, &bundles, request_line, &body_bytes)
                }) {
                    Ok(msg) => (200, msg),
                    Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Read-only fleet summary for remote dashboards (2026-11-27).
        // Loopback by default; token required when the relay face is on.
        Some("GET") if request_line.contains("/v1/fleet/summary") => {
            if !token_ok {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else {
                match summary_json() {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Seat-machine map (FLEET-FLEETVIEW-001): machine -> seats /
        // in-flight / queue / load for the whole fleet, the same answer
        // `fleetd fleet map` prints — the board reads the distribution
        // without a ledger of its own. Board data face: open per
        // read_face_peer, like /v1/fleet.
        Some("GET") if request_line.contains("/v1/fleet/map") => {
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match report::map::build_json() {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Local status face for the tray (2026-11-27 user order: the tray
        // should talk over the UNIX socket): loopback-only, no token — the
        // tray pulls version/port/in-flight from here each tick instead of
        // sharing process memory, so the tray keeps working when serve
        // moves to another process. Non-loopback peers get 403.
        Some("GET") if request_line.contains("/v1/status") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                (200, status_json())
            }
        }
        // Single-host drilldown (DASH-3a): /v1/host/<name> — read-only,
        // same open policy as the board's other read faces. The name is a
        // path segment, never a query string (tray opens ?view=host&host=…).
        Some("GET") if request_line.contains("/v1/host/") => {
            let path = request_line.split_whitespace().nth(1).unwrap_or("");
            let name = path
                .split("/v1/host/")
                .nth(1)
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("")
                .trim_matches('/');
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                (400, r#"{"error":"bad host name"}"#.to_string())
            } else {
                match host_json(name) {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Machine plane (FLEETD-SCHED-MACHINE-001): caps / load / mailbox
        // depth of the live machine pool, refreshed by the scheduler's
        // reconcile ticker. Loopback gate like the other local faces; the
        // static fallback lives in `fleetd machines` (config view).
        Some("GET") if request_line.contains("/v1/machines") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match LIVE_MACHINES.get().and_then(|s| s.read().ok()) {
                    Some(machines) => match serde_json::to_string(&*machines) {
                        Ok(j) => (200, j),
                        Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    },
                    None => (
                        200,
                        "[]".to_string(), // no live pool in this process
                    ),
                }
            }
        }
        // Machine-route adoption (MACHINE-ACCOUNTING-001): the dispatch CLI
        // launched a job through its own one-shot pool; this face hands it
        // to the resident flagship so the machine plane shows one truth.
        // Body: {"job_id","machine","seat"}. Loopback only — it mutates the
        // live snapshot.
        Some("POST") if request_line.contains("/v1/machines/adopt") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Err(_) => (400, r#"{"error":"invalid json body"}"#.to_string()),
                    Ok(v) => {
                        let get = |k: &str| {
                            v.get(k)
                                .and_then(|x| x.as_str())
                                .unwrap_or_default()
                                .to_string()
                        };
                        let (job_id, machine, seat) = (get("job_id"), get("machine"), get("seat"));
                        if job_id.is_empty() || machine.is_empty() || seat.is_empty() {
                            (
                                400,
                                r#"{"error":"job_id, machine and seat are required"}"#.to_string(),
                            )
                        } else {
                            let running =
                                fleetd_core::adopt::adopt(&job_id, &machine, &seat, now_secs());
                            poke_machine_running(&machine, 1);
                            (
                                200,
                                format!(
                                    r#"{{"ok":true,"machine":"{machine}","running":{running}}}"#
                                ),
                            )
                        }
                    }
                }
            }
        }
        // BOARD-R3: the windows launcher's watcher posts here the moment the
        // headless claude process exits — the fast close the reconcile
        // reaper only approximates. Body: {"job_id","seat","exit"} (exit is
        // informational: a WMI-created process's code is not retrievable
        // after exit, the watcher sends null). Two closes, one id: the
        // tasks row flips dispatched->done (exactly-once via the state
        // guard) and the machine plane drops the adopted row, so running
        // falls the second claude exits instead of one idle window later.
        // Admission: remote by design (the watcher runs on the machine) —
        // with a relay token configured the Authorization header must carry
        // it (same contains() shape as the heartbeat face); without one the
        // write is capability-by-knowledge: only an exact existing
        // 'dispatched' tasks id closes, review/done/active rows are
        // untouchable from here, and the close is stamped in the events
        // ledger for audit.
        Some("POST") if request_line.contains("/v1/machines/job-done") => {
            if relay_token.is_some() && !auth_header_ok {
                (401, r#"{"error":"bad token"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Err(_) => (400, r#"{"error":"invalid json body"}"#.to_string()),
                    Ok(v) => {
                        let get = |k: &str| {
                            v.get(k)
                                .and_then(|x| x.as_str())
                                .unwrap_or_default()
                                .to_string()
                        };
                        let (job_id, seat) = (get("job_id"), get("seat"));
                        if job_id.is_empty() {
                            (400, r#"{"error":"job_id is required"}"#.to_string())
                        } else {
                            let closed = match store::ledger::open() {
                                Ok(c) => store::ledger::close_task_done(&c, &job_id, now_secs())
                                    .unwrap_or(false),
                                Err(_) => false,
                            };
                            fleetd_core::adopt::release_job(&job_id);
                            let note = format!(
                                "job-done seat={seat} exit={} closed={closed}",
                                v.get("exit")
                                    .map(|x| x.to_string())
                                    .unwrap_or_else(|| "null".into())
                            );
                            if let Ok(c) = store::ledger::open() {
                                let _ = store::ledger::record_event(
                                    &c,
                                    &seat,
                                    "job-done",
                                    None,
                                    Some(&note),
                                );
                            }
                            (200, format!(r#"{{"ok":true,"closed":{closed}}}"#))
                        }
                    }
                }
            }
        }
        // Adoption release (MACHINE-ACCOUNTING-001 operator face): clear
        // adopted entries by job_id or by seat when the Stop hook cannot do
        // it (agent killed with no hook). Body: {"job_id"} or {"seat"}.
        Some("POST") if request_line.contains("/v1/machines/release") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Err(_) => (400, r#"{"error":"invalid json body"}"#.to_string()),
                    Ok(v) => {
                        let job_id = v.get("job_id").and_then(|x| x.as_str());
                        let seat = v.get("seat").and_then(|x| x.as_str());
                        match (job_id, seat) {
                            (None, None) => {
                                (400, r#"{"error":"job_id or seat required"}"#.to_string())
                            }
                            (Some(id), _) => {
                                let released = fleetd_core::adopt::release_job(id) as usize;
                                (200, format!(r#"{{"ok":true,"released":{released}}}"#))
                            }
                            (None, Some(s)) => {
                                let released = fleetd_core::adopt::release_seat(s);
                                (200, format!(r#"{{"ok":true,"released":{released}}}"#))
                            }
                        }
                    }
                }
            }
        }
        // Resource facts face (FLEETD-RES-002): the probe results behind the
        // CLI `resources summary/list`, as JSON. Board data face — open per
        // read_face_peer (DASHBOARD-001); the data names internal hosts.
        Some("GET") if request_line.contains("/v1/resources") => {
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match store::ledger::open() {
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    Ok(c) => match resources_json(&c) {
                        Ok(j) => (200, j),
                        Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    },
                }
            }
        }
        // Route face (IROH-005): the transport decision per configured
        // host behind the board's via badge. Decided by the same entry as
        // `fleetd iroh status` (scheduler::route_state) on the same facts
        // and state file, so the two faces cannot disagree. Board data face:
        // open per read_face_peer like /v1/resources — it names hosts.
        Some("GET") if request_line.contains("/v1/routes") => {
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match routes_json() {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Iroh discovery face (IROH-HB-PERIODIC): where to dial this
        // process's iroh endpoint. The UDP port is random per restart, so
        // ships ask here on every liveness beat instead of holding a
        // configured address. Read face like /v1/routes: the EndpointId is
        // a public key the status/peers faces already show, and a dial
        // still needs the secret key to be heard. 503 when the iroh face
        // never bound (nothing to dial).
        Some("GET") if request_line.contains("/v1/iroh") => {
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                crate::iroh_liveness::discovery_response()
            }
        }
        // Review gate face (FLEETD-SERVE-001): the GATE-001 backlog and the
        // pass/fail decision, readable and drivable over HTTP as well as the
        // CLI (`fleetd review ...`). Loopback gate only — the checker sits on
        // the flagship host or reaches it through an authenticated relay.
        Some("GET") if request_line.contains("/v1/review") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match store::ledger::open().and_then(|c| store::ledger::review_list(&c)) {
                    Ok(rows) => match serde_json::to_string(&rows) {
                        Ok(j) => (200, j),
                        Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    },
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        Some("POST") if request_line.contains("/v1/review") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                // Same rules as the CLI: a pass must carry evidence, a fail
                // must say what broke. Body: {id, decision, evidence, reason}.
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Err(_) => (400, r#"{"error":"invalid json body"}"#.to_string()),
                    Ok(v) => {
                        let id = v.get("id").and_then(|x| x.as_i64());
                        let decision = v.get("decision").and_then(|x| x.as_str());
                        match (id, decision) {
                            (Some(id), Some("pass")) => {
                                let evidence =
                                    v.get("evidence").and_then(|x| x.as_str()).unwrap_or("");
                                if evidence.is_empty() {
                                    (400, r#"{"error":"evidence required: no evidence, no done"}"#.to_string())
                                } else {
                                    match store::ledger::open()
                                        .and_then(|c| store::ledger::review_pass(&c, id, evidence))
                                    {
                                        Ok(()) => (200, format!(r#"{{"result":"done","id":{id}}}"#)),
                                        Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                                    }
                                }
                            }
                            (Some(id), Some("fail")) => {
                                let reason =
                                    v.get("reason").and_then(|x| x.as_str()).unwrap_or("");
                                if reason.is_empty() {
                                    (400, r#"{"error":"reason required: a rejection must say what failed"}"#.to_string())
                                } else {
                                    match store::ledger::open()
                                        .and_then(|c| store::ledger::review_fail(&c, id, reason))
                                    {
                                        Ok(escalated) => (
                                            200,
                                            format!(
                                                r#"{{"result":"bounced","id":{id},"escalated":{escalated}}}"#
                                            ),
                                        ),
                                        Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                                    }
                                }
                            }
                            _ => (
                                400,
                                r#"{"error":"body must be {id, decision: pass|fail, evidence|reason}"}"#
                                    .to_string(),
                            ),
                        }
                    }
                }
            }
        }
        // Queue dispatch (SEAT-DISPATCH-MCP-001, 2026-12-03 user order): the
        // write face for tray/dashboard dispatch buttons and hub agents —
        // the same submit the MCP fleet_dispatch tool and the CLI run.
        // Loopback gate (strict, same as /v1/review). Body:
        // {repo, task, priority?, source?} → {"ok":true,"id":...}.
        Some("POST") if request_line.contains("/v1/dispatch") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else if let Some(g) = schema_write_guard() {
                g
            } else {
                match serde_json::from_str::<serde_json::Value>(&body) {
                    Err(_) => (400, r#"{"error":"invalid json body"}"#.to_string()),
                    Ok(v) => {
                        let repo = v.get("repo").and_then(|x| x.as_str()).unwrap_or("");
                        let task = v.get("task").and_then(|x| x.as_str()).unwrap_or("");
                        if repo.is_empty() || task.is_empty() {
                            (400, r#"{"error":"repo and task required"}"#.to_string())
                        } else {
                            let result = (|| -> anyhow::Result<String> {
                                let c =
                                    store::ledger::open().map_err(|e| anyhow::anyhow!("{e}"))?;
                                if store::ledger::is_disabled(&c, repo)? {
                                    anyhow::bail!(
                                        "{repo} is GATED — fleetd seat enable {repo} first"
                                    );
                                }
                                let priority =
                                    v.get("priority").and_then(|x| x.as_i64()).unwrap_or(2);
                                let source = v
                                    .get("source")
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("http");
                                Ok(store::queue::submit_with(
                                    &c,
                                    store::queue::SubmitOpts {
                                        task_file: "inline://http-dispatch",
                                        repo,
                                        priority,
                                        preemptible: false,
                                        source,
                                        kind: None,
                                        dedup_key: None,
                                        body: Some(task),
                                        note: None,
                                    },
                                )?)
                            })();
                            match result {
                                Ok(id) => {
                                    (200, format!(r#"{{"ok":true,"id":"{id}","repo":"{repo}"}}"#))
                                }
                                Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                            }
                        }
                    }
                }
            }
        }
        // Presence face (FLEETD-PRESENCE-001): the reconciled liveness of
        // every tmux seat, as written by the 60 s presence watch. Loopback
        // gate only (same as /v1/status; no --public face was chartered).
        // `?state=<name>` narrows to one state, e.g. ?state=blocked-style
        // dashboards ask for ?state=idle. `last_commit` = newest lifecycle
        // event ts for the seat from the ledger. `notes` (FLEETD-MEM-001) =
        // the seat's fleet-memory count, so dashboards read it in one trip.
        // `executor` (FLEETD-EXECUTOR-001) = the seat's registered
        // environment (tmux/container/native/vm; tmux when unregistered).
        // `review` (FLEETD-GATE-001) = the seat's dispatches awaiting an
        // adversarial review pass — the gate backlog, board-visible.
        Some("GET")
            if (request_line.contains("/v1/fleet") || request_line.contains("/v1/seats"))
                && !request_line.contains("/v1/fleet/summary")
                && !request_line.contains("/v1/fleet/map") =>
        {
            // Board data face: open per read_face_peer (DASHBOARD-001).
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                let state_filter = query_param(request_line, "state").unwrap_or_default();
                match seats_json(&state_filter) {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Dispatch board face (FLEETD-DASHBOARD-001): recent dispatches of
        // any state, newest fire first (?limit=N, default 15). Read-only
        // JSON, open per read_face_peer — in-flight/review highlighting is
        // the page's concern.
        Some("GET") if request_line.contains("/v1/dispatches") => {
            let limit = query_param(request_line, "limit")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(15)
                .clamp(1, 200);
            match dispatches_json(limit) {
                Ok(j) => (200, j),
                Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
            }
        }
        // Event tail face (FLEETD-DASHBOARD-001): recent ledger events
        // newest first (?limit=N, default 20). Read-only JSON, open per
        // read_face_peer; the POST ingest above stays loopback-only.
        // Queue pipeline face (FLEETD-DASHBOARD-002): status counts, the
        // active rows, per-repo/source/day completion stats and the dead
        // letters. Read-only JSON, same open read policy as /v1/dispatches.
        Some("GET") if request_line.contains("/v1/queue") => match queue_json() {
            Ok(j) => (200, j),
            Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
        },
        // Seat health face (TRAY-HEALTH-001): per-seat level + the working
        // queue mirror + the alert list. Board data face: open per
        // read_face_peer, like /v1/fleet.
        Some("GET") if request_line.contains("/v1/health") => {
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match crate::health::health_json() {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Water-level face (FLEETD-DASHBOARD-002 / LOADGUARD-001): latest
        // sample + gate word per host. Read-only JSON.
        Some("GET") if request_line.contains("/v1/load") => match load_json() {
            Ok(j) => (200, j),
            Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
        },
        Some("GET") if request_line.contains("/v1/events") => {
            let limit = query_param(request_line, "limit")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(20)
                .clamp(1, 500);
            match events_json(limit) {
                Ok(j) => (200, j),
                Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
            }
        }
        // Operation log (FLEETD-OPLOG-001, 2026-11-29): list + full-text
        // faces. Read-only; admission per token_ok (same policy the board
        // read faces run — exposure is decided by the bind address). The
        // list reads the events table (kind LIKE 'op.host.%'); the file
        // face serves <oplog dir>/<id>.log, id parsed as i64 so the path
        // can never escape the directory.
        Some("GET") if request_line.contains("/v1/oplog") => {
            if !token_ok {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else {
                let req_path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .to_string();
                let log_id = req_path
                    .strip_prefix("/v1/oplog/")
                    .and_then(|s| s.strip_suffix(".log"))
                    .and_then(|s| s.parse::<i64>().ok());
                if let Some(id) = log_id {
                    text_face.set(true);
                    match store::oplog::read_log(id) {
                        Ok(Some(text)) => (200, text),
                        Ok(None) => (404, "not found".to_string()),
                        Err(e) => (500, format!("read error: {e:#}")),
                    }
                } else if req_path == "/v1/oplog" {
                    let n = query_param(request_line, "n")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(50)
                        .clamp(1, 500);
                    let host = query_param(request_line, "host").filter(|s| !s.is_empty());
                    let kind = query_param(request_line, "kind").filter(|s| !s.is_empty());
                    match store::ledger::open()
                        .and_then(|c| store::oplog::list(&c, n, host.as_deref(), kind.as_deref()))
                    {
                        Ok(rows) => match serde_json::to_string(&rows) {
                            Ok(j) => (200, j),
                            Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                        },
                        Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    }
                } else {
                    (404, r#"{"error":"not found"}"#.to_string())
                }
            }
        }
        // Dashboard board page (FLEETD-DASHBOARD-001): GET / serves the
        // single-file HTML (include_str!, zero external assets). The page
        // JS polls the read faces only — GET / is open to any connected
        // peer; the bind address decides exposure.
        Some("GET")
            if request_line
                .split_whitespace()
                .nth(1)
                .map(|p| p == "/" || p.starts_with("/?") || p == "/index.html")
                .unwrap_or(false) =>
        {
            (200, include_str!("dashboard.html").to_string())
        }
        // PWA install faces (FLEET-MOBILE-001 phase 2): the web app
        // manifest and the icon PNGs behind add-to-home-screen. Read faces
        // like the board page itself — open to any connected peer; the bind
        // address decides exposure. Icons must not ride the String payload:
        // the side channel (bin_face) carries the raw octets to the writer.
        Some("GET") if pwa_hit.is_some() => match pwa_hit.unwrap() {
            crate::pwa::Face::Manifest => {
                manifest_face.set(true);
                (200, crate::pwa::MANIFEST.to_string())
            }
            crate::pwa::Face::Icon(bytes) => {
                bin_face.set(Some((bytes, "image/png")));
                (200, String::new())
            }
        },
        // Memory face (FLEETD-MEM-001, docs/agent-support.md §4.2): the
        // convention + storage face for fleet-memory notes. Loopback gate
        // only (NOT a board face — free-form notes stay off the web).
        // GET lists newest-update first; PUT upserts by the UNIQUE key.
        Some("PUT") if request_line.contains("/v1/memory") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                let parsed = serde_json::from_str::<serde_json::Value>(&body);
                match parsed {
                    Ok(v) => {
                        let key = v.get("key").and_then(|x| x.as_str()).unwrap_or("");
                        let content = v.get("content").and_then(|x| x.as_str()).unwrap_or("");
                        let clean =
                            |f: &str| v.get(f).and_then(|x| x.as_str()).filter(|s| !s.is_empty());
                        let result = if key.is_empty() || content.is_empty() {
                            Err(anyhow::anyhow!("key and content required"))
                        } else {
                            store::ledger::open().and_then(|c| {
                                store::ledger::memory_put(
                                    &c,
                                    key,
                                    clean("seat"),
                                    clean("tag"),
                                    content,
                                    clean("source"),
                                )
                            })
                        };
                        match result {
                            Ok(_) => (200, r#"{"ok":true}"#.to_string()),
                            Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                        }
                    }
                    Err(e) => (400, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        Some("GET") if request_line.contains("/v1/memory") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                let seat = query_param(request_line, "seat").filter(|s| !s.is_empty());
                let tag = query_param(request_line, "tag").filter(|s| !s.is_empty());
                let limit = query_param(request_line, "limit")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(20)
                    .clamp(1, 500);
                let rows = store::ledger::open().and_then(|c| {
                    store::ledger::memory_list(&c, seat.as_deref(), tag.as_deref(), limit)
                });
                match rows {
                    Ok(rows) => {
                        let arr: Vec<serde_json::Value> = rows
                            .iter()
                            .map(|r| {
                                serde_json::json!({
                                    "key": r.key,
                                    "seat": r.seat,
                                    "tag": r.tag,
                                    "content": r.content,
                                    "source": r.source,
                                    "created_at": r.created_at,
                                    "updated_at": r.updated_at,
                                })
                            })
                            .collect();
                        match serde_json::to_string(&arr) {
                            Ok(j) => (200, j),
                            Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                        }
                    }
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        _ => (404, r#"{"error":"not found"}"#.to_string()),
    };
    // Binary faces (PWA icons) bypass the String payload entirely: header
    // plus raw octets, Content-Length truthful in bytes.
    if let Some((bytes, bin_ctype)) = bin_face.get() {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {bin_ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(bytes)?;
        return Ok(());
    }
    // The board page is the only non-JSON payload; its doctype sentinel
    // picks the HTML content type, the oplog file face answers text/plain
    // (Cell flag above), the PWA manifest answers manifest+json, everything
    // else stays application/json.
    let ctype = if payload.starts_with("<!DOCTYPE html>") {
        "text/html; charset=utf-8"
    } else if manifest_face.get() {
        "application/manifest+json; charset=utf-8"
    } else if text_face.get() {
        "text/plain; charset=utf-8"
    } else {
        "application/json"
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(resp.as_bytes())?;
    Ok(())
}

/// /v1/status body (the tray tick's payload: version + in-flight count).
/// Shared by the HTTP face and the socket line protocol — one source so
/// both readers can never disagree.
/// VERSION-NEGOT-001, schema half: a binary older than the ledger opened
/// the db read-only (SQLite `query_only`). Every write face answers this
/// explicit 503 instead of a raw SQLite error — reads keep working, only
/// the writes say why they cannot.
fn schema_write_guard() -> Option<(u16, String)> {
    store::ledger::schema_degraded().map(|(db, binary)| {
        (
            503,
            format!(
                r#"{{"error":"ledger schema {db} is newer than this binary ({binary}); writes are read-only, upgrade this binary"}}"#
            ),
        )
    })
}

fn status_schema(c: &rusqlite::Connection) -> Result<serde_json::Value> {
    let db = store::ledger::schema_version(c)?;
    let binary = store::ledger::SCHEMA_VERSION;
    let query_only: bool = c.pragma_query_value(None, "query_only", |row| row.get(0))?;
    let mode = if db > binary || query_only || c.is_readonly(rusqlite::DatabaseName::Main)? {
        "read_only"
    } else if db == binary {
        "normal"
    } else {
        "unavailable"
    };
    Ok(serde_json::json!({ "db": db, "binary": binary, "mode": mode }))
}

pub fn status_json() -> String {
    // Keep answering even when the ledger cannot open, but report that
    // condition so update readiness checks can fail closed.
    match store::ledger::open() {
        Ok(c) => status_json_conn(&c).to_string(),
        Err(_) => degraded_status_json().to_string(),
    }
}

/// [`status_json`] against an explicit connection — the composition seam
/// (TRAY-COUNT-001): the board/summary faces and the contract tests share
/// this one body, so the tray title's in-flight count can never diverge
/// from what the summary face reports.
fn status_json_conn(c: &rusqlite::Connection) -> serde_json::Value {
    let drain = store::queue::drain_since(c).ok().flatten();
    let schema = status_schema(c).ok().unwrap_or_else(|| {
        serde_json::json!({
            "db": null, "binary": store::ledger::SCHEMA_VERSION, "mode": "unavailable"
        })
    });
    let incompatible: Vec<serde_json::Value> = store::iroh::incompatible_list(c)
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "host": m.host,
                "protocol": m.protocol,
                "min_protocol": m.min_protocol,
                "since": m.since,
            })
        })
        .collect();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build_hash": crate::selfupdate::BUILD_HASH,
        "in_flight": store::ledger::in_flight_count_at(c),
        "drain": drain,
        "schema": schema,
        "iroh_incompatible": incompatible,
    })
}

/// The `status` answer when the ledger cannot open at all — the shape
/// [`status_json`] has always kept answering with (version + zeroed
/// columns + mode "unavailable"), extracted so the degraded path is
/// pinned by a test too, not just accidentally exercised.
fn degraded_status_json() -> serde_json::Value {
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build_hash": crate::selfupdate::BUILD_HASH,
        "in_flight": 0,
        "drain": null,
        "schema": { "db": null, "binary": store::ledger::SCHEMA_VERSION, "mode": "unavailable" },
        "iroh_incompatible": [],
    })
}

/// The tray board contract against one connection (TRAY-COUNT-001): the
/// socket `board` command and `/v1/fleet/summary` compose from this one
/// function — one source so the two faces can never disagree about what a
/// seat row or the in-flight count means (the board-bundle-copy lesson:
/// two implementations drift, one function cannot).
fn board_document_conn(c: &rusqlite::Connection) -> serde_json::Value {
    let hosts = hosts_arr_conn(c).map(|(h, _)| h).unwrap_or_default();
    serde_json::json!({
        "status": status_json_conn(c),
        "seats": seats_rows(c, "").unwrap_or_else(|_| serde_json::json!([])),
        "hosts": hosts,
        "dispatches": dispatch_rows(c, 15).unwrap_or_else(|_| serde_json::json!([])),
        "events": event_rows(c, 20).unwrap_or_else(|_| serde_json::json!([])),
    })
}

/// The socket `board` answer. Keeps answering when the ledger cannot open
/// (the tray renders empty sections over the degraded status line, never a
/// protocol error).
fn board_json() -> String {
    match store::ledger::open() {
        Ok(c) => board_document_conn(&c).to_string(),
        Err(_) => serde_json::json!({
            "status": degraded_status_json(),
            "seats": [], "hosts": [], "dispatches": [], "events": [],
        })
        .to_string(),
    }
}

/// `/v1/fleet/summary` body (TRAY-COUNT-001): the tray board contract plus
/// the legacy `fleetd fleet view` keys (open_count / recent_dispatches and
/// each seat's status/current_tag/updated_at). Additive on both sides: the
/// tray title reads status.version + status.in_flight, the fleet view keeps
/// the shape it has always read.
fn summary_json() -> Result<String, String> {
    let c = store::ledger::open().map_err(|e| e.to_string())?;
    Ok(summary_document_conn(&c)?.to_string())
}

/// [`summary_json`] against an explicit connection — the contract test's
/// seam (TRAY-COUNT-001): the whole composition runs against one scratch
/// ledger, never racing the env-dependent open.
fn summary_document_conn(c: &rusqlite::Connection) -> Result<serde_json::Value, String> {
    let board = board_document_conn(c);
    let base = report::summary::build_at(c, 7)?;
    Ok(merge_summary_contract(board, &base))
}

/// Overlay the fleet view's legacy columns onto the board contract. Pure so
/// the handler test pins the merge with fixtures: every enriched seat row
/// gains exactly the legacy columns while keeping the fields the tray
/// renders. Machine rows never enter `seats` (SEAT-HOST-SPLIT-001) — only
/// board rows are merged, legacy-only rows are dropped.
fn merge_summary_contract(
    mut board: serde_json::Value,
    base: &report::summary::Summary,
) -> serde_json::Value {
    board["open_count"] = serde_json::json!(base.open_count);
    board["recent_dispatches"] =
        serde_json::to_value(&base.recent_dispatches).unwrap_or_else(|_| serde_json::json!([]));
    let legacy: std::collections::HashMap<&str, &report::summary::SeatRow> =
        base.seats.iter().map(|s| (s.seat.as_str(), s)).collect();
    if let Some(rows) = board["seats"].as_array_mut() {
        for row in rows.iter_mut() {
            let Some(seat) = row["seat"].as_str() else {
                continue;
            };
            let Some(l) = legacy.get(seat) else { continue };
            row["status"] = serde_json::json!(l.status);
            // BOARD-R5: gate/state/current_task are the separated trio the
            // panel renders. state merges the run signals the board names —
            // the seat's open dispatches row (current_task) and the presence
            // face's run words already on the row — so a live turn from
            // either source reads running; gate never touches it.
            // DASH-TRUTH-001 ②: the presence vocabulary never says "busy" —
            // its run words are active/queued/thinking (the same words the
            // /v1/health face classifies from). The old check matched only
            // "busy", so every stream seat mid-turn collapsed to idle and
            // the board showed the whole fleet idle while turns ran.
            let running = l.current_task.is_some()
                || matches!(
                    row["state"].as_str(),
                    Some("busy") | Some("active") | Some("queued") | Some("thinking")
                );
            row["gate"] = serde_json::json!(l.gate);
            row["state"] = serde_json::json!(if running { "running" } else { "idle" });
            row["current_task"] =
                serde_json::to_value(&l.current_task).unwrap_or(serde_json::Value::Null);
            row["current_tag"] =
                serde_json::to_value(&l.current_tag).unwrap_or(serde_json::Value::Null);
            row["updated_at"] = serde_json::json!(l.updated_at);
        }
    }
    board
}

/// /v1/fleet (seats) body — the reconciled liveness of every seat with
/// notes/executor/review columns. Shared by the HTTP face and the socket
/// line protocol (`seats` command).
///
/// SEAT-HOST-SPLIT-001: machine rows can never appear here — migration v17
/// removed them and this executor filter is defense in depth (a
/// hand-inserted `executor='machine'` row must not masquerade as a seat).
/// Each row carries the seat's current in-flight task plus the watchdog
/// progress head, so the board shows running work without a second fetch.
fn seats_json(state_filter: &str) -> Result<String> {
    let c = store::ledger::open()?;
    Ok(seats_rows(&c, state_filter)?.to_string())
}

/// The board's seat rows against an explicit connection — the composition
/// seam (TRAY-COUNT-001). These rows are exactly the tray's contract:
/// `seat/state/open/blocked/notes/review/task`, the fields
/// `board::board_lines` renders.
fn seats_rows(c: &rusqlite::Connection, state_filter: &str) -> Result<serde_json::Value> {
    let rows = store::ledger::presence_rows(c, state_filter)?;
    let counts: std::collections::HashMap<String, i64> =
        store::ledger::memory_seat_counts(c)?.into_iter().collect();
    let executors = store::ledger::executor_map(c)?;
    // FLEETD-GATE-001: the adversarial-review backlog per seat.
    let review: std::collections::HashMap<String, i64> = store::ledger::review_counts_by_seat(c)?
        .into_iter()
        .collect();
    // in-flight task per seat (first active claimed row wins)
    let active: Vec<store::queue::QueueRow> = store::queue::all_rows(c)?
        .into_iter()
        .filter(|r| matches!(r.status.as_str(), "claimed" | "delivered" | "review"))
        .collect();
    let mut arr: Vec<serde_json::Value> = Vec::new();
    for r in &rows {
        if executors.get(&r.seat).map(String::as_str) == Some("machine") {
            continue;
        }
        let claimed = active
            .iter()
            .find(|w| w.claimed_by.as_deref() == Some(r.seat.as_str()));
        let task = claimed.map(|w| {
            let watch = store::watch::get(c, &w.id).ok().flatten();
            serde_json::json!({
                "id": w.id,
                "repo": w.repo,
                "status": w.status,
                "progress_head": watch.as_ref().and_then(|x| x.last_head.clone()),
                "stall_count": watch.map(|x| x.stall_count),
            })
        });
        arr.push(serde_json::json!({
            "seat": r.seat,
            "state": r.state,
            "executor": executors.get(&r.seat).map(String::as_str).unwrap_or("tmux"),
            "open": r.open,
            "blocked": r.blocked,
            "last_event_ts": r.last_event_ts,
            "last_commit": r.last_commit,
            "notes": counts.get(&r.seat).copied().unwrap_or(0),
            "review": review.get(&r.seat).copied().unwrap_or(0),
            "task": task,
        }));
    }
    Ok(serde_json::Value::Array(arr))
}

/// Seat names for the detail face are tmux session names: conservative
/// charset, same rule the /v1/host/ drilldown applies to host names.
fn is_seat_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// /v1/dispatches body (recent dispatches, newest fire first).
fn dispatches_json(limit: u32) -> Result<String> {
    let c = store::ledger::open()?;
    Ok(dispatch_rows(&c, limit)?.to_string())
}

/// The board's `dispatches` rows against an explicit connection — the
/// composition seam (TRAY-COUNT-001). Serialized field set is
/// store::ledger::DispatchRow (id/seat/tag/state/...); the tray renders
/// what is there and dashes what is not.
fn dispatch_rows(c: &rusqlite::Connection, limit: u32) -> Result<serde_json::Value> {
    let rows = store::ledger::dispatch_list(c, limit)?;
    Ok(serde_json::to_value(&rows)?)
}

/// /v1/events body (recent ledger events, newest first).
fn events_json(limit: u32) -> Result<String> {
    let c = store::ledger::open()?;
    Ok(event_rows(&c, limit)?.to_string())
}

/// The board's `events` tail against an explicit connection — see
/// [`dispatch_rows`] (TRAY-COUNT-001).
fn event_rows(c: &rusqlite::Connection, limit: u32) -> Result<serde_json::Value> {
    let rows = store::ledger::events_list(c, limit)?;
    Ok(serde_json::to_value(&rows)?)
}

/// /v1/queue body (FLEETD-DASHBOARD-002): pipeline counts over every
/// status, the in-flight rows, dead letters and the repo/source/day
/// completion summary (main + archive).
fn queue_json() -> Result<String> {
    use store::queue::{all_rows, stats};
    let c = store::ledger::open()?;
    let rows = all_rows(&c)?;
    let mut counts = std::collections::BTreeMap::new();
    for r in &rows {
        *counts.entry(r.status.clone()).or_insert(0i64) += 1;
    }
    let active: Vec<&store::queue::QueueRow> = rows
        .iter()
        .filter(|r| {
            matches!(
                r.status.as_str(),
                "queued" | "claimed" | "delivered" | "review"
            )
        })
        .collect();
    let dead: Vec<&store::queue::QueueRow> = rows
        .iter()
        .filter(|r| matches!(r.status.as_str(), "failed" | "skipped"))
        .collect();
    let summary = stats(&c)?;
    Ok(serde_json::json!({
        "counts": counts,
        "active": active,
        "dead": dead,
        "summary": summary,
        "generated_at": store::loadsample::now_secs(),
    })
    .to_string())
}

/// The per-host water-level array behind /v1/load and the board's hosts
/// section (SEAT-HOST-SPLIT-001: machines render as hosts, never seats).
fn hosts_arr() -> Result<(Vec<serde_json::Value>, i64)> {
    let c = store::ledger::open()?;
    hosts_arr_conn(&c)
}

/// [`hosts_arr`] against an explicit connection — the composition seam
/// (TRAY-COUNT-001): the board's `hosts` section is the `/v1/load` data
/// face, and the summary composition reads it through here.
fn hosts_arr_conn(c: &rusqlite::Connection) -> Result<(Vec<serde_json::Value>, i64)> {
    let now = store::loadsample::now_secs();
    // VERSION-NEGOT-001: a ship below the protocol window shows an
    // explicit `incompatible` marker on its host row — visible, never a
    // silent kick.
    let incompatible: std::collections::HashSet<String> = store::iroh::incompatible_list(c)?
        .into_iter()
        .map(|m| m.host)
        .collect();
    // Dispatch drain: the local host's gate reads paused the moment the
    // flag is set, not at the next sample round (the persisted gate word
    // catches up through record_and_gate within a sampling interval).
    let draining = store::queue::drain_since(c)?.is_some();
    let self_name = crate::loadwatch::ledger_self_name();
    let hosts: Vec<serde_json::Value> = store::loadsample::table(c)?
        .into_iter()
        .map(|(host, s, g)| {
            let gate = if draining && host == self_name {
                "paused"
            } else {
                g.as_str()
            };
            serde_json::json!({
                "host": host,
                "cpu_pct": s.cpu_pct,
                "mem_pct": s.mem_pct,
                "disk_pct": s.disk_pct,
                "gate": gate,
                "age_secs": now - s.sampled_at,
                "incompatible": incompatible.contains(&host),
            })
        })
        .collect();
    Ok((hosts, now))
}

/// /v1/load body (FLEETD-DASHBOARD-002): latest water-level sample and
/// gate word per host.
fn load_json() -> Result<String> {
    let (hosts, now) = hosts_arr()?;
    Ok(serde_json::json!({ "hosts": hosts, "generated_at": now }).to_string())
}

/// `/v1/routes` body with every input explicit — the testable core.
/// `hosts` are the configured hosts, the same rows `fleetd iroh status`
/// prints, each with the decision that face would print.
pub fn routes_body(
    c: &rusqlite::Connection,
    cfg: &fleetd_core::config::FleetConfig,
    self_host: &str,
    infra_path: &std::path::Path,
    route_state_path: &std::path::Path,
    now: i64,
) -> String {
    serde_json::json!({
        "self": self_host,
        "generated_at": now,
        "hosts": crate::route_state::table(c, cfg, self_host, infra_path, route_state_path, now),
    })
    .to_string()
}

/// `/v1/routes` with the production inputs: the ledger, the default
/// fleet.toml (the same file serve's machine pool loads) and the paths
/// `via_for` uses. A ship without fleet.toml answers an empty table rather
/// than an error — there is simply nothing configured to route.
fn routes_json() -> Result<String> {
    let c = store::ledger::open()?;
    Ok(routes_body(
        &c,
        &board_config(),
        &crate::iroh_face::self_host(),
        &crate::infra::state_path(),
        &crate::route_state::state_path(),
        store::loadsample::now_secs(),
    ))
}

/// The board's `fleet.toml` view: the default config file, or an empty host
/// table on a ship that has none (nothing to route, nothing to show).
fn board_config() -> fleetd_core::config::FleetConfig {
    fleetd_core::config::FleetConfig::load(None).unwrap_or_else(|_| {
        fleetd_core::config::FleetConfig {
            hosts: Vec::new(),
            workers: Vec::new(),
            serve: Default::default(),
            loadguard: Default::default(),
            update: Default::default(),
            flagship: Default::default(),
            tools_config: Default::default(),
        }
    })
}

/// `/v1/host/<name>` body (DASH-3a): single-host drilldown assembled from
/// the same sources the CLI/board already use — LOADGUARD water levels,
/// machine pool stats, resource caps/tools, seat presence and the in-flight
/// task queue. Read-only, no new probes: `status` cross-checks cpu/mem/disk
/// against /v1/load and gate against the same loadsample row. `via` is the
/// route decision for configured hosts (IROH-005), null for any other name.
fn host_json(name: &str) -> Result<String> {
    let c = store::ledger::open()?;
    let now = store::loadsample::now_secs();
    let cfg = board_config();
    let via = cfg
        .hosts
        .iter()
        .any(|h| h.name == name)
        .then(|| crate::route_state::via_for(&c, name, &crate::iroh_face::self_host(), &cfg));
    let load = store::loadsample::latest(&c, name)?;
    let load_v = load.as_ref().map(|(s, g)| {
        serde_json::json!({
            "cpu_pct": s.cpu_pct,
            "mem_pct": s.mem_pct,
            "disk_pct": s.disk_pct,
            "gate": g.as_str(),
            "age_secs": now - s.sampled_at,
            "sampled_at": s.sampled_at,
        })
    });
    store::resources::init(&c)?;
    let rows = store::resources::query(&c, None, Some(name))?;
    let tools: Vec<String> = rows
        .iter()
        .filter(|r| r.kind == "tool" && !r.name.ends_with("-daemon") && r.name != "profile-cache")
        .map(|r| r.name.clone())
        .collect();
    let caps: Vec<String> = rows
        .iter()
        .filter(|r| r.kind == "host")
        .flat_map(|r| fleetd_core::queue::list_from_caps_json(&r.caps))
        .collect();
    let devices: Vec<serde_json::Value> = rows
        .iter()
        .filter(|r| r.kind == "device")
        .map(|r| {
            serde_json::json!({
                "name": r.name, "state": r.state, "holder": r.holder,
                "caps": fleetd_core::queue::list_from_caps_json(&r.caps),
            })
        })
        .collect();
    let seats: Vec<serde_json::Value> = store::ledger::presence_rows(&c, "")?
        .iter()
        .filter(|r| r.seat == name || r.state == "idle" && r.seat.starts_with(name))
        .map(|r| {
            serde_json::json!({
                "seat": r.seat, "state": r.state, "open": r.open,
                "blocked": r.blocked, "last_event_ts": r.last_event_ts,
            })
        })
        .collect();
    let tasks: Vec<serde_json::Value> = store::queue::all_rows(&c)?
        .iter()
        .filter(|r| {
            matches!(
                r.status.as_str(),
                "queued" | "claimed" | "delivered" | "review"
            ) && (r.repo == name || r.claimed_by.as_deref() == Some(name))
        })
        .map(|r| {
            serde_json::json!({
                "id": r.id, "repo": r.repo, "status": r.status,
                "priority": r.priority, "claimed_by": r.claimed_by,
                "source": r.source, "created_at": r.created_at,
            })
        })
        .collect();
    let machine = LIVE_MACHINES
        .get()
        .and_then(|s| s.read().ok())
        .and_then(|v| {
            v.iter()
                .find(|m| m.id == name || m.channel == format!("ssh:{name}"))
                .map(|m| {
                    serde_json::json!({
                        "os": m.os, "slots": m.slots, "running": m.running,
                        "queued": m.queued, "tags": m.tags,
                    })
                })
        });
    Ok(serde_json::json!({
        "host": name,
        "via": via,
        "load": load_v,
        "machine": machine,
        "tools": tools,
        "caps": caps,
        "devices": devices,
        "seats": seats,
        "tasks": tasks,
        "generated_at": now,
    })
    .to_string())
}

/// True when a fresh connection's first bytes look like an HTTP method —
/// the local socket faces carry BOTH protocols: the tray speaks the line
/// protocol (below, FLEETD-TRAY-002: no HTTP words on the tray face), every
/// other local consumer (curl --unix-socket, the CLI machines face) keeps
/// plain HTTP. The new protocol must not break the old clients.
pub(crate) fn looks_like_http(first: &[u8]) -> bool {
    const METHODS: [&[u8]; 6] = [b"GET ", b"POST", b"PUT ", b"HEAD", b"DELE", b"OPTI"];
    METHODS.iter().any(|m| first.starts_with(m))
}

/// Replays a captured prefix before the live connection. The accept loop
/// sniffs the protocol with a plain `read` (UDS peek is nightly-only,
/// unix_socket_peek #76923) and must not lose those bytes — whatever bytes
/// it read are served back to the chosen handler first, the stream after.
struct PrefixStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: Read> Read for PrefixStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl<S: Write> Write for PrefixStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<S: PeerAddr> PeerAddr for PrefixStream<S> {
    fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>> {
        self.inner.peer_addr()
    }
}

/// One command line in, one JSON document out, connection closes
/// (FLEETD-TRAY-002). Commands: `status` | `summary` | `seats [state]` |
/// `dispatches [limit]` | `events [limit]` | `board` (status + seats +
/// dispatches + events in one trip — the native panel's single fetch).
/// Errors come back as {"error": ...} JSON, never as a bare close.
pub fn handle_line_conn<S: Read + Write>(stream: &mut S) -> Result<()> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            break;
        }
        if byte[0] == b'\n' || byte[0] == b'\r' {
            if !line.is_empty() {
                break;
            }
            continue;
        }
        line.push(byte[0]);
        if line.len() > 4096 {
            bail!("command line too long");
        }
    }
    let cmd = String::from_utf8_lossy(&line).to_string();
    let mut parts = cmd.split_whitespace();
    let err = |e: anyhow::Error| format!(r#"{{"error":"{}"}}"#, e);
    let payload = match parts.next() {
        Some("status") => status_json(),
        Some("summary") => summary_json().unwrap_or_else(|e| format!(r#"{{"error":"{e}"}}"#)),
        Some("seats") => seats_json(parts.next().unwrap_or_default()).unwrap_or_else(err),
        Some("dispatches") => {
            let limit = parts
                .next()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(15)
                .clamp(1, 200);
            dispatches_json(limit).unwrap_or_else(err)
        }
        Some("events") => {
            let limit = parts
                .next()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(20)
                .clamp(1, 500);
            events_json(limit).unwrap_or_else(err)
        }
        Some("board") => board_json(),
        // TRAY-HEALTH-001: the seat health view (levels + alerts) and the
        // one-seat detail (task text / pane snapshot / evidence) — the
        // tray's seat menu and detail window read these.
        Some("health") => crate::health::health_json().unwrap_or_else(err),
        Some("seat") => match parts.next() {
            Some(name) if is_seat_name(name) => {
                crate::health::seat_detail_json(name).unwrap_or_else(err)
            }
            _ => r#"{"error":"usage: seat <name>"}"#.to_string(),
        },
        _ => r#"{"error":"unknown command (status|summary|seats|dispatches|events|board|health|seat <name>)"}"#
            .to_string(),
    };
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Concurrency budget for one listener face (SSE-WEDGE-001). One long-lived
/// client — a browser tab parked on the board's seat-stream page, or
/// `fleetd seat attach -f` — used to hold the whole accept loop for as long
/// as the connection lived, so a single tab stalled every other request on
/// that face, `/v1/events` hooks included. Each connection now runs on its
/// own thread; this cap keeps a connection flood from becoming a thread
/// flood. The ledger is WAL + busy_timeout=5s, so concurrent handlers are
/// safe by construction.
const MAX_HANDLERS: usize = 64;

/// Live handler count for one listener face.
static HANDLERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One in-flight handler against the [`MAX_HANDLERS`] budget; the count
/// drops when it drops. A face past capacity refuses the connection rather
/// than queueing behind it.
struct HandlerSlot;

impl HandlerSlot {
    /// Take a slot; `None` when the face is at capacity.
    fn take() -> Option<Self> {
        if HANDLERS.load(std::sync::atomic::Ordering::SeqCst) >= MAX_HANDLERS {
            return None;
        }
        // A race between two takes is bounded by the cap check above: the
        // worst case is one handler past the limit, which the budget's
        // slack absorbs.
        HANDLERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some(HandlerSlot)
    }
}

impl Drop for HandlerSlot {
    fn drop(&mut self) {
        HANDLERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Run `handle` for one accepted stream on its own thread, bounded by the
/// handler budget. Returns `false` when the face was at capacity (the
/// caller drops the connection).
fn spawn_handler<F: FnOnce() + Send + 'static>(handle: F) -> bool {
    let Some(slot) = HandlerSlot::take() else {
        return false;
    };
    std::thread::Builder::new()
        .name("flagship-handle".into())
        .spawn(move || {
            let _slot = slot;
            handle();
        })
        .is_ok()
}

/// Serve events forever on `bind_addr`. Blocks the caller. Pass "127.0.0.1"
/// for the loopback-only default, or "0.0.0.0" when agents reach the flagship
/// over the network (fleetd agent pull mode / dev public relay).
/// Local socket face (default since 2026-11-27): AF_UNIX at ~/.fleetd/flagship.sock.
/// Windows 10 1803+ has native AF_UNIX (std::os::windows::net::UnixListener, same API).
/// A stale socket file is removed before every bind.
#[cfg(unix)]
pub fn serve_on_unix(sock_path: &std::path::Path) -> Result<()> {
    let relay_token = std::env::var("FLEETD_RELAY_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    if let Some(dir) = sock_path.parent() {
        std::fs::create_dir_all(dir).with_context(|| "create socket dir")?;
    }
    let _ = std::fs::remove_file(sock_path); // stale socket from a crashed run
    let listener =
        UnixListener::bind(sock_path).with_context(|| format!("bind unix socket {sock_path:?}"))?;
    eprintln!("fleetd flagship socket: {sock_path:?} (local tray face)");
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                // The same thread-per-connection rule as the TCP face:
                // both the sniff and the handler must leave the accept
                // thread (SSE-WEDGE-001).
                let token = relay_token.clone();
                if !spawn_handler(move || {
                    // Sniff with a plain read (UDS peek is nightly-only,
                    // unix_socket_peek #76923): HTTP clients keep
                    // handle_stream, everything else (the tray) gets the
                    // line protocol. The sniffed bytes are replayed to the
                    // handler via PrefixStream.
                    let mut probe = [0u8; 4];
                    let n = s.read(&mut probe).unwrap_or(0);
                    let res = if looks_like_http(&probe[..n.min(4)]) {
                        let mut buffered = PrefixStream {
                            prefix: probe[..n].to_vec(),
                            pos: 0,
                            inner: s,
                        };
                        handle_stream(&mut buffered, token.as_deref())
                    } else {
                        let mut buffered = PrefixStream {
                            prefix: probe[..n].to_vec(),
                            pos: 0,
                            inner: s,
                        };
                        handle_line_conn(&mut buffered)
                    };
                    if let Err(e) = res {
                        eprintln!("event handling error: {e:#}");
                    }
                }) {
                    eprintln!(
                        "flagship socket at capacity ({MAX_HANDLERS} handlers): connection dropped"
                    );
                }
            }
            Err(e) => eprintln!("accept error: {e:#}"),
        }
    }
    Ok(())
}

/// Windows named-pipe face (D-1: local IPC default, HTTP only with --http).
/// `\\.\pipe\flagship` — the proper Windows counterpart of AF_UNIX; same
/// HTTP-over-stream protocol as the unix socket, handle_stream is reused as is.
/// Backfilled on the 2026-11-29 user order (TRAY-001 had detoured through
/// loopback TCP, violating D-1; this function is the correction).
#[cfg(windows)]
pub fn serve_on_named_pipe(pipe_name: &str) -> Result<()> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::Storage::FileSystem::{
        ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    const PIPE: &str = "\\\\.\\pipe\\flagship";
    let _ = pipe_name; // reserved for future multi-instance naming
    let wide: Vec<u16> = PIPE.encode_utf16().chain(std::iter::once(0)).collect();
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    let relay_token = std::env::var("FLEETD_RELAY_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    eprintln!("fleetd flagship named pipe: {PIPE} (local tray face)");
    loop {
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(anyhow::anyhow!("CreateNamedPipeW failed"));
        }
        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        if connected == 0 {
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            if err != ERROR_PIPE_CONNECTED {
                unsafe { CloseHandle(handle) };
                eprintln!("pipe connect error: {err}");
                continue;
            }
        }
        let mut stream = NamedPipeStream {
            handle: handle as isize,
        };
        // Thread-per-connection like the other two faces: a pipe client
        // that never speaks must not stall the tray (SSE-WEDGE-001).
        // The handle crosses the thread boundary as isize (same repr as
        // NamedPipeStream below): edition-2021 closures capture `close.0`
        // by field path, so even a newtype with `unsafe impl Send` would
        // not help — the raw pointer itself is what gets captured (first
        // seen 2026-12-05, windows run 47528680540; linux builds never
        // compile this face, so the local loop gave no signal).
        let token = relay_token.clone();
        let close = handle as isize;
        if !spawn_handler(move || {
            if let Err(e) = handle_stream(&mut stream, token.as_deref()) {
                eprintln!("event handling error: {e:#}");
            }
            unsafe { CloseHandle(close as *mut std::ffi::c_void) };
        }) {
            eprintln!("named pipe at capacity ({MAX_HANDLERS} handlers): connection dropped");
            unsafe { CloseHandle(handle) };
        }
    }
}

/// Read+Write wrapper over a named-pipe HANDLE so handle_stream can serve it.
#[cfg(windows)]
pub struct NamedPipeStream {
    handle: isize,
}

#[cfg(windows)]
impl std::io::Read for NamedPipeStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        let mut got: u32 = 0;
        let ok = unsafe {
            ReadFile(
                self.handle as *mut _,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(got as usize)
    }
}

#[cfg(windows)]
impl std::io::Write for NamedPipeStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::WriteFile;
        let mut wrote: u32 = 0;
        let ok = unsafe {
            WriteFile(
                self.handle as *mut _,
                buf.as_ptr().cast(),
                buf.len() as u32,
                &mut wrote,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(wrote as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl PeerAddr for NamedPipeStream {
    fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>> {
        Ok(None) // pipe carries no peer address; same boundary semantics as UDS
    }
}

/// Named-pipe client for tray/tests (windows): connect, write one HTTP
/// request, read the whole response. Mirrors fetch_machines_via_socket.
#[cfg(windows)]
pub fn fetch_via_pipe(request: &str) -> Option<String> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL};
    const PIPE: &str = "\\\\.\\pipe\\flagship";
    let wide: Vec<u16> = PIPE.encode_utf16().chain(std::iter::once(0)).collect();
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    let handle = unsafe {
        windows_sys::Win32::Storage::FileSystem::CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            &sa,
            3, // OPEN_EXISTING
            FILE_ATTRIBUTE_NORMAL,
            0 as *mut _,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let mut wrote: u32 = 0;
    unsafe {
        WriteFile(
            handle as *mut _,
            request.as_ptr().cast(),
            request.len() as u32,
            &mut wrote,
            std::ptr::null_mut(),
        );
    }
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let mut got: u32 = 0;
        let ok = unsafe {
            ReadFile(
                handle as *mut _,
                tmp.as_mut_ptr().cast(),
                tmp.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || got == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..got as usize]);
        if buf.len() > 256 * 1024 {
            break;
        }
    }
    unsafe { CloseHandle(handle) };
    Some(String::from_utf8_lossy(&buf).to_string())
}

#[cfg(windows)]
pub fn fetch_machines_via_pipe() -> Option<Vec<MachineStat>> {
    let raw =
        fetch_via_pipe("GET /v1/machines HTTP/1.1\r\nHost: fleetd\r\nConnection: close\r\n\r\n")?;
    let body = raw.split("\r\n\r\n").nth(1)?.trim().to_string();
    serde_json::from_str(&body).ok()
}

#[cfg(windows)]
pub fn serve_on_unix(sock_path: &std::path::Path) -> Result<()> {
    // FLEETD-TRAY-002: flagship.sock on every platform the tray runs on.
    // The named-pipe face (D-1, machines CLI) is spawned separately.
    crate::afunix_win::serve(sock_path)
}

/// Socket path convention (unix=~/.fleetd/flagship.sock; windows=%PROGRAMDATA%\fleetd\
/// flagship.sock). Windows cannot follow the home dir: the flagship may run as the
/// LocalSystem service (systemprofile) while the tray runs as the console
/// user — those homes differ, ProgramData is the one machine-global spot
/// both sides agree on (2026-11-29, found broken on imac's service shape).
/// FLEETD_FLAGSHIP_SOCK overrides on every platform.
pub fn flagship_socket_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("FLEETD_FLAGSHIP_SOCK") {
        if !p.is_empty() {
            return std::path::PathBuf::from(p);
        }
    }
    #[cfg(unix)]
    {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into());
        std::path::Path::new(&home)
            .join(".fleetd")
            .join("flagship.sock")
    }
    #[cfg(windows)]
    {
        let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".into());
        std::path::Path::new(&base)
            .join("fleetd")
            .join("flagship.sock")
    }
}

pub fn serve_on(bind_addr: &str, port: u16) -> Result<()> {
    let relay_token = std::env::var("FLEETD_RELAY_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    if relay_token.is_some() && bind_addr != "127.0.0.1" {
        eprintln!(
            "fleetd relay face: http://{bind_addr}:{port}/v1/agent/heartbeat + /v1/fleet/summary (token required)"
        );
    }
    if relay_token.is_none() && bind_addr != "127.0.0.1" {
        eprintln!(
            "fleetd relay face: no FLEETD_RELAY_TOKEN set; /v1/agent/heartbeat is loopback-only (set the token to admit remote agents)"
        );
    }
    let listener =
        TcpListener::bind((bind_addr, port)).with_context(|| format!("bind {bind_addr}:{port}"))?;
    eprintln!("fleetd event endpoint: http://{bind_addr}:{port}/v1/events");
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                // SSE faces hold a connection open for minutes, so the
                // handler must not run on the accept thread (SSE-WEDGE-001).
                let token = relay_token.clone();
                if !spawn_handler(move || {
                    if let Err(e) = handle_stream(&mut s, token.as_deref()) {
                        eprintln!("event handling error: {e:#}");
                    }
                }) {
                    eprintln!(
                        "event face at capacity ({MAX_HANDLERS} handlers): connection dropped"
                    );
                }
            }
            Err(e) => eprintln!("accept error: {e:#}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_event() {
        let raw = r#"{"seat":"kode","head":"abc1234","open":9,"dirty":2}"#;
        let ev = parse_body(raw).unwrap();
        assert_eq!(ev.seat, "kode");
        assert_eq!(ev.head.as_deref(), Some("abc1234"));
        assert_eq!(ev.open, Some(9));
        assert_eq!(ev.dirty, Some(2));
        assert_eq!(ev.kind, "stop");
    }

    #[test]
    fn rejects_empty_seat() {
        let raw = r#"{"seat":""}"#;
        assert!(parse_body(raw).is_err());
    }

    #[test]
    fn rejects_path_seat() {
        let raw = r#"{"seat":"a/b"}"#;
        assert!(parse_body(raw).is_err());
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(parse_body("{not json").is_err());
    }

    #[test]
    fn heartbeat_admits_by_token_or_loopback_only() {
        // `tokened` is the REAL header match (false when the header is
        // missing OR no token is configured): only it admits a remote peer.
        assert!(heartbeat_admit(true, false), "tokened remote agent");
        assert!(heartbeat_admit(true, true));
        assert!(!heartbeat_admit(false, false), "untokened remote refused");
        // Loopback passes even without any token (local faces).
        assert!(heartbeat_admit(false, true), "loopback still works");
    }

    #[test]
    fn seat_name_gate_and_line_protocol_errors() {
        // The detail face's charset rule (same discipline as /v1/host/).
        assert!(is_seat_name("kode"));
        assert!(is_seat_name("fleetd-a_1"));
        assert!(!is_seat_name(""));
        assert!(!is_seat_name("a/b"));
        assert!(!is_seat_name("with space"));

        // The line protocol's error arms never touch the ledger — a bad or
        // unknown command answers JSON in-band and closes.
        let mut rw = Loopback::new("seat not/good\n");
        handle_line_conn(&mut rw).unwrap();
        assert!(rw.out.contains("usage: seat"), "{}", rw.out);

        let mut rw = Loopback::new("bogus\n");
        handle_line_conn(&mut rw).unwrap();
        assert!(
            rw.out.contains("unknown command") && rw.out.contains("health"),
            "{}",
            rw.out
        );
    }

    /// FLEET-MOBILE-001 phase 2: a raw-byte client so the PWA icon face can
    /// be asserted octet-for-octet (Loopback's String capture would lossy
    /// -re-encode the PNG).
    struct RawClient {
        input: std::io::Cursor<Vec<u8>>,
        out: Vec<u8>,
    }

    impl std::io::Read for RawClient {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.input, buf)
        }
    }

    impl std::io::Write for RawClient {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl PeerAddr for RawClient {
        fn peer_addr(&self) -> std::io::Result<Option<std::net::SocketAddr>> {
            Ok(Some("127.0.0.1:9".parse().unwrap()))
        }
    }

    fn raw_face(request: &str) -> Vec<u8> {
        let mut c = RawClient {
            input: std::io::Cursor::new(request.as_bytes().to_vec()),
            out: Vec::new(),
        };
        handle_stream(&mut c, None).unwrap();
        c.out
    }

    #[test]
    fn pwa_faces_wire_manifest_json_and_raw_icons() {
        // Manifest: 200, its own content type, body is the manifest text.
        let resp = raw_face("GET /manifest.webmanifest HTTP/1.1\r\nHost: b\r\n\r\n");
        let head = String::from_utf8_lossy(&resp).to_string();
        assert!(head.starts_with("HTTP/1.1 200\r\n"), "{}", head);
        assert!(
            head.contains("Content-Type: application/manifest+json"),
            "{}",
            head
        );
        assert!(head.contains("\"short_name\": \"fleetd\""), "{}", head);

        // Icon: 200 image/png, Content-Length truthful, body = exact bytes.
        let resp = raw_face("GET /v1/pwa/icon-192.png HTTP/1.1\r\n\r\n");
        let head_end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&resp[..head_end]).to_string();
        let expected = match crate::pwa::face("/v1/pwa/icon-192.png") {
            Some(crate::pwa::Face::Icon(b)) => b.len(),
            _ => unreachable!(),
        };
        assert!(head.starts_with("HTTP/1.1 200\r\n"), "{}", head);
        assert!(head.contains("Content-Type: image/png"), "{}", head);
        assert!(
            head.contains(&format!("Content-Length: {expected}\r\n")),
            "{}",
            head
        );
        assert_eq!(&resp[head_end + 4..head_end + 12], b"\x89PNG\r\n\x1a\n");

        // Unknown icon path: the 404 catch-all, not a file server.
        let resp = raw_face("GET /v1/pwa/nope.png HTTP/1.1\r\n\r\n");
        assert!(String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 404"));
    }

    /// AGENT-F2: a bundle lands verbatim under the given dir with the
    /// landing audited; traversal-shaped ids, unknown tasks and empty
    /// bodies all refuse.
    #[test]
    fn agent_bundle_stores_verbatim_and_audits() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        ledger::migrate(&c).unwrap();
        c.execute(
            "INSERT INTO tasks(id,host,repo,task_file,state,created_at,kind,payload)
             VALUES('exec-x','ship-a','','','pending-pull',1,'exec','{}')",
            [],
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("fleetd-bundle-test-{}", std::process::id()));

        let out = store_agent_bundle_for(
            &c,
            &dir,
            "POST /v1/agent/bundle/exec-x HTTP/1.1",
            b"PKbytes",
        )
        .unwrap();
        assert!(
            out.contains(r#""ok":true"#) && out.contains("exec-x.tgz"),
            "{out}"
        );
        let stored = std::fs::read(dir.join("exec-x.tgz")).unwrap();
        assert_eq!(stored, b"PKbytes");
        let (kind, seat): (String, String) = c
            .query_row(
                "SELECT kind, seat FROM events ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "agent.bundle");
        assert_eq!(seat, "ship-a");

        // A path segment never becomes a path: traversal, unknown task
        // and empty body all refuse.
        assert!(
            store_agent_bundle_for(&c, &dir, "POST /v1/agent/bundle/..%2Fx HTTP/1.1", b"x")
                .is_err()
        );
        assert!(
            store_agent_bundle_for(&c, &dir, "POST /v1/agent/bundle/nope-x HTTP/1.1", b"x")
                .is_err()
        );
        assert!(
            store_agent_bundle_for(&c, &dir, "POST /v1/agent/bundle/exec-x HTTP/1.1", b"").is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal Read+Write pair for the line-protocol face: one command
    /// line in, the answer captured verbatim.
    struct Loopback {
        buf: std::io::Cursor<Vec<u8>>,
        out: String,
    }

    impl Loopback {
        fn new(cmd: &str) -> Self {
            Self {
                buf: std::io::Cursor::new(cmd.as_bytes().to_vec()),
                out: String::new(),
            }
        }
    }

    impl std::io::Read for Loopback {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.buf, buf)
        }
    }

    impl std::io::Write for Loopback {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.out.push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn routes_body_mirrors_the_status_face() {
        // IROH-005: the board's route face is the status face's decision —
        // same facts, same state file, one entry per configured host.
        let root = std::env::temp_dir().join(format!("fleetd-routes-body-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        c.execute(
            "INSERT INTO events(seat, ts, head, open_count, dirty_count, kind) VALUES('wr', 990, 'x', 0, 0, 'heartbeat')",
            [],
        )
        .unwrap();
        let infra = root.join("infra-watch.json");
        std::fs::write(&infra, r#"{"wr":"up"}"#).unwrap();
        let state = root.join("route-state.json");
        let cfg: fleetd_core::config::FleetConfig =
            toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();
        let body: serde_json::Value =
            serde_json::from_str(&routes_body(&c, &cfg, "flagship", &infra, &state, 1000)).unwrap();
        assert_eq!(body["self"], "flagship");
        assert_eq!(body["generated_at"], 1000);
        assert_eq!(body["hosts"], serde_json::json!({"wr": "direct"}));
        // The per-host face reads the same decision off the same file.
        assert_eq!(
            crate::route_state::decide(&c, "wr", "flagship", &cfg, &infra, &state, 1000),
            "direct"
        );
        assert_eq!(
            crate::route_state::RouteState::load(&state).last_route("wr"),
            Some(fleetd_core::route::Route::Direct)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // --- TRAY-COUNT-001: the summary face carries the tray board contract ---
    //
    // The tray title ("fleetd X - N in flight") reads status.version +
    // status.in_flight off the board/status answers; the HTTP
    // /v1/fleet/summary face must answer the same fields plus the hosts
    // array and the enriched seat rows, without dropping the fleet view's
    // legacy columns. All faces compose through summary_document_conn /
    // board_document_conn against ONE scratch connection — no env races.

    /// A scratch ledger connection, unique per call (parallel tests never
    /// share a db file), migrated to the current schema via open_at.
    fn scratch_ledger(tag: &str) -> (std::path::PathBuf, rusqlite::Connection) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-tray-count-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let c = store::ledger::open_at(&dir.join("ledger.db")).expect("scratch ledger opens");
        (dir, c)
    }

    #[test]
    fn summary_contract_carries_status_inflight_hosts_and_enriched_seats() {
        let (dir, c) = scratch_ledger("summary-contract");
        // One seat with both faces of the row: the legacy seats table
        // columns the fleet view reads and the presence row the tray reads.
        c.execute(
            "INSERT INTO seats (seat, cwd, status, current_tag, updated_at)
             VALUES ('kode', '/tmp/kode', 'working', 'K-1', 111)",
            [],
        )
        .unwrap();
        store::ledger::presence_upsert(&c, "kode", "busy", None, Some(100), None, false, 2, 1, 100)
            .unwrap();
        // Three dispatches through the production seam: two stay in flight,
        // one is closed — in_flight must count exactly the open ones.
        let a = store::ledger::record_dispatch(&c, "kode", "TRAY-COUNT-a", None).unwrap();
        let b = store::ledger::record_dispatch(&c, "kode", "TRAY-COUNT-b", None).unwrap();
        let c_id = store::ledger::record_dispatch(&c, "kode", "TRAY-COUNT-c", None).unwrap();
        c.execute(
            "UPDATE dispatches SET finished_at = 999, outcome = 'completed', state = 'done'
             WHERE id = ?1",
            rusqlite::params![a],
        )
        .unwrap();
        assert_ne!(a, b, "record_dispatch must insert distinct rows");
        // Distinct fire times: both dispatch lists order newest-first, and
        // same-second rows would leave the order to an implicit tie-break.
        c.execute(
            "UPDATE dispatches SET fired_at = 300 WHERE id = ?1",
            rusqlite::params![a],
        )
        .unwrap();
        c.execute(
            "UPDATE dispatches SET fired_at = 200 WHERE id = ?1",
            rusqlite::params![b],
        )
        .unwrap();
        c.execute(
            "UPDATE dispatches SET fired_at = 100 WHERE id = ?1",
            rusqlite::params![c_id],
        )
        .unwrap();
        // One host sample so the hosts section carries a real row.
        c.execute(
            "INSERT INTO load_samples (host, sampled_at, cpu_pct, mem_pct, disk_pct, gate)
             VALUES ('coding', 500, 12.0, 34.0, 56.0, 'open')",
            [],
        )
        .unwrap();

        let v = summary_document_conn(&c).expect("summary builds");
        // The tray title contract: version + in-flight, the exact fields
        // board::board_lines line 0 renders.
        assert!(
            v["status"]["version"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "status.version missing: {v}"
        );
        assert_eq!(
            v["status"]["in_flight"].as_i64(),
            Some(2),
            "two open dispatches must read in_flight=2: {v}"
        );
        // The fleet view contract keeps its own count under its own key —
        // same SQL, both faces agree.
        assert_eq!(v["open_count"].as_i64(), Some(2), "{v}");
        // Enriched seat row: tray fields AND legacy columns on one row.
        // BOARD-R5: state reads running from the two open dispatches (the
        // presence word would have said busy), gate is a separate fact, and
        // current_task names the newest in-flight order.
        let row = &v["seats"][0];
        assert_eq!(row["seat"], "kode", "{v}");
        assert_eq!(row["state"], "running", "R5 run state: {v}");
        assert_eq!(row["gate"], "open", "{v}");
        assert_eq!(row["current_task"], "TRAY-COUNT-b", "newest open row: {v}");
        assert_eq!(row["open"], 2, "{v}");
        assert_eq!(row["blocked"], 1, "{v}");
        assert_eq!(row["notes"], 0, "{v}");
        assert_eq!(row["review"], 0, "{v}");
        assert!(
            row["task"].is_null(),
            "no claimed queue row -> task null: {v}"
        );
        assert_eq!(row["status"], "working", "legacy status kept: {v}");
        assert_eq!(row["current_tag"], "K-1", "legacy tag kept: {v}");
        assert_eq!(row["updated_at"], 111, "legacy updated_at kept: {v}");
        // Hosts section = the /v1/load data face.
        assert_eq!(v["hosts"][0]["host"], "coding", "{v}");
        assert_eq!(v["hosts"][0]["gate"], "open", "{v}");
        assert_eq!(v["hosts"][0]["cpu_pct"], 12.0, "{v}");
        // Dispatch + event tails are arrays the tray can render.
        assert_eq!(v["dispatches"].as_array().map(|a| a.len()), Some(3), "{v}");
        assert_eq!(
            v["recent_dispatches"].as_array().map(|a| a.len()),
            Some(3),
            "{v}"
        );
        // Newest first on both faces: a (300) > b (200) > c (100).
        assert_eq!(v["recent_dispatches"][0]["tag"], "TRAY-COUNT-a", "{v}");
        assert_eq!(v["dispatches"][0]["tag"], "TRAY-COUNT-a", "{v}");
        assert!(v["events"].is_array(), "{v}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_summary_contract_overlays_legacy_columns_and_drops_legacy_only_rows() {
        let board: serde_json::Value = serde_json::json!({
            "status": {"version": "9.9.9", "in_flight": 1},
            "seats": [{"seat": "kode", "state": "active", "open": 1, "blocked": 0,
                       "notes": 3, "review": 0, "task": null}],
            "hosts": [], "dispatches": [], "events": [],
        });
        let base = report::summary::Summary {
            seats: vec![
                report::summary::SeatRow {
                    seat: "kode".into(),
                    status: "working".into(),
                    gate: "open".into(),
                    state: "idle".into(),
                    current_task: None,
                    current_tag: Some("K-1".into()),
                    updated_at: 111,
                },
                // A legacy-only row (e.g. a machine executor row) must not
                // re-enter the seats array (SEAT-HOST-SPLIT-001).
                report::summary::SeatRow {
                    seat: "machine-only".into(),
                    status: "idle".into(),
                    gate: "open".into(),
                    state: "idle".into(),
                    current_task: None,
                    current_tag: None,
                    updated_at: 7,
                },
            ],
            recent_dispatches: vec![report::summary::DispatchRow {
                id: 9,
                seat: "kode".into(),
                tag: "K-9".into(),
                fired_at: 1,
                finished_at: None,
                outcome: None,
            }],
            open_count: 7,
        };
        let v = merge_summary_contract(board, &base);
        let row = &v["seats"][0];
        // BOARD-R5: a presence run word reads running in the summary face
        // (open dispatch row or active/queued/thinking presence — either
        // source), and the separated trio is present. DASH-TRUTH-001 ②:
        // "active" is the word the presence table actually writes for a
        // mid-turn stream seat; the old merge matched only "busy", a word
        // that vocabulary never emits. The RAW board doc the tray renders
        // is untouched by this overlay (board_json never merges).
        assert_eq!(row["state"], "running", "run signals merged: {v}");
        assert_eq!(row["gate"], "open", "{v}");
        assert_eq!(row["current_task"], serde_json::Value::Null, "{v}");
        assert_eq!(row["notes"], 3, "tray fields kept: {v}");
        assert_eq!(row["status"], "working", "legacy column overlaid: {v}");
        assert_eq!(row["current_tag"], "K-1", "legacy column overlaid: {v}");
        assert_eq!(row["updated_at"], 111, "legacy column overlaid: {v}");
        assert_eq!(
            v["seats"].as_array().map(|a| a.len()),
            Some(1),
            "legacy-only seat must not re-enter: {v}"
        );
        assert_eq!(v["open_count"], 7, "{v}");
        assert_eq!(v["recent_dispatches"][0]["tag"], "K-9", "{v}");
    }

    #[test]
    fn merge_summary_contract_reads_every_presence_run_word() {
        // DASH-TRUTH-001 ②: the presence vocabulary's three run words all
        // read running; idle (or gone/dead) with no open dispatch row does
        // not — the board's seat rows are run truth, gate stays its own
        // column.
        let mk = |state: &str| {
            let board: serde_json::Value = serde_json::json!({
                "status": {"version": "9.9.9", "in_flight": 0},
                "seats": [{"seat": "kode", "state": state, "open": 0, "blocked": 0,
                           "notes": 0, "review": 0, "task": null}],
                "hosts": [], "dispatches": [], "events": [],
            });
            let base = report::summary::Summary {
                seats: vec![report::summary::SeatRow {
                    seat: "kode".into(),
                    status: "idle".into(),
                    gate: "open".into(),
                    state: "idle".into(),
                    current_task: None,
                    current_tag: None,
                    updated_at: 1,
                }],
                recent_dispatches: vec![],
                open_count: 0,
            };
            merge_summary_contract(board, &base)["seats"][0]["state"]
                .as_str()
                .unwrap_or("")
                .to_string()
        };
        for word in ["active", "queued", "thinking", "busy"] {
            assert_eq!(mk(word), "running", "presence word {word} is a live turn");
        }
        for word in ["idle", "gone", "dead", "stuck"] {
            assert_eq!(mk(word), "idle", "presence word {word} is not a live turn");
        }
    }

    #[test]
    fn degraded_status_keeps_the_tray_title_shape() {
        // Ledger down: the status answer must still carry the two fields the
        // tray title parses (parse_status reads version + in_flight, both
        // required keys), so the tray renders "fleetd X - 0 in flight", never
        // nothing.
        let v = degraded_status_json();
        assert!(v["version"].as_str().is_some_and(|s| !s.is_empty()), "{v}");
        assert_eq!(v["in_flight"], 0, "{v}");
        assert_eq!(v["schema"]["mode"], "unavailable", "{v}");
    }

    /// SSE-WEDGE-001: two handlers must run at once. Before the fix every
    /// connection was handled on the accept thread, so one long-lived
    /// client (a board tab parked on the seat-stream face, or
    /// `fleetd seat attach -f`) serialised every other request behind it —
    /// observed live: `/v1/routes` timing out at 6 s while an SSE client was
    /// held, 1.3 ms the moment it left.
    #[test]
    fn handlers_run_in_parallel_not_in_turn() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let inside = Arc::new(AtomicBool::new(false));
        let saw = Arc::new(std::sync::Mutex::new(false));

        let probe = inside.clone();
        let a = inside.clone();
        assert!(spawn_handler(move || {
            a.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(500));
            a.store(false, Ordering::SeqCst);
        }));
        // Wait until handler A is inside, then start B and sample A's flag:
        // concurrent handlers see A still inside, serial ones only run after
        // A cleared it.
        for _ in 0..400 {
            if probe.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let b = inside.clone();
        let rec = saw.clone();
        assert!(spawn_handler(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            *rec.lock().unwrap() = b.load(Ordering::SeqCst);
        }));
        std::thread::sleep(std::time::Duration::from_millis(650));
        assert!(
            *saw.lock().unwrap(),
            "handler B could not see handler A in flight: handlers are serial again"
        );
    }

    /// The handler budget must be finite: past it a connection is refused
    /// rather than queued, so a connection flood becomes a reset instead of
    /// a thread fork bomb.
    #[test]
    fn handler_budget_is_finite() {
        let mut taken = 0usize;
        loop {
            // Refusal is the end of the fill, not a failure: past the
            // budget a connection is reset rather than queued.
            if !spawn_handler(|| {
                std::thread::sleep(std::time::Duration::from_millis(150));
            }) {
                break;
            }
            taken += 1;
        }
        assert!(
            taken > 0 && taken <= MAX_HANDLERS + 2,
            "{taken} handlers in flight against a budget of {MAX_HANDLERS}"
        );
        // Let the parked handlers release their slots before anything else
        // in this binary needs any.
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}
