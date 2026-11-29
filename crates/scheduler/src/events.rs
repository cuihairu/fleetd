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

const MAX_BODY: usize = 256 * 1024;

/// Parse a JSON seat event body. Kept strict on the fields the verdict needs.
pub fn parse_body(raw: &str) -> Result<SeatEvent> {
    let ev: SeatEvent = serde_json::from_str(raw).context("parse event JSON")?;
    if ev.seat.is_empty() || ev.seat.contains('/') || ev.seat.contains('\\') {
        bail!("invalid seat name: {}", ev.seat);
    }
    Ok(ev)
}

/// Ingest one event into the ledger and return the verdict.
pub fn ingest(raw: &str) -> Result<String> {
    let ev = parse_body(raw)?;
    let c = ledger::open()?;
    let verdict = ledger::ingest(&c, &ev)?;
    Ok(verdict.as_str().to_string())
}

/// Ingest + run the auto-dispatch decision (serve path only).
/// Returns (verdict, decision_summary).
pub fn ingest_and_dispatch(raw: &str, auto: bool) -> Result<(String, String)> {
    let ev = parse_body(raw)?;
    let c = ledger::open()?;
    let verdict = ledger::ingest(&c, &ev)?;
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
    let summary = match &decision {
        fleetd_core::dispatcher::Decision::Noop { reason } => format!("noop: {reason}"),
        _ => format!("would: {:?}", decision),
    };
    Ok((verdict.as_str().into(), summary))
}

/// Minimal HTTP/1.1 handler — no framework. Reads one request, answers JSON.
/// Peer-address abstraction: TCP streams expose a peer IP for the loopback
/// gate; UDS carries none — the socket file itself is the local boundary.
trait PeerAddr {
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

/// 泛化到 Read+Write:HTTP 解析只做读写,UnixListener/插座面同链路复用
/// (2026-11-27 UNIX socket 默认面拆分)。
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
    let body = String::from_utf8_lossy(&buf[body_start..(body_start + content_len).min(buf.len())])
        .to_string();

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

    // The oplog full-text face (/v1/oplog/<id>.log) answers text/plain —
    // everything else stays JSON (board HTML below keeps its sentinel).
    let text_face = std::cell::Cell::new(false);
    let (status, payload) = match request_line.split_whitespace().next() {
        Some("POST") if request_line.contains("/v1/events") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                match ingest(&body) {
                    Ok(v) => (200, format!(r#"{{"verdict":"{}"}}"#, v)),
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
        // Read-only fleet summary for remote dashboards (2026-11-27).
        // Loopback by default; token required when the relay face is on.
        Some("GET") if request_line.contains("/v1/fleet/summary") => {
            if !token_ok {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else {
                match report::summary::build(7) {
                    Ok(s) => match serde_json::to_string(&s) {
                        Ok(j) => (200, j),
                        Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                    },
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                }
            }
        }
        // Local status face for the tray (2026-11-27 用户令「tray 尽量用
        // UNIX socket 通信」): loopback-only, no token — the tray pulls
        // version/port/in-flight from here each tick instead of sharing
        // process memory, so the tray keeps working when serve moves to
        // another process. Non-loopback peers get 403.
        Some("GET") if request_line.contains("/v1/status") => {
            if !loopback_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                let busy = store::ledger::in_flight_count();
                (
                    200,
                    format!(
                        r#"{{"version":"{}","in_flight":{}}}"#,
                        env!("CARGO_PKG_VERSION"),
                        busy
                    ),
                )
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
                && !request_line.contains("/v1/fleet/summary") =>
        {
            // Board data face: open per read_face_peer (DASHBOARD-001).
            if !read_face_peer(stream) {
                (403, r#"{"error":"loopback only"}"#.to_string())
            } else {
                let state_filter = query_param(request_line, "state").unwrap_or_default();
                let face = store::ledger::open().and_then(|c| {
                    let rows = store::ledger::presence_rows(&c, &state_filter)?;
                    let counts: std::collections::HashMap<String, i64> =
                        store::ledger::memory_seat_counts(&c)?.into_iter().collect();
                    let executors = store::ledger::executor_map(&c)?;
                    // FLEETD-GATE-001: the adversarial-review backlog per
                    // seat — dashboards show work awaiting a checker.
                    let review: std::collections::HashMap<String, i64> =
                        store::ledger::review_counts_by_seat(&c)?
                            .into_iter()
                            .collect();
                    Ok((rows, counts, executors, review))
                });
                match face {
                    Ok((rows, counts, executors, review)) => {
                        let arr: Vec<serde_json::Value> = rows
                            .iter()
                            .map(|r| {
                                serde_json::json!({
                                    "seat": r.seat,
                                    "state": r.state,
                                    "executor": executors
                                        .get(&r.seat)
                                        .map(String::as_str)
                                        .unwrap_or("tmux"),
                                    "open": r.open,
                                    "blocked": r.blocked,
                                    "last_event_ts": r.last_event_ts,
                                    "last_commit": r.last_commit,
                                    "notes": counts.get(&r.seat).copied().unwrap_or(0),
                                    "review": review.get(&r.seat).copied().unwrap_or(0),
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
        // Dispatch board face (FLEETD-DASHBOARD-001): recent dispatches of
        // any state, newest fire first (?limit=N, default 15). Read-only
        // JSON, open per read_face_peer — in-flight/review highlighting is
        // the page's concern.
        Some("GET") if request_line.contains("/v1/dispatches") => {
            let limit = query_param(request_line, "limit")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(15)
                .clamp(1, 200);
            match store::ledger::open().and_then(|c| store::ledger::dispatch_list(&c, limit)) {
                Ok(rows) => match serde_json::to_string(&rows) {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                },
                Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
            }
        }
        // Event tail face (FLEETD-DASHBOARD-001): recent ledger events
        // newest first (?limit=N, default 20). Read-only JSON, open per
        // read_face_peer; the POST ingest above stays loopback-only.
        Some("GET") if request_line.contains("/v1/events") => {
            let limit = query_param(request_line, "limit")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(20)
                .clamp(1, 500);
            match store::ledger::open().and_then(|c| store::ledger::events_list(&c, limit)) {
                Ok(rows) => match serde_json::to_string(&rows) {
                    Ok(j) => (200, j),
                    Err(e) => (500, format!(r#"{{"error":"{}"}}"#, e)),
                },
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
    // The board page is the only non-JSON payload; its doctype sentinel
    // picks the HTML content type, the oplog file face answers text/plain
    // (Cell flag above), everything else stays application/json.
    let ctype = if payload.starts_with("<!DOCTYPE html>") {
        "text/html; charset=utf-8"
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

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Serve events forever on `bind_addr`. Blocks the caller. Pass "127.0.0.1"
/// for the loopback-only default, or "0.0.0.0" when agents reach the flagship
/// over the network (fleetd agent pull mode / dev public relay).
/// 本机 socket 面(2026-11-27 默认):AF_UNIX,路径 ~/.fleetd/flagship.sock。
/// Windows 10 1803+ 原生 AF_UNIX(std::os::windows::net::UnixListener 同 API)。
/// 每次 bind 前清残留 socket 文件。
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
                if let Err(e) = handle_stream(&mut s, relay_token.as_deref()) {
                    eprintln!("event handling error: {e:#}");
                }
            }
            Err(e) => eprintln!("accept error: {e:#}"),
        }
    }
    Ok(())
}

/// Windows 侧没有 AF_UNIX 面：std 的 windows UnixListener 是 nightly-only
/// (`windows_unix_domain_sockets`)，且 2026-11-28 dispatch 已钦定 tray↔flagship
/// 走 loopback TCP——windows 的本机面就是 `serve_on("127.0.0.1", 3790)`。

/// Socket 路径约定:~/.fleetd/flagship.sock(全平台同一规则)。
pub fn flagship_socket_path() -> std::path::PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home)
        .join(".fleetd")
        .join("flagship.sock")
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
                if let Err(e) = handle_stream(&mut s, relay_token.as_deref()) {
                    eprintln!("event handling error: {e:#}");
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
}
