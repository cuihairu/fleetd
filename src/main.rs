// Headless dispatch channel (2026-11-27): spawn `claude -p` per task, JSONL
// event stream as the source of truth; tmux demoted to debug surface.
// Embedded CPython (PyO3): linux flagship links system libpython; windows seats
// link python3.dll (abi3) and use the bundled runtime/ directory. See pyhost.
// Windows tray: standalone fleetd-tray.exe (crates/fleetd-tray).

use anyhow::{Context, Result};
use fleetd_core::config::{FleetConfig, Host};
use fleetd_core::launch;
// Unified entry aliases after the workspace split (2026-11-27): call
// sites keep their short paths — the split moves boundaries only.
use ::probe::discover;
use agent::agent_loop;
use fleetd_core::topology;
use probe::probe;
use report::{fleet_view, map as fleet_map, summary};
use scheduler::jobs;
use scheduler::watch;
use scheduler::{events, headless, presence, pyhost};
#[cfg(target_os = "windows")]
use service::scm_service;
use store::ledger;
use store::resources;
mod cli;
// The `scheduler` submodule must NOT be imported under its own name: it
// shadows the crate, making every `scheduler::jobs` resolve to the module.
use mcp::mcp_server;
use mcp::tools;
use rusqlite::Connection;
use scheduler::scheduler as sched;
use service as svc;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Count running claude processes on a host.
/// Returns Err if the host is unreachable (ssh fails), so callers can skip it.
/// local: pgrep -c claude ; windows: tasklist | findstr /c:"claude.exe"
fn count_claude(h: &Host) -> Result<usize> {
    let out = if h.ssh == "local" {
        if cfg!(target_os = "windows") {
            Command::new("tasklist")
                .arg("/fi")
                .arg("imagename eq claude.exe")
                .output()?
        } else {
            Command::new("pgrep").arg("-c").arg("claude").output()?
        }
    } else if h.os == "windows" {
        Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &h.ssh])
            .arg("tasklist /fi \"imagename eq claude.exe\"")
            .output()?
    } else {
        Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &h.ssh])
            .arg("pgrep -c claude || true")
            .output()?
    };

    // ssh non-zero exit = unreachable / auth failure -> treat as Err.
    if h.ssh != "local" && !out.status.success() {
        anyhow::bail!("host {} unreachable (ssh exit {})", h.name, out.status);
    }

    let text = String::from_utf8_lossy(&out.stdout).to_string();
    // local pgrep prints the count; ssh wraps it; tasklist prints lines.
    if h.ssh == "local" && !cfg!(target_os = "windows") {
        Ok(text.trim().parse().unwrap_or(0))
    } else {
        Ok(text.matches("claude").count())
    }
}

/// Uncommitted-change count in a seat's workspace repo (the review checker's
/// ground truth helper). None when the workspace is missing or not a repo —
/// off-host seats report "-" rather than a fake zero.
/// Pure-read face on the typed libtmux path (LIBTMUX-PROD-001); the
/// injection flows' captures stay CLI (write faces stay tmux CLI per order).
fn tmux_capture(seat: &str, lines: usize) -> anyhow::Result<String> {
    fleetd_core::executor::tmux_pane_capture(None, seat, Some(lines))
}

fn tmux_paste(seat: &str, text: &str) -> anyhow::Result<()> {
    // SEAT-FEED-TMUX-001: one paste implementation for both callers (the
    // human send face here and the events consumer's tmux feed face).
    fleetd_core::executor::tmux_paste_buffer(None, seat, text)
}

fn seat_dirty_count(seat: &str) -> Option<i64> {
    let path = Path::new("/home/cui/workspaces").join(seat);
    let out = Command::new("git")
        .args(["-C", &path.display().to_string(), "status", "--porcelain"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count() as i64,
    )
}

/// The one ledger open both dispatch routes record through
/// (DISPATCH-LEDGER-001): the unified `~/.fleetd/ledger.db` (FLEETD_DB
/// aware). The legacy dispatch ledger (`~/.fleetd/fleetd.db`, then the
/// pre-move `~/.hermes/fleetd.db` via `paths::dispatch_db_path`) is no
/// longer written — its rows stay as history and no reader consumes them
/// programmatically anymore (board, gate, queue and the relay faces all
/// open the ledger). Same defect the machine route fixed earlier as
/// MACHINE-ACCOUNTING defect 2: a row in a database nothing else reads.
fn dispatch_ledger_conn() -> Result<Connection> {
    ledger::open().context("open ledger for tasks row")
}

/// The dispatched tasks row — one shape for both routes. BOARD-R3: the id
/// is caller-supplied and shared with the machine-plane Job.id, so the
/// launcher's done callback (which knows only the id it was shipped with)
/// closes exactly this row.
fn record_dispatch_row(
    conn: &Connection,
    id: &str,
    host: &str,
    repo: &str,
    task_file: &str,
) -> Result<String> {
    conn.execute(
        "INSERT INTO tasks (id, host, repo, task_file, state, created_at) VALUES (?1, ?2, ?3, ?4, 'dispatched', ?5)",
        rusqlite::params![id, host, repo, task_file, now()],
    )?;
    Ok(id.to_string())
}

/// BOARD-R1: the `fleetd job status <dispatch-id>` face. The ADOPTED
/// receipt proves a handover, nothing more (2026-12-04/05: 30+ ADOPTED
/// dispatches read as "chain broken" from the coding side while every seat
/// log said ran-to-completion). This reads the ledger row the dispatch
/// printed as `LEDGER id=...`, then samples the seat's scratch log on the
/// host run face twice a few seconds apart and prints running / done /
/// unknown per `jobstatus::verdict`, with the log path and tail inline.
fn job_status_face(c: &Connection, id: &str) -> Result<()> {
    let row = ledger::task_row(c, id)?.with_context(|| {
        format!("no dispatch row '{id}' — use the id dispatch printed as LEDGER id=...")
    })?;
    if row.kind.as_deref() == Some("exec") {
        anyhow::bail!("'{id}' is a relay exec request, not a dispatch — no seat log exists for it");
    }
    let ago = now().saturating_sub(row.created_at.max(0) as u64);
    println!(
        "JOB id={} host={} repo={} state={} dispatched={}s ago",
        row.id, row.host, row.repo, row.state, ago
    );
    // One probe round = resolve the host, name the log, run the stat face.
    // Any failure here is the verdict, not an error: an unreachable host
    // must print unknown, not abort the operator's script.
    let probe = || -> Result<(String, fleetd_core::jobstatus::ProbeSample)> {
        let cfg = load_config_reporting(None)?;
        let host = fleetd_core::hostexec::resolve(&cfg, &row.host)?;
        let log = fleetd_core::jobstatus::remote_log_path(&host.scratch_dir(), &row.repo);
        let out = fleetd_core::hostexec::run(
            &host,
            &fleetd_core::jobstatus::probe_command(&host.os, &log),
            15,
        )?;
        let sample = fleetd_core::jobstatus::parse_probe(&host.os, &out.stdout, now());
        Ok((log, sample))
    };
    let (log, first) = match probe() {
        Ok(v) => v,
        Err(e) => {
            println!("VERDICT unknown — cannot probe the log on {}: {e:#}", row.host);
            return Ok(());
        }
    };
    println!("LOG path={log}");
    println!(
        "SAMPLE1 size={} age={}s",
        opt_u64(first.size_bytes),
        opt_u64(first.age_secs)
    );
    std::thread::sleep(std::time::Duration::from_secs(3));
    let second = match probe() {
        Ok((_, s)) => s,
        Err(e) => {
            println!("VERDICT unknown — second sample failed: {e:#}");
            return Ok(());
        }
    };
    println!(
        "SAMPLE2 size={} age={}s",
        opt_u64(second.size_bytes),
        opt_u64(second.age_secs)
    );
    if !first.tail.is_empty() {
        println!("TAIL |");
        for line in &first.tail {
            println!("  {line}");
        }
    }
    let verdict = fleetd_core::jobstatus::verdict(&row.state, row.finished_at, &first, &second);
    match &verdict {
        fleetd_core::jobstatus::Verdict::Running if second.size_bytes > first.size_bytes => {
            println!(
                "VERDICT {} — {} ({} -> {} bytes in the sample window)",
                verdict.word(),
                verdict.reason(),
                opt_u64(first.size_bytes),
                opt_u64(second.size_bytes)
            );
        }
        _ => println!("VERDICT {} — {}", verdict.word(), verdict.reason()),
    }
    Ok(())
}

/// `Some(n)` printed as the number, None as `-` (a sample word that never
/// reads as zero when it is really "unreadable").
fn opt_u64(v: Option<u64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "-".into())
}

/// `FleetConfig::load_with_source` plus one stderr line naming the file
/// that was read, so the effective config is visible on every host face
/// (stdout stays clean for pasting). A legacy `~/.hermes` file also gets a
/// move hint — nothing is migrated behind the user's back.
fn load_config_reporting(path: Option<PathBuf>) -> Result<FleetConfig> {
    let (cfg, used) = FleetConfig::load_with_source(path)?;
    if fleetd_core::paths::is_legacy(&used) {
        let new = fleetd_core::paths::new_config_path();
        eprintln!(
            "[config] {} (legacy location; move it to {})",
            used.display(),
            new.display()
        );
    } else {
        eprintln!("[config] {}", used.display());
    }
    Ok(cfg)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Render one queue row for `fleetd queue get <id>` (QUEUE-GET-001).
///
/// The queue had a read face only in bulk (`list`), so an operator looking at
/// a single id had to grep `task_file` paths blind — no way to see who holds
/// the job, when it last heart-beated, or where its evidence landed. This is
/// the per-id read. `brief_only` prints the task body alone, for piping
/// (`get <id> --brief > task.md`).
fn queue_get_render(row: &store::queue::QueueRow, brief_only: bool) -> String {
    if brief_only {
        // The inline brief is the body of truth; task_file is only a
        // source note (the pre-v7 fallback path).
        return store::queue::task_body(row);
    }
    let fmt = |t: Option<i64>| -> String {
        t.map(|s| {
            chrono::DateTime::from_timestamp(s, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| s.to_string())
        })
        .unwrap_or_else(|| "-".to_string())
    };
    let mut out = String::new();
    out.push_str(&format!("id           {}\n", row.id));
    out.push_str(&format!("repo         {}\n", row.repo));
    out.push_str(&format!(
        "source       {}{}\n",
        row.source,
        row.kind.as_deref().map(|k| format!(":{k}")).unwrap_or_default()
    ));
    out.push_str(&format!("status       {}\n", row.status));
    out.push_str(&format!("priority     {}\n", row.priority));
    out.push_str(&format!("attempt      {}\n", row.attempt));
    out.push_str(&format!("preemptible  {}\n", row.preemptible));
    out.push_str(&format!("requires     {}\n", row.requires));
    if let Some(k) = row.dedup_key.as_deref().filter(|k| !k.is_empty()) {
        out.push_str(&format!("dedup_key     {k}\n"));
    }
    out.push_str(&format!("created_at   {}\n", fmt(Some(row.created_at))));
    out.push_str(&format!(
        "claimed_by   {}\n",
        row.claimed_by.as_deref().unwrap_or("-")
    ));
    out.push_str(&format!("claimed_at   {}\n", fmt(row.claimed_at)));
    out.push_str(&format!("heartbeat_at {}\n", fmt(row.heartbeat_at)));
    out.push_str(&format!("completed_at {}\n", fmt(row.completed_at)));
    out.push_str(&format!(
        "evidence     {}\n",
        row.evidence_path.as_deref().unwrap_or("-")
    ));
    if let Some(n) = row.note.as_deref().filter(|n| !n.is_empty()) {
        out.push_str(&format!("note         {n}\n"));
    }
    out.push_str(&format!("task_file    {}\n", row.task_file));
    out.push_str("--- task body ---\n");
    out.push_str(&store::queue::task_body(row));
    out
}

/// Detect OS of a host without config: probe via ssh (uname or ver).
fn detect_os(h: &Host) -> Result<String> {
    if h.ssh == "local" {
        if cfg!(target_os = "windows") {
            return Ok("windows".into());
        }
        return Ok("linux".into());
    }
    let out = Command::new("ssh")
        .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &h.ssh])
        .arg("uname -s 2>/dev/null || echo Windows_NT")
        .output()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let s = s.trim();
    if s.contains("Windows") || s.contains("MINGW") || s.contains("MSYS") {
        Ok("windows".into())
    } else if s.contains("Darwin") {
        Ok("macos".into())
    } else {
        Ok("linux".into())
    }
}

/// Show fleet status: per host running/max, and the pick result. The LOAD
/// column shows the LOADGUARD-001 gate word (numeric load lives in
/// `fleetd load`).
/// Start the flagship-side iroh accept face (IROH-001 hb, IROH-002 exec,
/// IROH-007 pinned trust). The endpoint and its accept loop live on a
/// dedicated thread with its own tokio runtime. Trust is pinned first:
/// fleet.toml `[[hosts]] iroh_id` ∪ `FLEETD_IROH_TRUST` are written into the
/// ledger, and only a heartbeat whose (host, EndpointId) matches a pin
/// exactly refreshes it and has its event body ingested (same ingest as the
/// HTTP fallback — one ledger path, two transports). Any other claim is
/// recorded as `iroh.unknown_peer_claim` and dropped: before IROH-007 a
/// stranger's heartbeat both mapped its chosen name to its own key and fed
/// the events stream. Exec requests from pinned peers run locally through
/// the default policy. Exporting the endpoint handle for `close()` is
/// deferred to serve shutdown (the process owns the thread's lifetime).
fn start_iroh_face(cfg: Option<&FleetConfig>) {
    let secret = match scheduler::iroh_face::load_or_create_secret(
        &scheduler::iroh_face::secret_file_path(),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fleetd iroh face disabled (secret load failed): {e:#}");
            return;
        }
    };
    // Pin sources → ledger (idempotent; a re-pin replaces the id).
    let mut pins = scheduler::iroh_face::pins_from_env();
    if let Some(cfg) = cfg {
        pins.extend(scheduler::iroh_face::config_pins(cfg));
    }
    match store::ledger::open() {
        Ok(c) => match scheduler::iroh_face::apply_pins(&c, &pins) {
            Ok(n) => eprintln!("fleetd iroh face: {n} pinned peer(s) from config/env"),
            Err(e) => eprintln!("fleetd iroh face: pin apply failed: {e:#}"),
        },
        Err(e) => eprintln!("fleetd iroh face: ledger open for pins failed: {e:#}"),
    }
    let on_hb = std::sync::Arc::new(
        move |env: fleetd_core::iroh_proto::HbEnvelope, remote: iroh::EndpointId| {
            let now = store::loadsample::now_secs();
            let c = match store::ledger::open() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("fleetd iroh hb: ledger open failed: {e:#}");
                    return;
                }
            };
            // Only an exact pin match (name AND key) refreshes and is heard.
            // Everything else is noted and dropped — never registered.
            let Some(prev_seen) =
                store::iroh::endpoint_mark_seen(&c, &env.host, &remote.to_string(), now)
                    .unwrap_or(None)
            else {
                let note = format!("host={:?} endpoint={remote}", env.host);
                // A periodic beat from a misconfigured ship would write one
                // claim row per beat: the same claim is noted once a window.
                let window_start = now - scheduler::iroh_face::AGENT_SEEN_WINDOW_SECS;
                let fresh = !env.liveness
                    || !store::iroh::claim_noted_within(&c, &note, window_start).unwrap_or(false);
                if fresh {
                    let _ = store::ledger::record_event(
                        &c,
                        &scheduler::loadwatch::ledger_self_name(),
                        "iroh.unknown_peer_claim",
                        None,
                        Some(&note),
                    );
                }
                eprintln!(
                    "fleetd iroh hb: {remote} claims {:?}, no pin matches — dropped",
                    env.host
                );
                return;
            };
            // Negotiation (VERSION-NEGOT-001): compare the ship's reported
            // window against ours. Below our minimum the ship is marked
            // incompatible — the health faces show it, nothing is kicked;
            // back in the window it lifts its own mark. Only the transition
            // is an events row (a periodic beat would repeat it forever).
            let negotiation = fleetd_core::iroh_proto::negotiate(
                (
                    fleetd_core::iroh_proto::PROTOCOL,
                    fleetd_core::iroh_proto::MIN_PROTOCOL,
                ),
                (env.protocol, env.min_protocol),
            );
            let was_marked = store::iroh::incompatible_list(&c)
                .map(|marks| marks.iter().any(|m| m.host == env.host))
                .unwrap_or(false);
            match negotiation {
                fleetd_core::iroh_proto::Negotiation::Compatible => {
                    if was_marked {
                        let _ = store::iroh::incompatible_clear(&c, &env.host);
                        let _ = store::ledger::record_event(
                            &c,
                            &scheduler::loadwatch::ledger_self_name(),
                            "iroh.compatible",
                            None,
                            Some(&format!(
                                "host={:?} protocol {} back in window",
                                env.host, env.protocol
                            )),
                        );
                    }
                }
                fleetd_core::iroh_proto::Negotiation::PeerBehind { peer, min } => {
                    let _ = store::iroh::incompatible_mark(
                        &c,
                        &env.host,
                        env.protocol,
                        env.min_protocol,
                        now,
                    );
                    if !was_marked {
                        let _ = store::ledger::record_event(
                            &c,
                            &scheduler::loadwatch::ledger_self_name(),
                            "iroh.incompatible",
                            None,
                            Some(&format!("host={:?} protocol {peer} < min {min} (upgrade ship)", env.host)),
                        );
                    }
                }
                fleetd_core::iroh_proto::Negotiation::WeBehind { ours, peer_min } => {
                    let _ = store::iroh::incompatible_mark(
                        &c,
                        &env.host,
                        env.protocol,
                        env.min_protocol,
                        now,
                    );
                    if !was_marked {
                        let _ = store::ledger::record_event(
                            &c,
                            &scheduler::loadwatch::ledger_self_name(),
                            "iroh.incompatible",
                            None,
                            Some(&format!(
                                "host={:?} demands min {peer_min} > flagship {ours} (upgrade flagship)",
                                env.host
                            )),
                        );
                    }
                }
            }
            if env.liveness {
                // Liveness beat (IROH-HB-PERIODIC): the stamp is the whole
                // message — no events row. One line when the host comes back
                // from unseen, silence for a steady beat.
                if prev_seen < now - scheduler::iroh_face::AGENT_SEEN_WINDOW_SECS {
                    eprintln!("fleetd iroh hb: {} liveness seen ({remote})", env.host);
                }
                return;
            }
            let body = match serde_json::to_string(&env.event) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("fleetd iroh hb: event encode failed: {e:#}");
                    return;
                }
            };
            match events::ingest_and_dispatch(&body, false) {
                Ok((verdict, _)) => eprintln!("fleetd iroh hb: {} -> {verdict}", env.host),
                Err(e) => eprintln!("fleetd iroh hb: ingest failed: {e:#}"),
            }
        },
    );
    // Exec policy for fleetd/exec/1 connections: known-peer gate + local
    // run + audit (IROH-002). Serve is the only caller enabling it; the
    // hb-only spawn_accept_face refuses every exec.
    //
    // GATEWAY-FORWARD-001: the forward face rides the same endpoint (ALPN
    // fleetd/gateway/1): pinned peers forward raw bytes to the upstream
    // gateway, `gw.max_conns` streams at a time.
    let gateway = match scheduler::gateway::GatewayCfg::from_env() {
        Ok(gw) => {
            eprintln!(
                "fleetd gateway: forward face upstream {} cap {} stream(s)",
                gw.upstream, gw.max_conns
            );
            Some(std::sync::Arc::new(scheduler::gateway::GatewayAccept {
                gate: scheduler::gateway::Gate::new(gw.max_conns),
                upstream: gw.upstream,
                peers: std::sync::Arc::new(scheduler::gateway::PeerGate::new(
                    pins.iter().map(|(_, id)| *id),
                    Some(std::sync::Arc::new(store::ledger::open)),
                )),
            }))
        }
        Err(e) => {
            eprintln!("fleetd gateway: forward face disabled, {e}");
            None
        }
    };
    let face = scheduler::iroh_face::spawn_accept_face_full(
        secret,
        on_hb,
        scheduler::iroh_face::default_exec_handler(),
        gateway,
    );
    match face
        .endpoint
        .recv_timeout(std::time::Duration::from_secs(10))
    {
        Ok(Ok(ep)) => {
            // Bound sockets in the log: without a relay or lookup service a
            // dialer needs an operator-supplied --addr hint (PoC CLI face).
            eprintln!(
                "fleetd iroh face: listening as {} bound={:?}",
                ep.id(),
                ep.bound_sockets()
            );
        }
        Ok(Err(e)) => eprintln!("fleetd iroh face: bind failed: {e:#}"),
        Err(e) => eprintln!("fleetd iroh face: thread did not start: {e}"),
    }
    // The handle is intentionally dropped: the thread lives as long as
    // serve does. `Endpoint` clones inside it keep the face alive.
    drop(face.join);
}

/// Host config is only required by commands that dispatch across hosts or
/// show the per-host route. Ship-local commands (event/mcp/init/job/fleet)
/// must work without it — a remote ship has no fleet config (~/.fleetd/fleet.toml) and
/// still must come up. Same for every `iroh` face except `status` (id /
/// peers / hb-send / exec / trust are ledger-only): the second word decides.
/// Kept pure so the table is unit-tested, not learned from a live run.
fn cmd_needs_hosts(sub: Option<&str>, sub2: Option<&str>) -> bool {
    matches!(
        sub,
        Some("status")
            | Some("hosts")
            | Some("machines")
            | Some("cleanup")
            | Some("dispatch-file")
            | None
    ) || (sub == Some("iroh") && sub2 == Some("status"))
}

/// `fleetd iroh trust` arguments (IROH-007): pin a name to a key, or
/// withdraw the pin. Parsing is kept apart from the ledger write so the
/// argv shapes are unit-tested — the first live run shipped an off-by-one
/// that read the id from the wrong index and every pin fell to usage.
#[derive(Debug, PartialEq)]
enum TrustCmd {
    Pin(String, iroh::EndpointId),
    Unpin(String),
}

/// `rest` is everything after the `trust` word.
fn parse_trust_args(rest: &[String]) -> Result<TrustCmd> {
    match rest.first().map(String::as_str) {
        Some("--unpin") => {
            let host = rest
                .get(1)
                .context("usage: fleetd iroh trust --unpin <host>")?;
            Ok(TrustCmd::Unpin(host.clone()))
        }
        Some(host) => {
            let id: iroh::EndpointId = rest
                .get(1)
                .context("usage: fleetd iroh trust <host> <endpoint-id>")?
                .parse()
                .context("invalid endpoint id")?;
            Ok(TrustCmd::Pin(host.to_string(), id))
        }
        None => anyhow::bail!(
            "usage: fleetd iroh trust <host> <endpoint-id> | fleetd iroh trust --unpin <host>"
        ),
    }
}

/// `fleetd iroh …` — identity, peer map, heartbeat PoC dialer, exec dialer
/// (IROH-002), route view (IROH-001). Every command works without
/// fleet.toml; the peer/route faces use the ledger when present.
fn iroh_cli(args: &[String], cfg: Option<&FleetConfig>) -> Result<()> {
    use fleetd_core::iroh_proto::HbEnvelope;
    let sub = args.get(2).map(String::as_str).unwrap_or("id");
    let flag = |name: &str| -> Option<&str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    match sub {
        "id" => {
            let secret = scheduler::iroh_face::load_or_create_secret(
                &scheduler::iroh_face::secret_file_path(),
            )?;
            println!("{}", secret.public());
        }
        "peers" => {
            let c = ledger::open()?;
            println!(
                "{:16} {:8} {:66} {}",
                "HOST", "PINNED", "ENDPOINT", "LAST_SEEN"
            );
            for (host, id, seen, pinned) in store::iroh::endpoint_list(&c)? {
                println!(
                    "{host:<16} {:8} {id}  last_seen={seen}",
                    if pinned { "yes" } else { "no" }
                );
            }
        }
        // IROH-007: pinning is the only way a peer becomes trusted (the
        // same write the serve start applies from config/env). `--unpin`
        // withdraws the trust; the row stays as history.
        "trust" => {
            let c = ledger::open()?;
            match parse_trust_args(&args[3..])? {
                TrustCmd::Unpin(host) => {
                    if store::iroh::endpoint_unpin(&c, &host)? {
                        println!("unpinned {host}");
                    } else {
                        println!("{host} was not pinned");
                    }
                }
                TrustCmd::Pin(host, id) => {
                    let n = scheduler::iroh_face::apply_pins(&c, &[(host.clone(), id)])?;
                    println!("pinned {host} -> {id} ({n} name)");
                }
            }
        }
        "hb-send" => {
            let target: iroh::EndpointId = args
                .get(3)
                .context("usage: fleetd iroh hb-send <endpoint-id> [--addr ip:port]")?
                .parse()
                .context("invalid endpoint id")?;
            let hint: Option<std::net::SocketAddr> = match flag("--addr") {
                Some(a) => Some(a.parse().context("invalid --addr (want ip:port)")?),
                None => None,
            };
            let host = flag("--host")
                .map(str::to_string)
                .unwrap_or_else(|| scheduler::loadwatch::ledger_self_name());
            let secret = scheduler::iroh_face::load_or_create_secret(
                &scheduler::iroh_face::secret_file_path(),
            )?;
            let env = HbEnvelope {
                host,
                event: fleetd_core::verdict::SeatEvent {
                    seat: "fleetd".into(),
                    head: None,
                    open: Some(1),
                    blocked: None,
                    dirty: None,
                    kind: "heartbeat".into(),
                    attempt: None,
                },
                liveness: false,
                protocol: fleetd_core::iroh_proto::PROTOCOL,
                min_protocol: fleetd_core::iroh_proto::MIN_PROTOCOL,
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let round = rt.block_on(async {
                let ep = scheduler::iroh_face::build_endpoint(&secret).await?;
                println!("dialer id={}", ep.id());
                println!("dialer addr={:?}", ep.bound_sockets());
                let conn = ep
                    .connect(
                        scheduler::iroh_face::dial_addr(target, hint),
                        fleetd_core::iroh_proto::ALPN_HB,
                    )
                    .await?;
                scheduler::iroh_face::hb_roundtrip_full(&conn, &env).await
            })?;
            match round.echo {
                // The echo proves the channel (byte-exact roundtrip), not
                // trust: the receiver ingests only when the sender's key is
                // pinned under the claimed name (IROH-007). Its verdict is
                // in its journal and `fleetd iroh peers`, never in the echo.
                scheduler::iroh_face::EchoOutcome::Matched => {
                    println!("echo: byte-exact roundtrip ({} -> {target})", env.host);
                    println!("echo: trust verdict is the receiver's — check its journal or `fleetd iroh peers`");
                }
                scheduler::iroh_face::EchoOutcome::Mismatch => {
                    anyhow::bail!("echo mismatch: hb channel is up but bytes differ")
                }
            }
            // VERSION-NEGOT-001: say what the two ends agreed on.
            match round.hello {
                None => println!("negotiation: peer sent no version window (pre-negotiation build)"),
                Some(h) => {
                    println!(
                        "negotiation: peer protocol {} min {} | ours {} min {}",
                        h.protocol,
                        h.min_protocol,
                        fleetd_core::iroh_proto::PROTOCOL,
                        fleetd_core::iroh_proto::MIN_PROTOCOL,
                    );
                    match fleetd_core::iroh_proto::negotiate(
                        (
                            fleetd_core::iroh_proto::PROTOCOL,
                            fleetd_core::iroh_proto::MIN_PROTOCOL,
                        ),
                        (h.protocol, h.min_protocol),
                    ) {
                        fleetd_core::iroh_proto::Negotiation::Compatible => {
                            println!("negotiation: compatible");
                        }
                        fleetd_core::iroh_proto::Negotiation::PeerBehind { peer, min } => {
                            println!("negotiation: peer behind (protocol {peer} < min {min}, upgrade peer)");
                        }
                        fleetd_core::iroh_proto::Negotiation::WeBehind { ours, peer_min } => {
                            println!("negotiation: we are behind (speak {ours}, peer wants >= {peer_min}, upgrade here)");
                        }
                    }
                }
            }
        }
        "exec" => {
            use fleetd_core::iroh_proto::{ExecRequest, ExecResult};
            let usage = "usage: fleetd iroh exec <endpoint-id|host|--local> <cmd> \
                          [--addr ip:port] [--timeout-ms N] [--workdir dir] [--json]";
            let target = args.get(3).with_context(|| usage.to_string())?;
            let cmd = args.get(4).with_context(|| usage.to_string())?;
            if cmd.starts_with("--") {
                anyhow::bail!("missing <cmd>\n{usage}");
            }
            let timeout_ms = match flag("--timeout-ms") {
                Some(v) => Some(
                    v.parse::<u64>()
                        .context("invalid --timeout-ms (want integer)")?,
                ),
                None => None,
            };
            let req = ExecRequest {
                cmd: cmd.clone(),
                timeout_ms,
                workdir: flag("--workdir").map(str::to_string),
            };
            let json_out = args.iter().any(|a| a == "--json");
            let secret = scheduler::iroh_face::load_or_create_secret(
                &scheduler::iroh_face::secret_file_path(),
            )?;
            let self_id = secret.public();
            // route::resolve → Local: the target is this very endpoint (or
            // the operator said --local). No connection is built; the run
            // and audit faces are the same as for a remote exec. `local`
            // and our own host name never go through the ledger: a peer's
            // heartbeat claim can park a remote EndpointId under them.
            let self_host = scheduler::iroh_face::self_host();
            let (id, via) = if target == "--local" || target == "local" || target == &self_host {
                (self_id, "local")
            } else {
                let id: iroh::EndpointId = match target.parse() {
                    Ok(id) => id,
                    Err(_) => {
                        // Not an id: a fleet host name, through the ledger.
                        let c = ledger::open().context("ledger required to resolve a host name")?;
                        let id = store::iroh::endpoint_get(&c, target)?.with_context(|| {
                            format!(
                                "unknown host {target:?}: no pinned EndpointId (fleetd iroh trust first)"
                            )
                        })?;
                        id.parse().context("ledger holds a malformed endpoint id")?
                    }
                };
                if id == self_id {
                    (id, "local")
                } else {
                    (id, "direct")
                }
            };
            let res: ExecResult = if via == "local" {
                scheduler::iroh_face::exec_local(&req)
            } else {
                let hint: Option<std::net::SocketAddr> = match flag("--addr") {
                    Some(a) => Some(a.parse().context("invalid --addr (want ip:port)")?),
                    None => None,
                };
                // Dial is bounded: a peer that never answers comes back as
                // "unreachable", not a hung CLI, and never as success.
                scheduler::iroh_face::exec_remote(&secret, id, hint, &req)
                    .map_err(|e| anyhow::anyhow!("unreachable: {id}: {e:#}"))?
            };
            if json_out {
                // Decoded text for scripts; stdout_b64/stderr_b64 carry the
                // exact bytes (IROH-006), so a redirect through `base64 -d`
                // reproduces a remote file bit for bit.
                let v = serde_json::json!({
                    "exit": res.exit,
                    "stdout": res.stdout(),
                    "stderr": res.stderr(),
                    "stdout_b64": res.stdout_b64,
                    "stderr_b64": res.stderr_b64,
                    "elapsed_ms": res.elapsed_ms,
                    "truncated": res.truncated,
                    "error": res.error,
                    "via": via,
                    "endpoint": id.to_string(),
                });
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                use std::io::Write;
                // The status line is metadata: it goes to stderr so that
                // `> file` captures the target's stdout byte for byte
                // (raw, not the cleaned text — a binary must not be
                // rewritten on its way through).
                eprintln!(
                    "exit={} elapsed_ms={} via={via} truncated={}",
                    res.exit, res.elapsed_ms, res.truncated
                );
                let mut out = std::io::stdout().lock();
                let mut err = std::io::stderr().lock();
                out.write_all(&res.stdout_bytes()).context("write stdout")?;
                out.flush().ok();
                err.write_all(&res.stderr_bytes()).context("write stderr")?;
                if let Some(e) = &res.error {
                    eprintln!("error: {e}");
                }
            }
            // The remote exit code is the CLI's: a failed or refused exec
            // must not look like success to a script.
            if res.exit != 0 {
                std::process::exit(res.exit);
            }
        }
        "status" => {
            let cfg = cfg.context("config required for route status")?;
            let c = ledger::open()?;
            let self_host = scheduler::iroh_face::self_host();
            println!("{:16} {:8} {:8}", "HOST", "ENDPOINT", "VIA");
            for h in &cfg.hosts {
                let id = store::iroh::endpoint_get(&c, &h.name).unwrap_or(None);
                println!(
                    "{:16} {:8} {:8}",
                    h.name,
                    id.as_deref().unwrap_or("-"),
                    scheduler::route_state::via_for(&c, &h.name, &self_host, cfg),
                );
            }
        }
        other => {
            anyhow::bail!("unknown iroh subcommand `{other}` (id|peers|hb-send|exec|trust|status)")
        }
    }
    Ok(())
}

fn status(cfg: &FleetConfig) -> Result<()> {
    let mut running = Vec::new();
    let gate_conn = ledger::open().ok();
    let gate_word = |name: &str| -> String {
        gate_conn
            .as_ref()
            .and_then(|c| store::loadsample::latest(c, name).ok())
            .flatten()
            .map(|(_, g)| g.as_str().to_uppercase())
            .unwrap_or_else(|| "-".into())
    };
    // SEATS section (SEAT-HOST-SPLIT-001): real seats only — tmux sessions,
    // containers, processes that run agents. Machine rows cannot appear
    // here: migration v17 removed them and `seat register` validates the
    // executor, so a machine name in this table is a bug, not a feature.
    if let Some(c) = gate_conn.as_ref() {
        let seats = ledger::presence_rows(c, "").unwrap_or_default();
        println!("SEATS");
        if seats.is_empty() {
            println!("  (no seats registered — fleetd seat bootstrap <name>)");
        }
        for s in &seats {
            println!(
                "  {:<14} {:<10} open:{:<4} blocked:{:<4}",
                s.seat, s.state, s.open, s.blocked
            );
        }
        println!();
    }
    println!("HOSTS");
    println!(
        "{:12} {:>8} {:>8} {:>8} {:>8}",
        "HOST", "RUNNING", "MAX", "GATE", "VIA"
    );
    for h in &cfg.hosts {
        // IROH-001: transport decision shown alongside the load columns;
        // `local` for this machine, direct/relay/down for the rest.
        let self_host = scheduler::iroh_face::self_host();
        let via = gate_conn
            .as_ref()
            .map(|c| scheduler::route_state::via_for(c, &h.name, &self_host, cfg))
            .unwrap_or_else(|| "down".into());
        match count_claude(h) {
            Ok(n) => {
                running.push((h.name.clone(), n));
                println!(
                    "{:12} {:>8} {:>8} {:>8} {:>8}",
                    h.name,
                    n,
                    h.max_concurrent,
                    gate_word(&h.name),
                    via
                );
            }
            Err(_) => {
                println!(
                    "{:12} {:>8} {:>8} {:>8} {:>8}",
                    h.name, "-", h.max_concurrent, "UNREACHABLE", via
                );
            }
        }
    }
    if let Some(p) = cfg.pick(&running) {
        println!("\nLEAST LOADED -> {}", p.name);
    } else {
        println!("\nALL HOSTS AT CAPACITY (or none reachable)");
    }
    // VAULT-004: the LLM gateway stack's live health (litellm and the
    // gateway class of tools), one row per registered service. DOWN rows
    // are the red face; the svc-watch round (infra-check's 5m job) records
    // the gateway_down/gateway_up events behind them.
    println!("\nGATEWAY");
    for svc in scheduler::svcwatch::REGISTERED_SERVICES {
        let word = if scheduler::svcwatch::probe_service(svc) {
            "UP"
        } else {
            "DOWN"
        };
        println!("  {:<14} {:<8}", svc.name, word);
    }
    Ok(())
}

/// Show hosts with their detected OS / workdir / scratch / cleanup.
fn hosts(cfg: &FleetConfig) -> Result<()> {
    println!(
        "{:12} {:8} {:28} {:24} {:>6}",
        "HOST", "OS", "WORKDIR", "SCRATCH", "CLEAN_H"
    );
    for h in &cfg.hosts {
        let os = detect_os(h).unwrap_or_else(|_| h.os.clone());
        println!(
            "{:12} {:8} {:28} {:24} {:>6}",
            h.name,
            os,
            h.workdir_or_home(),
            h.scratch_dir(),
            h.cleanup_hours
        );
    }
    Ok(())
}

/// `fleetd machines`: the machine plane view (FLEETD-SCHED-MACHINE-001).
/// Live face first — GET /v1/machines over the flagship socket returns the
/// running pool's caps / load / mailbox depth. Without a flagship the
/// static config view prints the derived workers. The old `procs` live
/// process probe is gone (BOARD-R2): it measured a different unit than
/// `running` and the two never agreed — running is the one truth now.
fn machines(cfg: &FleetConfig) -> Result<()> {
    println!(
        "{:<14} {:<11} {:<8} {:<20} {:>4} {:>7} {}",
        "MACHINE", "CHANNEL", "OS", "EXECUTORS", "SLOT", "RUN/Q", "TAGS"
    );
    let live = scheduler::events::fetch_machines_via_socket().unwrap_or_default();
    if !live.is_empty() {
        for m in &live {
            println!(
                "{:<14} {:<11} {:<8} {:<20} {:>4} {:>7} {}  [live]",
                m.id,
                m.channel,
                m.os,
                m.executors.join(","),
                m.slots,
                format!("{}/{}", m.running, m.queued),
                m.tags.join(",")
            );
        }
        return Ok(());
    }
    // Static view: config workers (declared or derived from hosts).
    // Mailbox depth is runtime-only — a "-" marks it as not observable
    // without the flagship pool.
    for w in cfg.workers() {
        println!(
            "{:<14} {:<11} {:<8} {:<20} {:>4} {:>7} {}  [static]",
            w.name,
            w.channel,
            w.os,
            w.executors
                .iter()
                .map(|e| e.kind.clone())
                .collect::<Vec<_>>()
                .join(","),
            w.max_concurrent(),
            "-/-".to_string(),
            w.tags.join(",")
        );
    }
    Ok(())
}

/// Delete scratch entries older than cleanup_hours on each host.
fn cleanup(cfg: &FleetConfig) -> Result<()> {
    for h in &cfg.hosts {
        if h.cleanup_hours == 0 {
            continue;
        }
        let scratch = h.scratch_dir();
        if h.ssh == "local" {
            let _ = cleanup_local(&scratch, h.cleanup_hours);
            println!("{}: cleaned {}", h.name, scratch);
        } else {
            // remote: find old files and remove; best-effort via ssh
            let cmd = if h.os == "windows" {
                format!(
                    "powershell -NoProfile -Command \"Get-ChildItem '{}' -Recurse -File -ErrorAction SilentlyContinue | Where-Object {{ $_.LastWriteTime -lt (Get-Date).AddHours(-{}) }} | Remove-Item -Force -ErrorAction SilentlyContinue\"",
                    scratch, h.cleanup_hours
                )
            } else {
                format!(
                    "find '{}' -type f -mmin +{} -delete 2>/dev/null || true",
                    scratch,
                    h.cleanup_hours * 60
                )
            };
            let _ = Command::new("ssh")
                .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &h.ssh])
                .arg(&cmd)
                .status();
            println!("{}: cleaned {} (>{}h)", h.name, scratch, h.cleanup_hours);
        }
    }
    Ok(())
}

fn cleanup_local(scratch: &str, hours: u64) -> Result<()> {
    let dir = Path::new(scratch);
    if !dir.is_dir() {
        return Ok(());
    }
    let cutoff = now().saturating_sub(hours * 3600);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if mtime < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Pull `--callback <url>` out of an argument tail (CLI-002): returns the
/// remaining words (the task text, positional order kept) and the url.
/// A `--callback` without a url is a usage error, not a silent skip.
fn split_callback_flag(args: &[String]) -> Result<(Vec<String>, Option<String>)> {
    let mut rest = Vec::with_capacity(args.len());
    let mut callback = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--callback" {
            let url = it
                .next()
                .context("--callback needs a url: --callback http://host/path")?;
            anyhow::ensure!(callback.is_none(), "--callback given twice");
            scheduler::callback::check_url(url)?;
            callback = Some(url.clone());
        } else {
            rest.push(a.clone());
        }
    }
    Ok((rest, callback))
}

/// `fleetd cleanup targets [--apply] [--idle-hours N] [--root DIR]
/// [--min-gb F]`: the cargo `target/` dirs under the workspaces root that
/// no live process uses and that were last built before the idle window
/// (EXECUTOR-002, DESIGN §3.5: only cargo targets are candidates, active
/// workspaces are never touched, every decision is in the report). Dry run
/// unless `--apply`. The flagship checkout and the checkout this binary was
/// built from are never touched — their `target/release` is a serve binary.
fn cleanup_targets(args: &[String]) -> Result<()> {
    let flag = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let root = match flag("--root") {
        Some(r) => PathBuf::from(r),
        None => dirs::home_dir().context("home dir")?.join("workspaces"),
    };
    let mut opts = fleetd_core::targets::Opts::new(root);
    if let Some(h) = flag("--idle-hours") {
        opts.idle =
            std::time::Duration::from_secs(h.parse::<u64>().context("--idle-hours")? * 3600);
    }
    if let Some(g) = flag("--min-gb") {
        opts.min_bytes = (g.parse::<f64>().context("--min-gb")? * 1024.0 * 1024.0 * 1024.0) as u64;
    }
    opts.never = vec![
        scheduler::selfupdate::local_repo(),
        PathBuf::from(scheduler::selfupdate::LOCAL_REPO),
    ];
    let report = fleetd_core::targets::scan(&opts)?;
    print!("{}", fleetd_core::targets::format_report(&report));
    if !args.iter().any(|a| a == "--apply") {
        println!("dry run; --apply deletes the DELETE lines");
        return Ok(());
    }
    let (freed, failed) = fleetd_core::targets::apply(&report);
    println!("freed {:.1} GiB", freed as f64 / (1024.0 * 1024.0 * 1024.0));
    for (p, e) in &failed {
        eprintln!("could not remove {}: {e}", p.display());
    }
    // One ledger line per run, so the freed bytes can be reconciled.
    if let Ok(c) = store::ledger::open() {
        let _ = store::ledger::record_event(
            &c,
            &scheduler::loadwatch::ledger_self_name(),
            "cleanup.targets",
            None,
            Some(&format!("freed_bytes={freed} failed={}", failed.len())),
        );
    }
    if !failed.is_empty() {
        anyhow::bail!("{} target dir(s) could not be removed", failed.len());
    }
    Ok(())
}

/// Dispatch one task file to the least-loaded host, record in ledger.
/// `extra_gated` carries LOADGUARD-001 hosts (paused/frozen water levels)
/// to gate out on top of the disabled-seat list.
fn validate_dispatch_payload(payload_text: &str, repo: &str) -> Result<()> {
    let _payload = fleetd_core::job::JobPayload::from_task_text(payload_text, Some(repo))
        .map_err(|why| anyhow::anyhow!("dispatch refused (job payload invalid): {why}"))?;
    // REPO-BIND-001 (bidirectional): the injected `[fleetd-job] repo=` header
    // is the source side of the repo declaration; this parse is the verify
    // side. A book naming one repo while dispatch targets another would run
    // the seat in a foreign checkout — refuse before any seat is contacted.
    if let Some(declared) = fleetd_core::queue::parse_repo_decl(payload_text) {
        if declared != repo {
            anyhow::bail!(
                "dispatch refused (repo mismatch): task book declares repo='{declared}', dispatch targets repo='{repo}'"
            );
        }
    }
    Ok(())
}

/// BOARD-R4: same-repo double-run guard (seep=rillane field evidence — two
/// orders to one repo ran over each other). One open `tasks` row is one
/// in-flight job; a dispatch to a repo that already has one refuses with
/// the flying id, `force` (--force) is the operator's pass-through. Runs
/// before any host contact, so a refusal costs nothing.
fn refuse_if_flying(c: &Connection, repo: &str, force: bool) -> Result<()> {
    if force {
        return Ok(());
    }
    if let Some((flying, _)) = store::ledger::active_task_for_repo(c, repo)? {
        anyhow::bail!(
            "已有在飞 {flying} — repo '{repo}' has an open dispatch; \
             it closes via the job-done callback or the quiet-log reaper \
             (fleetd job backfill sweeps now), --force dispatches anyway"
        );
    }
    Ok(())
}

fn dispatch(
    cfg: &FleetConfig,
    task_file: &str,
    repo: &str,
    extra_gated: &[String],
    host_caps: &std::collections::HashMap<String, Vec<String>>,
    force: bool,
) -> Result<()> {
    let payload_text = std::fs::read_to_string(task_file)
        .with_context(|| format!("read task file {task_file}"))?;
    validate_dispatch_payload(&payload_text, repo)?;
    refuse_if_flying(&ledger::open()?, repo, force)?;
    // Gate check: a disabled seat must never receive dispatches (2026-11-26
    // falcon incident). The gate lives in the ledger keyed by seat name;
    // host name and seat name are the same identifier in this deployment.
    let gate = ledger::open()?;
    let mut gated: Vec<String> = cfg
        .hosts
        .iter()
        .filter(|h| ledger::is_disabled(&gate, &h.name).unwrap_or(false))
        .map(|h| h.name.clone())
        .collect();
    for g in extra_gated {
        if !gated.contains(g) {
            gated.push(g.clone());
        }
    }
    // Pure control plane (CLI-002): with `serve --no-agent` /
    // FLEETD_NO_AGENT / `[flagship] agent_enabled=false` this box only
    // schedules, so its own [[hosts]] entry never receives the task.
    let agent_enabled = fleetd_core::config::agent_enabled();
    let self_host = scheduler::iroh_face::self_host();
    for h in fleetd_core::config::hosts_skipped_without_agent(cfg, agent_enabled, &self_host) {
        if !gated.contains(&h) {
            gated.push(h);
        }
    }
    if !gated.is_empty() {
        println!("DISPATCH gate: skipping gated seats: {}", gated.join(", "));
    }
    if !agent_enabled {
        println!(
            "DISPATCH: agent disabled on this flagship (pure control plane); local host skipped"
        );
    }
    // Machine-plane route (FLEETD-SCHED-MACHINE-001): pick + launch move
    // through the pool mailbox (caps filter -> least load -> submit, a
    // HeadlessExecutor slot consumer performs the launch). The CLI face
    // never regresses: a machine-plane failure falls through to the legacy
    // pick+launch path — unless tagged NoRelaunch (DISPATCH-FALLBACK-001:
    // an attempt that may already have started never launches twice).
    // DISPATCH-FALLBACK-001: the task's required tags are parsed once and
    // handed to both routes, so the legacy fallback applies the same hard
    // constraints the machine pool applies at route time.
    let required_tags = fleetd_core::queue::parse_requires(&payload_text);
    // BOARD-R3: one id for the whole arc — tasks row, machine-plane Job.id,
    // the shipped launcher's watcher and the job-done callback all speak it.
    let job_id = format!("{}-{}", now(), repo);
    let receipt = match dispatch_via_machines(cfg, task_file, repo, &gated, host_caps, &job_id) {
        Ok(receipt) => receipt,
        Err(e) => {
            // DISPATCH-FALLBACK-001: a NoRelaunch-tagged error means the
            // attempt already (or may have) started on the machine — a
            // legacy launch here would run the same task twice.
            if !legacy_fallback_allowed(&e) {
                return Err(e);
            }
            eprintln!("fleetd: machine route unavailable ({e}); legacy path");
            return dispatch_legacy(cfg, task_file, repo, &gated, host_caps, &required_tags);
        }
    };
    // Delivered: record + adopt, OUTSIDE the fallback match. A ledger
    // failure here returns straight out of dispatch() — the job stays
    // launched exactly once and no legacy re-dispatch is triggered
    // (DISPATCH-FALLBACK-001; the row shape is the one both routes share).
    let conn = dispatch_ledger_conn()?;
    let id = record_dispatch_row(&conn, &job_id, &receipt.machine_id, repo, task_file)?;
    println!("LEDGER id={} host={} state=dispatched", id, receipt.machine_id);
    // MACHINE-ACCOUNTING defect 1: this pool dies with the CLI process,
    // so the resident flagship never saw the job and /v1/machines read
    // 0 running. Hand the delivered job over the flagship socket; best
    // effort — serve down must not fail an already-delivered dispatch.
    // BOARD-R1: name the seat log the turn will write on the machine, so
    // `fleetd job status <this id>` (or a plain tail) has a place to start.
    // The machine id is a fleet.toml host name; the path follows the
    // HeadlessExecutor scratch convention (`<scratch>/fleetd-<seat>.log`).
    let log_hint = cfg
        .hosts
        .iter()
        .find(|h| h.name == receipt.machine_id)
        .map(|h| fleetd_core::jobstatus::remote_log_path(&h.scratch_dir(), repo))
        .unwrap_or_else(|| fleetd_core::jobstatus::remote_log_path("/tmp/fleetd", repo));
    match scheduler::events::adopt_via_socket(&receipt.job_id, &receipt.machine_id, repo) {
        Some(reply) => println!(
            "ADOPTED machine={} reply={reply} log={log_hint}",
            receipt.machine_id
        ),
        None => eprintln!(
            "fleetd: flagship socket unavailable; dashboard running count will not include job {}",
            receipt.job_id
        ),
    }
    Ok(())
}

/// DISPATCH-FALLBACK-001: marker on machine-route errors whose attempt
/// already (or may have) started — the delivery wait timed out with the
/// state unknown, or a post-acceptance lookup failed. `dispatch` refuses
/// the legacy fall-through for tagged errors: at most one launch per
/// attempt.
#[derive(Debug)]
struct NoRelaunch;

impl std::fmt::Display for NoRelaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the attempt may already have started on the machine")
    }
}

impl std::error::Error for NoRelaunch {}

/// May this machine-route error still fall through to the legacy path?
/// Only errors tagged NoRelaunch are refused (DISPATCH-FALLBACK-001).
fn legacy_fallback_allowed(err: &anyhow::Error) -> bool {
    err.downcast_ref::<NoRelaunch>().is_none()
}

/// The machine route's receipt: the job was accepted and delivered, so it
/// launched exactly once. The ledger row and the flagship adoption are
/// recorded by `dispatch` itself, outside the fallback match — a recording
/// failure returns straight out of dispatch() and can never re-trigger
/// dispatch_legacy (DISPATCH-FALLBACK-001).
struct MachineReceipt {
    job_id: String,
    machine_id: String,
}

/// DISPATCH-FALLBACK-001: the worker names whose Caps satisfy the task's
/// requires — the one eligibility rule the legacy fallback shares with the
/// pool route, computed from the same caps face (`worker_caps`: worker
/// tags ∪ probed caps) and the same `Caps::satisfies` the pool applies at
/// route time. Sync-safe: no mailboxes, no tokio reactor needed.
fn requires_eligible_hosts(
    cfg: &FleetConfig,
    host_caps: &std::collections::HashMap<String, Vec<String>>,
    required_tags: &[String],
) -> std::collections::HashSet<String> {
    let requires = fleetd_core::machine::Requires {
        executor: Some("claude".into()),
        tags: required_tags.to_vec(),
        ..Default::default()
    };
    fleetd_core::machine::worker_caps(cfg, host_caps)
        .into_iter()
        .filter(|(_, caps)| caps.satisfies(&requires))
        .map(|(name, _)| name)
        .collect()
}

/// Machine-plane dispatch (FLEETD-SCHED-MACHINE-001): route the task
/// through the pool mailbox and wait for the delivery receipt. The slot
/// consumer runs the same launch commands as the legacy path (moved into
/// HeadlessExecutor), so behavior is identical; only the routing surface
/// changed from "scan hosts, pick process count" to a message send.
/// Returns the receipt once the job is Delivered; the ledger row and the
/// flagship adoption are `dispatch`'s job now (DISPATCH-FALLBACK-001).
fn dispatch_via_machines(
    cfg: &FleetConfig,
    task_file: &str,
    repo: &str,
    gated: &[String],
    host_caps: &std::collections::HashMap<String, Vec<String>>,
    job_id: &str,
) -> Result<MachineReceipt> {
    let text = std::fs::read_to_string(task_file).context("read task file")?;
    // RES-CAPS-001: task-declared caps become machine-plane tag constraints
    // (Caps::satisfies requires all tags). The queue_tick gate already
    // vetted candidates against resources; this second filter keeps the
    // machine pool honest when dispatch is invoked from other faces.
    let required_tags = fleetd_core::queue::parse_requires(&text);
    // Coding standards auto-injection (2026-11-28 user directive): every dispatched
    // task carries the standards block so seat-side agents cannot claim ignorance.
    let standards = include_str!("../assets/coding-standards.md");
    let text = format!("{standards}\n---\n\n{text}");
    let rt = tokio::runtime::Runtime::new().context("tokio runtime")?;
    rt.block_on(async move {
        // Probed host caps are merged into each machine's tags so requires
        // naming a tool (cargo/go/node) routes on facts, not just static
        // fleet.toml declarations.
        let mut machines = fleetd_core::machine::build_machines_with_caps(cfg, false, host_caps);
        machines.retain(|m| !gated.iter().any(|g| g == m.id()));
        // REPO-BIND-001: a host bound to other repos never takes this job —
        // the seat would launch in <workdir>/<repo>, a checkout it does not
        // carry. Unbound hosts (empty repo=) keep taking anything.
        machines.retain(|m| {
            cfg.hosts
                .iter()
                .find(|h| h.name == m.id())
                .map(|h| h.accepts_repo(repo))
                .unwrap_or(true)
        });
        anyhow::ensure!(
            !machines.is_empty(),
            "no machine bound to repo '{repo}' — declare [[hosts]] repo = \"{repo}\" in fleet.toml (REPO-BIND-001)"
        );
        let pool = fleetd_core::machine::Pool::new(machines);
        let job = fleetd_core::machine::Job {
            // BOARD-R3: the caller's tasks-row id — the done callback closes
            // by exactly this string, so the ledger row and the adopted
            // machine-plane job are one id, not two.
            id: job_id.to_string(),
            seat: repo.to_string(),
            tag: repo.to_string(),
            text,
            task_file: task_file.to_string(),
            requires: fleetd_core::machine::Requires {
                executor: Some("claude".into()),
                tags: required_tags.clone(),
                ..Default::default()
            },
        };
        let handle = pool
            .route(job)
            .await
            .context("no machine accepted the job (all backpressured or unreachable)")?;
        // Same DISPATCH line shape as the legacy path, sourced from the
        // chosen machine's caps/load and the host's config facts.
        let machine = pool
            .machines()
            .iter()
            .find(|m| m.id() == handle.machine_id)
            // DISPATCH-FALLBACK-001: the route already accepted the job —
            // the slot consumer may launch it even though this lookup
            // failed, so the error refuses the legacy fall-through.
            .ok_or_else(|| {
                anyhow::anyhow!("chosen machine vanished").context(NoRelaunch)
            })?;
        let workdir = cfg
            .hosts
            .iter()
            .find(|h| h.name == handle.machine_id)
            .map(|h| h.workdir_or_home())
            .unwrap_or_else(|| "~".to_string());
        // FLEETD-WORKDIR-001: report the seat dir (what the executor will
        // actually cd into), not the bare workspaces root.
        let workdir = fleetd_core::workdir::seat_dir(&workdir, repo).unwrap_or(workdir);
        let load = machine.load();
        println!(
            "DISPATCH repo={} -> machine={} (running {}/{} load {:.2} os={} workdir={})",
            repo,
            handle.machine_id,
            load.running,
            load.slots,
            load.ratio(),
            machine.caps().os,
            workdir
        );
        // Wait for the mailbox receipt: Delivered = the seat accepted the
        // task (the Stop hook still feeds verdicts -> GATE-001 review).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            match pool.status(&handle.job_id).await {
                Some(fleetd_core::machine::JobState::Delivered) => break,
                Some(fleetd_core::machine::JobState::Cancelled) => {
                    anyhow::bail!("machine delivery cancelled");
                }
                Some(fleetd_core::machine::JobState::Failed(e)) => {
                    anyhow::bail!("machine launch failed: {e}");
                }
                _ => {}
            }
            if std::time::Instant::now() > deadline {
                // DISPATCH-FALLBACK-001: timeout = delivery state unknown —
                // the job may have landed right after the last poll, so the
                // error refuses the legacy fall-through.
                return Err(
                    anyhow::anyhow!("machine delivery timed out").context(NoRelaunch)
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        // The job is Delivered — it launched exactly once. Recording the
        // ledger row and adopting into the flagship happen in `dispatch`,
        // outside the fallback match (DISPATCH-FALLBACK-001).
        Ok(MachineReceipt {
            job_id: handle.job_id,
            machine_id: handle.machine_id,
        })
    })
}

/// The host's declared OS for tool faces (TOOLS-WINGET-001): fleet.toml
/// `[[hosts]] os`; an unlisted host (or a config load failure) defaults to
/// posix — the winget branch only arms for explicit windows hosts.
fn host_os(host: &str) -> String {
    FleetConfig::load(None)
        .ok()
        .and_then(|c| {
            c.hosts
                .iter()
                .find(|h| h.name == host)
                .map(|h| h.os.clone())
        })
        .unwrap_or_else(|| "linux".into())
}

/// PM-001 runner: one command on one host. Same convention as
/// mcp::tools::run_on — "local" is direct, others go over ssh (BatchMode,
/// 8s connect). Windows hosts land in cmd.exe, so commands must be
/// cmd-compatible or self-contained PowerShell (EncodedCommand payloads).
fn run_pkgmgr_cmd(host: &str, cmd: &str) -> Result<String, String> {
    let trace = std::env::var("PKGMGR_TRACE").is_ok();
    let out = if host == "local" {
        Command::new("bash").args(["-c", cmd]).output()
    } else {
        Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
            .arg(cmd)
            .output()
    }
    .map_err(|e| e.to_string())?;
    // newline separator: curl -w prints without a trailing newline, so a
    // bare concat glues the latency number onto ssh's stderr warnings
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if trace {
        eprintln!(
            "[trace] host={host} cmd={cmd} exit={} out={}",
            out.status,
            text.trim().chars().take(400).collect::<String>()
        );
    }
    if !out.status.success() {
        return Err(text.chars().rev().take(300).collect::<String>().chars().rev().collect());
    }
    Ok(text)
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n - 1).collect();
        out.push('…');
        out
    }
}

/// TOOLS-CONFIG-001: push the agent's fleet.toml config onto the host
/// right after a proven install. Section absent = silent skip (the
/// install still succeeded); the summary masks credential-looking keys
/// and never contains config values.
fn auto_configure(host: &str, os: &str, tool: tools::Tool) {
    let Ok(cfg) = FleetConfig::load(None) else {
        return;
    };
    let Some(body) = tools::config_body(&cfg, tool) else {
        return;
    };
    match tools::configure(host, tool, os, &body) {
        Ok(s) => println!("CONFIG: {s}"),
        Err(e) => eprintln!("CONFIG failed (install remains OK): {e}"),
    }
}

/// Legacy dispatch: scan hosts, pick least claude processes, launch
/// directly. Kept as the fallback so the CLI face never regresses when the
/// machine plane is unavailable (no runtime, route failure). The task's
/// requires stay a hard constraint here too — the same caps face the pool
/// route checks filters the candidates (DISPATCH-FALLBACK-001).
fn dispatch_legacy(
    cfg: &FleetConfig,
    task_file: &str,
    repo: &str,
    gated: &[String],
    host_caps: &std::collections::HashMap<String, Vec<String>>,
    required_tags: &[String],
) -> Result<()> {
    // REPO-BIND-001: refuse loudly when no host carries this repo's
    // checkout, instead of letting pick() report a misleading capacity
    // error.
    anyhow::ensure!(
        cfg.hosts.iter().any(|h| h.accepts_repo(repo)),
        "repo '{repo}' is not bound to any host — declare [[hosts]] repo = \"{repo}\" in fleet.toml (REPO-BIND-001)"
    );
    // BOARD-R3: the tasks-row id exists before the launch so the windows
    // launcher can bake it into the shipped done-watcher (the callback
    // closes by exactly this id).
    let job_id = format!("{}-{}", now(), repo);
    // DISPATCH-FALLBACK-001: the fallback keeps the machine route's hard
    // constraints — one eligibility set from the same builder (worker tags
    // ∪ probed caps) and the same Caps::satisfies the pool applies at route
    // time, so a host the pool would refuse for this task's requires is
    // never picked here either.
    let eligible = requires_eligible_hosts(cfg, host_caps, required_tags);
    let mut caps_refused: Vec<String> = Vec::new();
    let mut running = Vec::new();
    for h in &cfg.hosts {
        // skip unreachable hosts entirely; they never get picked
        // skip gated (disabled) seats too — absolute, not advisory
        if gated.iter().any(|g| g == &h.name) {
            continue;
        }
        // skip hosts bound to other repos (REPO-BIND-001)
        if !h.accepts_repo(repo) {
            continue;
        }
        // skip hosts whose caps do not cover the task's requires — the same
        // rule the machine pool applied when it refused (DISPATCH-FALLBACK-001)
        if !eligible.contains(&h.name) {
            caps_refused.push(h.name.clone());
            continue;
        }
        if let Ok(n) = count_claude(h) {
            running.push((h.name.clone(), n));
        }
    }
    let host = cfg.pick(&running).with_context(|| {
        if !caps_refused.is_empty() && running.is_empty() {
            format!(
                "no eligible host: {} refused by requires [{}] (DISPATCH-FALLBACK-001: the fallback keeps the machine route's constraints)",
                caps_refused.join(", "),
                required_tags.join(", ")
            )
        } else {
            "no host with capacity; wait for a slot or raise max_concurrent".to_string()
        }
    })?;

    let cur = running
        .iter()
        .find(|(n, _)| n == &host.name)
        .map(|(_, c)| *c)
        .unwrap_or(0);
    // FLEETD-WORKDIR-001: the seat launches in <workdir>/<seat>, never the
    // workspaces root; a non-workspaces host workdir refuses with a hint.
    let workdir = fleetd_core::workdir::seat_dir(&host.workdir_or_home(), repo)
        .context("workdir check failed")?;

    println!(
        "DISPATCH repo={} -> host={} (running {}/{} load {:.2} os={} workdir={})",
        repo,
        host.name,
        cur,
        host.max_concurrent,
        cur as f32 / host.max_concurrent as f32,
        host.os,
        workdir
    );

    let task_path = PathBuf::from(task_file);
    let scratch = host.scratch_dir();

    // Ensure scratch + workdir exist before scp (prevents "dest open" failures).
    if host.ssh == "local" {
        let _ = std::fs::create_dir_all(&scratch);
        let _ = std::fs::create_dir_all(&workdir);
    } else {
        let mkdir_cmd = if host.os == "windows" {
            format!(
                "cmd /c \"if not exist {} mkdir {} & if not exist {} mkdir {}\"",
                scratch, scratch, workdir, workdir
            )
        } else {
            format!("mkdir -p '{}' '{}'", scratch, workdir)
        };
        let _ = Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &host.ssh])
            .arg(&mkdir_cmd)
            .status();
    }

    if host.ssh == "local" {
        // Started here, in the foreground of this process (DISPATCH-SPAWN-001):
        // the agent binary is located and spawned by us — not by a
        // backgrounded sub-shell whose 127 nobody hears — and held for a
        // grace window, so a launch that failed is an error BEFORE the
        // ledger row says "dispatched".
        let log = PathBuf::from(format!("{}/fleetd-{}.log", scratch, repo));
        let text = launch::task_text(&task_path)?;
        let started = launch::start(
            "claude",
            &launch::headless_args(&text),
            Path::new(&workdir),
            &log,
            launch::DEFAULT_GRACE,
        )
        .with_context(|| format!("local launch for {repo} in {workdir}"))?;
        println!(
            "LAUNCH {} {} (log {})",
            started.binary.display(),
            started.describe(),
            log.display()
        );
    } else {
        // copy task file then run in workdir
        let remote_path = format!("{}/fleetd-{}.md", scratch, repo);
        let scp_ok = Command::new("scp")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &task_file])
            .arg(format!("{}:{}", host.ssh, remote_path))
            .status()?
            .success();
        if !scp_ok {
            anyhow::bail!("scp to {} failed", host.ssh);
        }
        let remote_cmd = if host.os == "windows" {
            // cmd has no $(...) substitution, and any tree we start over ssh
            // dies with the session (job-object kill-on-close). Ship a small
            // launcher instead: it pipes the task file into claude's stdin
            // and detaches via WMI (Win32_Process Create parents the tree to
            // WmiPrvSE, so it survives ssh logout).
            let wd = workdir.replace('/', "\\");
            let task = remote_path.replace('/', "\\");
            let log = format!("{}/fleetd-{}.log", scratch, repo).replace('/', "\\");
            // BOARD-R3: ship the done-watcher next to the launcher (same
            // shape as the machine route); the launcher WMI-creates it with
            // claude's pid so the callback fires the moment claude exits.
            let watcher = fleetd_core::machine::watcher_ps1(repo);
            let watcher_local = std::env::temp_dir().join(format!("fleetd-{}-done.ps1", repo));
            std::fs::write(&watcher_local, watcher)?;
            let watcher_remote = format!("{}/fleetd-{}-done.ps1", scratch, repo);
            let wscp_ok = Command::new("scp")
                .args([
                    "-o",
                    "ConnectTimeout=8",
                    "-o",
                    "BatchMode=yes",
                    &watcher_local.to_string_lossy(),
                ])
                .arg(format!("{}:{}", host.ssh, watcher_remote))
                .status()?
                .success();
            if !wscp_ok {
                anyhow::bail!("scp watcher to {} failed", host.ssh);
            }
            let watcher_win = watcher_remote.replace('/', "\\");
            let launcher = format!(
                "$claude = (Get-Command claude.exe -ErrorAction Stop).Source\n\
                 $cmd = 'cmd /c cd /d {wd} && type {task} | \"' + $claude + '\" -p --dangerously-skip-permissions --permission-mode bypassPermissions > {log} 2>&1'\n\
                 $out = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = $cmd }}\n\
                 if (-not $out -or $out.ReturnValue -ne 0) {{ Write-Output 'LAUNCH-FAIL'; exit 1 }}\n\
                 $wcmd = 'powershell -NoProfile -ExecutionPolicy Bypass -File {watcher}' + ' -ClaudePid ' + $out.ProcessId + ' -JobId {jobid}'\n\
                 $null = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = $wcmd }}\n\
                 Write-Output ('LAUNCH-OK ' + $out.ProcessId)\n",
                wd = wd,
                task = task,
                log = log,
                watcher = watcher_win,
                jobid = job_id
            );
            let launcher_local = std::env::temp_dir().join(format!("fleetd-{}-launch.ps1", repo));
            std::fs::write(&launcher_local, launcher)?;
            let launcher_remote = format!("{}/fleetd-{}-launch.ps1", scratch, repo);
            let lscp_ok = Command::new("scp")
                .args([
                    "-o",
                    "ConnectTimeout=8",
                    "-o",
                    "BatchMode=yes",
                    &launcher_local.to_string_lossy(),
                ])
                .arg(format!("{}:{}", host.ssh, launcher_remote))
                .status()?
                .success();
            if !lscp_ok {
                anyhow::bail!("scp launcher to {} failed", host.ssh);
            }
            format!(
                "powershell -NoProfile -ExecutionPolicy Bypass -File {}",
                launcher_remote
            )
        } else {
            // The agent is looked up in the foreground of the remote shell
            // (PATH, then ~/.local/bin): a missing binary comes back as
            // the ssh exit status instead of a backgrounded 127.
            launch::remote_launch_cmd(&workdir, &remote_path, &scratch, &repo, "claude")
        };
        let status = Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", &host.ssh])
            .arg(&remote_cmd)
            .status()?;
        if !status.success() {
            anyhow::bail!(
                "remote launch on {} failed ({status}; claude must be on the host's PATH or in ~/.local/bin)",
                host.ssh
            );
        }
    }

    // Record in the unified ledger (DISPATCH-LEDGER-001: this used to open
    // db_path() — the legacy fleetd.db / .hermes fallback that no reader
    // consumes; see dispatch_ledger_conn).
    let conn = dispatch_ledger_conn()?;
    let id = record_dispatch_row(&conn, &job_id, &host.name, repo, &task_path.display().to_string())?;
    // BOARD-R1: the scratch log the turn will write, next to the row id the
    // status face takes (fleetd job status <id>).
    println!(
        "LEDGER id={} host={} state=dispatched log={}",
        id,
        host.name,
        fleetd_core::jobstatus::remote_log_path(&scratch, repo)
    );
    Ok(())
}

/// One queue dispatch tick (FLEETD-QUEUE-001): reclaim dead claims, then
/// drain queued jobs by priority while dispatcher slots last. Returns the
/// number of jobs dispatched this tick. Runs inside serve every 5 s; the
/// cron scheduler tick (every 30 s) is a different face on `fleetd job`.
/// Why a stream-executor job cannot be handed to its local seat right now
/// (QUEUE-PARK-VIS-001). Returns the note that `release_waiting` records,
/// or None when the seat is free and the dispatch should go ahead.
///
/// The three causes used to collapse into one string ("waiting: local
/// stream seat unavailable"), so a ledger read could not tell a transient
/// busy deferral apart from a permanent misconfiguration — the 2026-12-07
/// fleet-wide stall (a phantom seat row named after the flagship host kept
/// the local gate false for 20 tickets) was invisible from the queue face.
fn stream_park_reason(local: bool, held: bool, busy: bool) -> Option<&'static str> {
    if !local {
        Some("waiting: local stream seat unavailable (no local host admitted)")
    } else if held {
        Some("waiting: local stream seat busy (repo job already in flight)")
    } else if busy {
        Some("waiting: local stream seat busy (turn running)")
    } else {
        None
    }
}

fn queue_tick(cfg: &FleetConfig, c: &Connection) -> Result<usize> {
    use fleetd_core::queue as q;
    // 1. Reclaim: heartbeat older than the timeout = dead seat; the job
    // goes back to queued with attempt+1 (dead-letters at the cap).
    let (requeued, dead) = store::queue::reclaim_stale(c)?;
    for id in &requeued {
        eprintln!("QUEUE reclaim: {id} back to queued (heartbeat timeout)");
    }
    for id in &dead {
        eprintln!("QUEUE dead letter: {id} (heartbeat timeout, attempts exhausted)");
    }
    // Graceful-upgrade holds (VERSION-NEGOT-001 / drain): while the drain
    // flag is set, or this binary opened a newer-schema ledger read-only,
    // nothing new is claimed — submissions keep staging, reclaim keeps
    // running (a dead seat's job returns to queued so the drain can see
    // the true in-flight count). Dispatch resumes the moment both clear.
    if store::queue::drain_since(c)?.is_some() || store::ledger::schema_degraded().is_some() {
        return Ok(0);
    }
    // 2. Capacity: total configured slots minus active jobs. The queue
    // absorbs saturation by design — the tick just catches up. LOADGUARD-001
    // shrinks the budget per host water level: paused/frozen hosts gate out
    // entirely, slow hosts count half their slots.
    let gate_conn = ledger::open()?;
    let (load_gated, load_caps) = scheduler::loadwatch::dispatch_gates(&gate_conn, &cfg.hosts)?;
    let slots: usize = cfg
        .hosts
        .iter()
        .filter(|h| !ledger::is_disabled(&gate_conn, &h.name).unwrap_or(false))
        .map(|h| {
            load_caps
                .iter()
                .find(|(n, _)| n == &h.name)
                .map(|(_, cap)| *cap)
                .unwrap_or(h.max_concurrent)
        })
        .sum();
    let mut running = store::queue::active_count(c)?;
    let mut dispatched = 0usize;
    // QUEUE-CAPS-HEAD-001: jobs judged capability-blocked this tick live
    // here; the claim walk excludes them so the drain can reach compliant
    // candidates behind the head. Dies with the tick — the head is
    // re-offered next tick and dispatches once its capability registers.
    let mut caps_blocked: Vec<String> = Vec::new();
    // RES-CAPS-001: the capability facts used by the routing gate. Host
    // caps come from resource rows; seat/worker tags carry host caps into
    // the machine plane on top of their config declaration.
    let caps_conn = ledger::open()?;
    let _ = resources::init(&caps_conn);
    let resource_rows = resources::query(&caps_conn, None, None).unwrap_or_default();
    let mut host_caps: std::collections::HashMap<String, Vec<String>> = resource_rows
        .iter()
        .filter(|r| r.kind == "host")
        .map(|r| {
            (
                r.host.clone(),
                fleetd_core::queue::list_from_caps_json(&r.caps),
            )
        })
        .collect();
    // A host can run what its attached ONLINE devices can verify: device
    // caps (android-real/android-emu/...) ride on the host that holds the
    // device, because the seat drives it over adb from that host.
    for r in resource_rows
        .iter()
        .filter(|r| r.kind == "device" && r.state == "online")
    {
        let entry = host_caps.entry(r.host.clone()).or_default();
        for cap in fleetd_core::queue::list_from_caps_json(&r.caps) {
            if !entry.contains(&cap) {
                entry.push(cap);
            }
        }
    }
    // Worker names and host aliases usually match; index both shapes so
    // `ssh:<alias>` workers also find their probed caps.
    for w in cfg.workers() {
        if let Some(caps) = host_caps.get(&w.name).cloned() {
            let host = if w.channel == "local" {
                scheduler::loadwatch::ledger_self_name()
            } else {
                w.channel
                    .strip_prefix("ssh:")
                    .unwrap_or(&w.channel)
                    .to_string()
            };
            host_caps.entry(host).or_insert(caps);
        }
    }
    let device_caps: Vec<(String, Vec<String>)> = resource_rows
        .iter()
        .filter(|r| r.kind == "device" && r.state == "online")
        .map(|r| {
            (
                format!("{}:{}", r.host, r.name),
                fleetd_core::queue::list_from_caps_json(&r.caps),
            )
        })
        .collect();
    while running < slots as i64 {
        let Some(job) =
            store::queue::claim_next_excluding(c, store::queue::DISPATCHER, &caps_blocked)?
        else {
            break;
        };
        // Capability gate (RES-CAPS-001): a candidate covers the job's
        // requires only when some dispatchable host OR a free online device
        // carries every token. A miss keeps the job queued with a note —
        // never attempt-counted, never dead-lettered; it dispatches as soon
        // as the missing cap is registered/attached.
        let requires = fleetd_core::queue::list_from_caps_json(&job.requires);
        if !requires.is_empty() {
            let held_ids: Vec<String> = resource_rows
                .iter()
                .filter(|r| r.kind == "device" && !r.holder.is_empty())
                .map(|r| format!("{}:{}", r.host, r.name))
                .collect();
            // Candidate 1: a dispatchable worker whose declared tags plus
            // probed host caps (own tools + attached online devices) cover
            // every required token.
            let host_ok = cfg.workers().iter().any(|w| {
                let host_name = if w.channel == "local" {
                    scheduler::loadwatch::ledger_self_name()
                } else {
                    w.channel
                        .strip_prefix("ssh:")
                        .unwrap_or(&w.channel)
                        .to_string()
                };
                let mut have = host_caps.get(&host_name).cloned().unwrap_or_default();
                have.extend(w.tags.iter().cloned());
                fleetd_core::queue::caps_missing(&have, &requires).is_empty()
            });
            // Candidate 2: a FREE online device covering every token on its
            // own (an exclusive android-real rig, for example). Occupancy
            // itself stays with the seat-side claim/release protocol (spec:
            // reuse the existing claim/release) — the gate only judges availability,
            // it never reserves; a reservation made here would leak on any
            // dispatch failure (caught live 2026-11-30).
            let device_ok = device_caps.iter().any(|(id, caps)| {
                !held_ids.contains(id)
                    && fleetd_core::queue::caps_missing(caps, &requires).is_empty()
            });
            if !host_ok && !device_ok {
                // The honest gap for the note: everything the fleet could
                // offer right now, minus what this job demands.
                let mut available: Vec<String> = cfg
                    .workers()
                    .iter()
                    .flat_map(|w| w.tags.iter().cloned())
                    .collect();
                for caps in host_caps.values() {
                    available.extend(caps.iter().cloned());
                }
                for (id, caps) in &device_caps {
                    if !held_ids.contains(id) {
                        available.extend(caps.iter().cloned());
                    }
                }
                let gap = fleetd_core::queue::caps_missing(&available, &requires);
                store::queue::release_waiting(
                    c,
                    &job.id,
                    &format!("waiting-caps: {}", gap.join(", ")),
                )?;
                eprintln!(
                    "QUEUE waiting-caps: {} (requires: {})",
                    job.id,
                    requires.join(", ")
                );
                // QUEUE-CAPS-HEAD-001: one blocked head no longer pauses
                // the drain. Release it (attempt untouched) and exclude it
                // for the rest of this tick — claim_next would otherwise
                // hand the same just-released head straight back and the
                // loop would spin on it (livelock, caught live 2026-11-30:
                // 185k lines in 22 s). The exclusion lets a compliant later
                // candidate dispatch on this same pass; the head comes back
                // into play next tick, dispatching as soon as its
                // capability registers.
                caps_blocked.push(job.id.clone());
                continue;
            }
        }
        // Job-id header injection: the seat must know how to report done
        // and how to heartbeat, or reclaim will just eat the work again.
        let header = format!(
            "[fleetd-job] id={} repo={} (dispatched by flagship serve)\n\
             [fleetd-job] completion: fleetd queue done {} <seat> --evidence <path>\n\
             [fleetd-job] liveness: fleetd queue heartbeat {} <seat>\n\n",
            job.id, job.repo, job.id, job.id
        );
        // TodoSource dispatch-time re-check (SRCQUEUE-001): the line may
        // have been checked off or blocked since the scan — stale items
        // land skipped, never re-dispatched.
        if job.source == "todo"
            && !scheduler::sources::todo_still_actionable(&job.repo, &store::queue::task_body(&job))
        {
            store::queue::mark_skipped(c, &job.id, "todo line no longer actionable at dispatch")?;
            eprintln!("QUEUE skip: {} (todo item stale)", job.id);
            continue;
        }
        // The inline brief is the body of truth (persistence increment ①):
        // dispatch works even after the original file path is gone.
        let original = store::queue::task_body(&job);
        let tmp = dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".fleetd/queue")
            .join(format!("{}.md", job.id));
        std::fs::create_dir_all(tmp.parent().expect("queue dir parent"))?;
        let brief = format!("{header}{original}");
        std::fs::write(&tmp, &brief)?;
        let use_stream = ledger::executor_of(c, &job.repo)? == "stream";
        if use_stream {
            let matching = fleetd_core::machine::worker_caps(cfg, &host_caps);
            // Recognize this box by name as well as the ssh="local"
            // sentinel — the usual fleet shape is name=<self>,
            // ssh=<hostname alias> (see loadwatch::configured_self_name
            // and config::host_is_local). A raw `ssh == "local"` check
            // silently disables stream dispatch on such a fleet: `local`
            // is always false, every stream ticket parks in
            // release_waiting forever (caught 2026-12-07: fleetd's two
            // queued tickets stranded 13h+ with
            // "waiting: local stream seat unavailable").
            let self_host = scheduler::loadwatch::ledger_self_name();
            let local = fleetd_core::config::agent_enabled()
                && !ledger::is_disabled(c, &job.repo)?
                && cfg.hosts.iter().any(|host| {
                    fleetd_core::config::host_is_local(host, &self_host)
                        && host.max_concurrent > 0
                        && host.accepts_repo(&job.repo)
                        && !ledger::is_disabled(c, &host.name).unwrap_or(true)
                        && !load_gated.contains(&host.name)
                        && (requires.is_empty()
                            || matching.iter().any(|(name, caps)| {
                                name == &host.name
                                    && fleetd_core::queue::caps_missing(&caps.tags, &requires).is_empty()
                            }))
                });
            let held = store::queue::running_rows(c)?
                .iter()
                .any(|row| row.id != job.id && row.claimed_by.as_deref() == Some(&job.repo));
            let busy =
                scheduler::seatstream::busy(&scheduler::seatstream::channel_dir(&job.repo));
            if let Some(note) = stream_park_reason(local, held, busy) {
                store::queue::release_waiting(c, &job.id, note)?;
                caps_blocked.push(job.id);
                continue;
            }
        }
        let task_path = tmp.to_string_lossy();
        let delivery = if use_stream {
            validate_dispatch_payload(&brief, &job.repo).and_then(|()| {
                let standards = include_str!("../assets/coding-standards.md");
                scheduler::seatstream::fire_queued(c, &job, &task_path, &format!("{standards}\n---\n\n{brief}"))
            })
        } else {
            dispatch(cfg, &task_path, &job.repo, &load_gated, &host_caps, false)
        };
        match delivery {
            Ok(()) => {
                if !use_stream {
                    store::queue::mark_delivered(c, &job.id, &job.repo)?;
                }
                eprintln!("QUEUE dispatch: {} repo={} -> delivered", job.id, job.repo);
                running += 1;
                dispatched += 1;
            }
            Err(e) => {
                // Caps-pinned jobs never take the attempt counter: a failed
                // dispatch is a routing fact, not a task failure (it stays
                // queued and keeps waiting for its capability).
                if requires.is_empty() {
                    store::queue::requeue_after_failure(
                        c,
                        &job.id,
                        &format!("dispatch failed: {e:#}"),
                    )?;
                } else {
                    store::queue::release_waiting(
                        c,
                        &job.id,
                        &format!("waiting-caps (dispatch failed: {e:#})"),
                    )?;
                }
                eprintln!("QUEUE dispatch failed: {} ({e:#}); requeued", job.id);
                break;
            }
        }
    }
    // 3. Preempt detection (tiers 2/3; tier 1 is claim ordering itself).
    // Slot pressure + a high-priority job past its wait threshold flags
    // the least valuable runner. QUEUE-002: the decision now EXECUTES —
    // Esc evicts the victim's session for resume (tier 2), C-c kills it
    // outright (tier 3), and the queue row settles accordingly.
    if running >= slots as i64 {
        let queued: Vec<store::queue::QueueRow> = store::queue::list(c, Some("queued"), 32)?;
        let now = now() as i64;
        for wait in queued {
            let waited = now - wait.created_at;
            if waited < q::SESSION_PREEMPT_WAIT_SECS {
                continue;
            }
            let running_rows = store::queue::running_rows(c)?;
            let running_jobs: Vec<fleetd_core::queue::RunningJob> = running_rows
                .iter()
                .map(|r| fleetd_core::queue::RunningJob {
                    id: r.id.clone(),
                    priority: r.priority,
                    preemptible: r.preemptible,
                })
                .collect();
            match q::preempt_decision(wait.priority, waited, true, &running_jobs) {
                action @ (q::PreemptAction::SessionEvict { .. }
                | q::PreemptAction::ProcessKill { .. }) => {
                    if execute_preempt(
                        c,
                        &action,
                        &wait,
                        &running_rows,
                        &tmux_send_keys,
                        &tmux_session_exists,
                    )? {
                        // One slot freed serves this waiter; the next tick
                        // dispatches it and further waiters queue behind.
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(dispatched)
}

/// QUEUE-002 tier-2/3 execution: interrupt the victim seat's tmux session
/// and settle its queue row. Esc = session evict (tier 2, the job resumes
/// later from a fresh dispatch), C-c = kill (tier 3, emergency semantics).
/// Guards, in order: the victim must still be running with a claimed seat,
/// the seat must have a live local tmux session (a CLI claim or a remote
/// ship cannot be interrupted from here — skipped honestly), and the
/// send-keys must land. Any guard failing leaves the queue untouched.
/// Returns whether the preemption executed (one victim per waiter).
fn execute_preempt(
    c: &Connection,
    action: &fleetd_core::queue::PreemptAction,
    waiter: &store::queue::QueueRow,
    running_rows: &[store::queue::QueueRow],
    tmux_send: &dyn Fn(&str, &str) -> bool,
    session_alive: &dyn Fn(&str) -> bool,
) -> Result<bool> {
    let (victim_id, keys, kind) = match action {
        fleetd_core::queue::PreemptAction::SessionEvict { victim } => (victim, "Escape", "session"),
        fleetd_core::queue::PreemptAction::ProcessKill { victim } => (victim, "C-c", "kill"),
        _ => return Ok(false),
    };
    let Some(victim) = running_rows.iter().find(|r| &r.id == victim_id) else {
        return Ok(false);
    };
    let Some(seat) = victim.claimed_by.as_deref() else {
        eprintln!("QUEUE preempt({kind}): {victim_id} has no claimed seat; skipped");
        return Ok(false);
    };
    if !session_alive(seat) {
        eprintln!("QUEUE preempt({kind}): seat {seat} has no live tmux session; skipped");
        return Ok(false);
    }
    if !tmux_send(seat, keys) {
        eprintln!("QUEUE preempt({kind}): send-keys to {seat} failed; skipped");
        return Ok(false);
    }
    let reason = format!(
        "preempted ({kind}): seat {seat} interrupted for {} (pri {})",
        waiter.id, waiter.priority
    );
    let settled = match action {
        fleetd_core::queue::PreemptAction::SessionEvict { .. } => {
            store::queue::preempt_release(c, victim_id, &reason)?
        }
        _ => store::queue::preempt_kill(c, victim_id, &reason)?,
    };
    if !settled {
        return Ok(false);
    }
    let note = serde_json::json!({
        "victim": victim_id,
        "waiter": waiter.id,
        "seat": seat,
        "keys": keys,
    });
    store::ledger::record_event(
        c,
        seat,
        &format!("queue.preempt.{kind}"),
        None,
        Some(&note.to_string()),
    )?;
    eprintln!("QUEUE preempt({kind}): {victim_id} (seat {seat}) {keys} -> settled for {}", waiter.id);
    Ok(true)
}

/// The real tmux faces behind [`execute_preempt`] (a session that dies
/// between the alive-check and the send makes send-keys fail loudly —
/// the tick skips and retries next round).
fn tmux_send_keys(seat: &str, keys: &str) -> bool {
    std::process::Command::new("tmux")
        .args(["send-keys", "-t", seat, keys])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn tmux_session_exists(seat: &str) -> bool {
    fleetd_core::executor::tmux_session_alive(None, seat).unwrap_or(false)
}

fn main() -> Result<()> {
    // Single-instance lock (D-12, 2026-11-29 user order): a second serve/tray
    // must refuse to start — duplicate faces confuse dispatch and the tray.
    if let Err(reason) = fleetd_core::singleinstance::acquire("serve") {
        eprintln!("fleetd: {reason}");
        std::process::exit(75);
    }
    // SCM dispatch: when started by the Windows service controller
    // (`sc start FleetD` → binPath has --service), main must hand control to
    // the service dispatcher immediately or the 30 s start clock kills us
    // (error 1053, observed live 2026-11-27).
    #[cfg(target_os = "windows")]
    if std::env::args().any(|a| a == "--service") {
        scm_service::run(run_serve_from_service)
            .map_err(|e| anyhow::anyhow!("service error: {e:?}"))?;
        return Ok(());
    }
    let args: Vec<String> = std::env::args().collect();
    // Version face (FLEETD-SELFUPDATE-001): works without any config — the
    // hash is baked in at build time and IS the version identity.
    if args
        .iter()
        .any(|a| a == "--version" || a == "-V" || a == "version")
    {
        println!("{}", scheduler::selfupdate::version_string());
        return Ok(());
    }
    let cfg_path = args
        .iter()
        .position(|a| a == "--config")
        .map(|i| PathBuf::from(&args[i + 1]));
    let needs_hosts = cmd_needs_hosts(
        args.get(1).map(String::as_str),
        args.get(2).map(String::as_str),
    );
    // --- standalone tray process: fleetd tray (pulls /v1/status) ---
    if args.get(1).map(String::as_str) == Some("tray") {
        #[cfg(target_os = "windows")]
        {
            // The tray package's lib target is fleetd_tray_lib (crate
            // resolution follows the lib name, not the package name).
            // Same contract as the standalone tray.exe: hold the StopHandle
            // for the whole lifetime (dropping it removes the icon and
            // quits) and block forever — returning here would exit the
            // process and kill the tray instantly.
            let _stop = fleetd_tray_lib::spawn();
            fleetd_tray_lib::wait_forever();
            return Ok(());
        }
        #[cfg(not(target_os = "windows"))]
        {
            // macOS/Linux desktop faces are future work (NSStatusItem /
            // AppIndicator over the status socket — docs/vocabulary.md).
            // Headless platforms simply have no tray.
            println!("fleetd tray: not implemented on this platform yet (windows only)");
            return Ok(());
        }
    }
    // --- relay F2 ship-side heartbeat loop: fleetd agent --flagship <url> ---
    if args.get(1).map(String::as_str) == Some("agent") {
        // Pure control plane (CLI-002): FLEETD_NO_AGENT=1 / `[flagship]
        // agent_enabled=false` keeps the execution loop off this box too —
        // a disabled agent that still heartbeat-pulls tasks would execute
        // what `serve --no-agent` just refused to dispatch here.
        if !fleetd_core::config::agent_enabled() {
            eprintln!(
                "fleetd agent: agent disabled on this box (pure control plane); not starting"
            );
            return Ok(());
        }
        // --hub is a legacy alias for --flagship (rename 2026-11-27; old
        // scripts and muscle memory keep working).
        let flagship = args
            .iter()
            .position(|a| a == "--flagship" || a == "--hub")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str);
        let token = args
            .iter()
            .position(|a| a == "--token")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str);
        let seat = args
            .iter()
            .position(|a| a == "--seat")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str);
        let workdir = args
            .iter()
            .position(|a| a == "--workdir")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
            .unwrap_or(".")
            .to_string();
        let cfg = agent_loop::load_or_init(flagship, token, seat)?;
        agent_loop::run_loop(cfg, &workdir, "bypassPermissions")?;
        return Ok(());
    }
    // CLI-CLAP-001: the five primary subcommands ride the clap front door
    // (typed --help, typed flags, --config > $FLEETD_CONFIG). Clap's parse
    // errors exit with its own help text — that IS the UX deliverable, so
    // the legacy match below never sees these words again. A bare --help
    // (no subcommand after it) also routes here so the top-level help is
    // clap's, not the legacy one-liner.
    let first = args.get(1).map(String::as_str);
    if cli::routes(first) || first == Some("--help") || first == Some("-h") {
        let cli = <cli::Cli as clap::Parser>::try_parse_from(args.clone())
            .unwrap_or_else(|e| e.exit());
        run_cli(&cli)?;
        return Ok(());
    }

    let cfg = if needs_hosts {
        Some(load_config_reporting(cfg_path)?)
    } else {
        None
    };

    match args.get(1).map(String::as_str) {
        // --- user-space job scheduler ---
        Some("job") => {
            let c = ledger::open()?;
            match args.get(2).map(String::as_str) {
                Some("add") => {
                    let name = args.get(3).context("usage: fleetd job add <name> <schedule> <command>")?;
                    let schedule = args.get(4).context("usage: fleetd job add <name> <schedule> <command>")?;
                    let command = args.get(5).context("usage: fleetd job add <name> <schedule> <command>")?;
                    jobs::job_add(&c, name, schedule, command)?;
                }
                Some("list") => jobs::job_list(&c)?,
                Some("run") => {
                    let name = args.get(3).context("usage: fleetd job run <name>")?;
                    jobs::job_run(&c, name)?;
                }
                Some("enable") | Some("disable") => {
                    let on = args.get(2).map(String::as_str) == Some("enable");
                    let name = args.get(3).context("usage: fleetd job enable|disable <name>")?;
                    jobs::job_enable(&c, name, on)?;
                }
                Some("remove") | Some("rm") => {
                    let name = args.get(3).context("usage: fleetd job remove <name>")?;
                    jobs::job_remove(&c, name)?;
                }
                Some("stats") => jobs::job_stats(&c, args.get(3).map(String::as_str))?,
                // BOARD-R1: follow up on a dispatch's ADOPTED receipt —
                // started / finished / never started, from the seat log.
                Some("status") => {
                    let id = args
                        .get(3)
                        .context("usage: fleetd job status <dispatch-id>")?;
                    job_status_face(&c, id)?;
                }
                // BOARD-R3: one full reaper pass now — the same quiet-log
                // rule the serve tick runs, unthrottled, with a report.
                // `[--dry-run]` probes and reports without writing: the
                // operator sees exactly which rows would close first.
                Some("backfill") => {
                    let dry = args.iter().any(|a| a == "--dry-run");
                    let cfg = load_config_reporting(None)?;
                    let now = scheduler::events::now_secs();
                    let rows = ledger::stale_task_rows(
                        &c,
                        now,
                        fleetd_core::jobstatus::STALE_DONE_SECS as i64,
                        5000,
                    )?;
                    if rows.is_empty() {
                        println!("BACKFILL nothing to close (no dispatched rows past the window)");
                        return Ok(());
                    }
                    let groups: std::collections::BTreeSet<(String, String)> = rows
                        .iter()
                        .map(|r| (r.host.clone(), r.repo.clone()))
                        .collect();
                    println!(
                        "BACKFILL {} dispatched row(s) past the window, {} host/repo group(s): {:?}",
                        rows.len(),
                        groups.len(),
                        groups
                    );
                    if dry {
                        for r in &rows {
                            println!("WOULD-CLOSE {} host={} repo={}", r.id, r.host, r.repo);
                        }
                        return Ok(());
                    }
                    let ids = ledger::close_stale_tasks(
                        &c,
                        &cfg.hosts,
                        now,
                        fleetd_core::jobstatus::STALE_DONE_SECS,
                        scheduler::reap::HARD_AGE_SECS,
                        5000,
                    )?;
                    // One audit line for the wave, not 200: the board sees
                    // the backfill happened and how much it closed (the
                    // per-row stamps live on the tasks rows themselves).
                    let _ = ledger::record_event(
                        &c,
                        "backfill",
                        "job-backfill",
                        None,
                        Some(&format!("closed={} scanned={}", ids.len(), rows.len())),
                    );
                    println!(
                        "BACKFILL closed {} row(s); {} left for the next pass (no signal stays open)",
                        ids.len(),
                        rows.len() - ids.len()
                    );
                    for id in &ids {
                        println!("CLOSED {id}");
                    }
                }
                _ => println!("fleetd job: add <name> <schedule> <cmd> | list | run <name> | enable|disable <name> | remove <name> | stats [name] | status <dispatch-id> | backfill [--dry-run]"),
            }
        }
        // --- task watchdog (FLEETD-TASKWATCH-001): one tick of the three
        // checks for one job. Registered automatically by `queue submit`
        // on the jobs cron; this face is what the cron entry runs. ---
        Some("taskwatch") => {
            let id = args
                .get(2)
                .context("usage: fleetd taskwatch <job-id>")?
                .clone();
            let c = ledger::open()?;
            let out = watch::run(&c, &id)?;
            println!("{out}");
        }
        // --- global task queue (FLEETD-QUEUE-001): submit always succeeds,
        // claim is atomic/exclusive, done goes through the GATE, dead seats
        // get reclaimed. `fleetd job` stays the cron scheduler's face. ---
        Some("queue") => {
            let c = ledger::open()?;
            // Optional flags anywhere after the subcommand.
            let flag = |name: &str| -> Option<String> {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1))
                    .map(String::clone)
                    .filter(|v| !v.is_empty())
            };
            match args.get(2).map(String::as_str) {
                Some("submit") => {
                    let task_file = args.get(3).context(
                        "usage: fleetd queue submit <task.md> <repo> [--priority N] [--no-preempt]",
                    )?;
                    let repo = args.get(4).context(
                        "usage: fleetd queue submit <task.md> <repo> [--priority N] [--no-preempt]",
                    )?;
                    anyhow::ensure!(
                        std::path::Path::new(task_file).exists(),
                        "task file not found: {task_file}"
                    );
                    // FLEETD-CTX-001: one seat owns one repo. Refuse a task
                    // whose body references another repo's workspace before
                    // it ever enters the queue (the chirp/fishpond mix-up).
                    fleetd_core::context::check_context(task_file, repo)?;
                    let priority = flag("--priority")
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(1);
                    let preemptible = !args.iter().any(|a| a == "--no-preempt");
                    let id = store::queue::submit(&c, task_file, repo, priority, preemptible)?;
                    // WEBHOOK-001 supplement: a submission arms the repo's
                    // delayed CI check (1 h debounce; repos without CI
                    // workflows stay unarmed). Best effort — a probe
                    // failure never fails the submit itself.
                    match scheduler::sources::arm_ci_check(&c, repo) {
                        Ok(true) => println!("CI-CHECK armed (due in 1h)"),
                        Ok(false) => {}
                        Err(e) => eprintln!("ci check arm skipped: {e:#}"),
                    }
                    // FLEETD-TASKWATCH-001: submit registers its own
                    // watchdog on the jobs cron (every 15m) — no task is
                    // fired and forgotten anymore.
                    let exe = std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "fleetd".to_string());
                    match watch::register(&c, &id, &exe) {
                        Ok(()) => println!("WATCHDOG {} (every 15m)", watch::cron_name(&id)),
                        Err(e) => eprintln!("watchdog registration skipped: {e:#}"),
                    }
                    println!(
                        "QUEUED id={id} repo={repo} priority={priority} preemptible={preemptible}"
                    );
                }
                Some("get") => {
                    let id = args.get(3).context(
                        "usage: fleetd queue get <id> [--brief]",
                    )?;
                    let brief_only = args.iter().any(|a| a == "--brief");
                    let row = store::queue::get_row(&c, id)?;
                    print!("{}", queue_get_render(&row, brief_only));
                }
                Some("edit") => {
                    // QUEUE-EDIT-001: amend a job in place rather than fail it and
                    // resubmit — which would burn the attempt counter and drop
                    // the claim/heartbeat/evidence audit trail.
                    let id = args.get(3).context(
                        "usage: fleetd queue edit <id> [--priority N] [--body <file|->] [--force]",
                    )?;
                    let priority = flag("--priority").and_then(|v| v.parse::<i64>().ok());
                    let body_file = flag("--body");
                    let force = args.iter().any(|a| a == "--force");
                    if priority.is_none() && body_file.is_none() {
                        anyhow::bail!(
                            "nothing to edit: pass --priority <0..9> and/or --body <file|->"
                        );
                    }
                    // Terminal rows reject an edit. --force bypasses this
                    // pre-check only: the store's own guard (set_priority /
                    // set_task_body) remains authoritative and still refuses a
                    // terminal row, so a terminal job cannot be quietly moved
                    // even by an operator who knows what they are doing.
                    const EDITABLE: [&str; 4] = ["queued", "claimed", "delivered", "review"];
                    let before = store::queue::get_row(&c, id)?;
                    if !EDITABLE.contains(&before.status.as_str()) && !force {
                        anyhow::bail!(
                            "job {} is {} — not editable (queued|claimed|delivered|review); \
                             pass --force to see the store's own verdict",
                            id,
                            before.status
                        );
                    }
                    let new_body = match body_file.as_deref() {
                        Some("-") => {
                            use std::io::Read;
                            let mut s = String::new();
                            std::io::stdin().read_to_string(&mut s)?;
                            Some(s)
                        }
                        Some(path) => {
                            anyhow::ensure!(
                                std::path::Path::new(path).exists(),
                                "task body file not found: {path}"
                            );
                            Some(std::fs::read_to_string(path)?)
                        }
                        None => None,
                    };
                    if let Some(b) = new_body.as_deref() {
                        // FLEETD-CTX-001: one seat owns one repo. A body edit is
                        // exactly where an operator is likeliest to paste a
                        // cross-repo path, so re-check the same guard submit
                        // already runs — on the in-memory text.
                        fleetd_core::context::check_context_text(b, &before.repo)?;
                    }
                    if let Some(p) = priority {
                        let row = store::queue::set_priority(&c, id, p)?;
                        println!("PRIORITY {} {} -> {}", id, before.priority, row.priority);
                    }
                    if let Some(b) = new_body.as_deref() {
                        let row = store::queue::set_task_body(&c, id, Some(b))?;
                        println!(
                            "BODY {} ({n} bytes, requires={requires})",
                            id,
                            n = row.task_brief.as_deref().map(str::len).unwrap_or(0),
                            requires = row.requires
                        );
                    }
                    // The edit reaches the store, not a job already running.
                    // Say so instead of letting a body change look like it
                    // reached the seat that holds it.
                    if new_body.is_some()
                        && matches!(before.status.as_str(), "claimed" | "delivered")
                    {
                        println!(
                            "note: held by {} — it picks the new body up on its next claim",
                            before.claimed_by.as_deref().unwrap_or("a seat")
                        );
                    }
                }
                Some("claim") => {
                    let seat = args
                        .get(3)
                        .context("usage: fleetd queue claim <seat>")?
                        .clone();
                    match store::queue::claim_next(&c, &seat)? {
                        Some(job) => {
                            println!(
                                "JOB id={} repo={} priority={} attempt={} task_file={}",
                                job.id, job.repo, job.priority, job.attempt, job.task_file
                            );
                            println!(
                                "[fleetd-job] on completion: fleetd queue done {} {seat} --evidence <path>",
                                job.id
                            );
                            println!(
                                "[fleetd-job] liveness: fleetd queue heartbeat {} {seat}",
                                job.id
                            );
                            // The inline brief is the body of truth; the
                            // file is only a fallback for pre-v7 rows.
                            println!("{}", store::queue::task_body(&job));
                        }
                        None => println!("NO-JOB"),
                    }
                }
                Some("done") => {
                    let id = args
                        .get(3)
                        .context("usage: fleetd queue done <id> <seat> --evidence <path>")?;
                    let seat = args
                        .get(4)
                        .context("usage: fleetd queue done <id> <seat> --evidence <path>")?;
                    let evidence = flag("--evidence").unwrap_or_default();
                    let out = store::queue::request_done(&c, id, seat, &evidence)?;
                    // WEBHOOK-001 supplement: a landed job means a push
                    // just happened — re-arm the repo's delayed CI check
                    // (debounce merges it with any pending timer).
                    if let Ok(row) = store::queue::get_row(&c, id) {
                        if let Err(e) = scheduler::sources::arm_ci_check(&c, &row.repo) {
                            eprintln!("ci check arm skipped: {e:#}");
                        }
                    }
                    match out {
                        store::queue::DoneOutcome::DirectDone => {
                            // FLEETD-TASKWATCH-001: finished tasks tear
                            // their watchdog down here too (a seat-side
                            // done may beat the next cron tick).
                            let _ = watch::deregister(&c, id);
                            println!("DONE {id} (direct_done)")
                        }
                        store::queue::DoneOutcome::Review => {
                            println!("REVIEW {id} (awaiting orchestrator pass)")
                        }
                    }
                }
                Some("fail") => {
                    let id = args
                        .get(3)
                        .context("usage: fleetd queue fail <id> <seat> <reason>")?;
                    let seat = args
                        .get(4)
                        .context("usage: fleetd queue fail <id> <seat> <reason>")?;
                    let reason: String = if let Some(r) = flag("--note") {
                        r
                    } else {
                        args.get(5..)
                            .map(|rest| rest.join(" "))
                            .filter(|s| !s.is_empty())
                            .context("usage: fleetd queue fail <id> <seat> <reason>")?
                    };
                    store::queue::fail(&c, id, seat, &reason)?;
                    let _ = watch::deregister(&c, id);
                    println!("FAILED {id}");
                }
                Some("skip") => {
                    // Queue skip (QUEUE-SKIP-001): terminal exclusion of a
                    // task that should no longer run (superseded brief, stale
                    // todo, design withdrawn). Unlike fail(), this is not an
                    // execution failure and must not pollute dead-letter
                    // counts. Mirror fail()'s watchdog teardown so a skipped
                    // job leaves no cron entry firing every 15 minutes.
                    let id = args
                        .get(3)
                        .context("usage: fleetd queue skip <id> <reason>")?;
                    let reason: String = if let Some(r) = flag("--note") {
                        r
                    } else {
                        args.get(4..)
                            .map(|rest| rest.join(" "))
                            .filter(|s| !s.is_empty())
                            .context("usage: fleetd queue skip <id> <reason>")?
                    };
                    store::queue::mark_skipped(&c, id, &reason)?;
                    let _ = watch::deregister(&c, id);
                    println!("SKIPPED {id}");
                }
                Some("review") => {
                    let id = args
                        .get(3)
                        .context("usage: fleetd queue review <id> pass|fail [--note s]")?;
                    let pass = match args.get(4).map(String::as_str) {
                        Some("pass") => true,
                        Some("fail") => false,
                        _ => anyhow::bail!("usage: fleetd queue review <id> pass|fail [--note s]"),
                    };
                    store::queue::review(&c, id, pass, flag("--note").as_deref())?;
                    if pass {
                        let _ = watch::deregister(&c, id);
                    }
                    println!("REVIEW-{} {id}", if pass { "PASS" } else { "FAIL" });
                }
                Some("heartbeat") => {
                    let id = args
                        .get(3)
                        .context("usage: fleetd queue heartbeat <id> <seat>")?;
                    let seat = args
                        .get(4)
                        .context("usage: fleetd queue heartbeat <id> <seat>")?;
                    anyhow::ensure!(
                        store::queue::heartbeat(&c, id, seat)?,
                        "heartbeat refused: {id} is not claimed by {seat}"
                    );
                    println!("HEARTBEAT {id}");
                }
                Some("list") => {
                    let limit = flag("-n").and_then(|v| v.parse::<u32>().ok()).unwrap_or(20);
                    let repo = flag("--repo");
                    let source = flag("--source");
                    if args.iter().any(|a| a == "--archive") {
                        // SRCQUEUE-001 archive increment ③: the terminal
                        // history lives in task_archive.
                        let since = flag("--since");
                        let rows = store::queue::archive_rows(
                            &c,
                            repo.as_deref(),
                            source.as_deref(),
                            since.as_deref(),
                            limit,
                        )?;
                        if rows.is_empty() {
                            println!("(archive empty for this filter)");
                        }
                        for job in rows {
                            println!(
                                "{} src={} pri={} {} at={} ev={}",
                                job.id,
                                job.source,
                                job.priority,
                                job.status,
                                job.completed_at
                                    .and_then(|t| {
                                        chrono::DateTime::from_timestamp(t, 0).map(|d| {
                                            d.with_timezone(&chrono::Local)
                                                .format("%Y-%m-%d %H:%M")
                                                .to_string()
                                        })
                                    })
                                    .unwrap_or_else(|| "-".to_string()),
                                job.evidence_path.as_deref().unwrap_or("-")
                            );
                        }
                    } else {
                        // Default view: active rows only (SRCQUEUE-001);
                        // --status opts into a specific slice.
                        let status = flag("--status");
                        let rows = if status.is_some() || source.is_some() {
                            store::queue::list_src(&c, status.as_deref(), source.as_deref(), limit)?
                        } else {
                            store::queue::list_active(&c, limit)?
                        };
                        for job in rows {
                            println!(
                                "{} src={} pri={} att={} {} by={} ev={}",
                                job.id,
                                job.source,
                                job.priority,
                                job.attempt,
                                job.status,
                                job.claimed_by.as_deref().unwrap_or("-"),
                                job.evidence_path.as_deref().unwrap_or("-")
                            );
                        }
                    }
                }
                // SRCQUEUE-001 archive increment ③: completion summary by
                // repo × source × day, main table + archive summed.
                Some("stats") => {
                    println!(
                        "{:<12} {:<10} {:<12} {:>6} {:>7}",
                        "REPO", "SOURCE", "DAY", "DONE", "FAILED"
                    );
                    for s in store::queue::stats(&c)? {
                        println!(
                            "{:<12} {:<10} {:<12} {:>6} {:>7}",
                            s.repo, s.source, s.day, s.done, s.failed
                        );
                    }
                }
                // Persistence increment ②: the RDB-style snapshot job body
                // (fleetd job `queue-snapshot` runs this every 1m; the
                // 300s/50-write gate lives inside).
                Some("snapshot-tick") => {
                    let line = store::queue_snapshot::snapshot_tick(&c)?;
                    println!("SNAPSHOT {line}");
                }
                // Archive increment ②: move terminal rows older than 24h
                // into task_archive inside one transaction.
                Some("archive-tick") => {
                    let cutoff = store::queue::now_secs_pub() - 24 * 3600;
                    let moved = store::queue::archive_due(&c, cutoff)?;
                    println!("ARCHIVED {moved}");
                }
                // SRCQUEUE-001 CiSource: `fleetd queue sync-ci <repo>`.
                Some("sync-ci") => {
                    let repo = args.get(3).context("usage: fleetd queue sync-ci <repo>")?;
                    let id = scheduler::sources::sync_ci(&c, repo)?;
                    println!("QUEUED id={id} repo={repo} source=ci");
                }
                // SRCQUEUE-001 SecuritySource: `fleetd queue ingest-security
                // <file|->` (stdin when -).
                Some("ingest-security") => {
                    use std::io::Read;
                    let target = args.get(3).context(
                        "usage: fleetd queue ingest-security <file|->  (repo via --repo <name>, default local)",
                    )?;
                    let repo = flag("--repo").unwrap_or_else(|| "local".to_string());
                    let text = if target == "-" {
                        let mut buf = String::new();
                        std::io::stdin().read_to_string(&mut buf)?;
                        buf
                    } else {
                        std::fs::read_to_string(target).with_context(|| format!("read {target}"))?
                    };
                    let id = scheduler::sources::ingest_security(&c, &repo, &text)?;
                    println!("QUEUED id={id} repo={repo} source=security");
                }
                _ => println!(
                    "fleetd queue: submit <task.md> <repo> [--priority N] [--no-preempt] | \
                     get <id> [--brief] | \
                     edit <id> [--priority N] [--body <file|->] [--force] | \
                     claim <seat> | done <id> <seat> --evidence <path> | \
                     fail <id> <seat> <reason> | review <id> pass|fail [--note s] | \
                     heartbeat <id> <seat> | \
                     list [--status s] [--source s] [-n N] | \
                     list --archive [--repo r] [--source s] [--since YYYY-MM-DD] [-n N] | \
                     stats | sync-ci <repo> | ingest-security <file|-> [--repo r] | \
                     snapshot-tick | archive-tick"
                ),
            }
        }
        // --- fleet aggregation (flagship role): pull ship ledgers, whole-fleet view ---
        Some("fleet") => {
            let t = topology::Topology::load()?;
            match args.get(2).map(String::as_str) {
                // Remote overview: fleetd fleet overview <flagship-url> [--follow]
                Some("overview") => {
                    let flagship = args
                        .get(3)
                        .context("usage: fleetd fleet overview <flagship-url> [--follow]")?
                        .clone();
                    let follow = args.iter().any(|a| a == "--follow");
                    fleet_view::run(&flagship, follow).map_err(|e| anyhow::anyhow!(e))?;
                }
                Some("ships") => {
                    println!(
                        "self ship = {}{}",
                        t.ship.name,
                        if t.is_flagship() { " (FLAGSHIP)" } else { "" }
                    );
                    for s in &t.fleet.ships {
                        println!("  ship {} via ssh {}", s.name, s.ssh);
                    }
                }
                Some("pull") => {
                    for s in &t.fleet.ships {
                        let path = topology::pull_ship_ledger(&s.ssh, &s.name)?;
                        println!("pulled {} -> {}", s.name, path.display());
                    }
                }
                Some("status") => {
                    // aggregate dispatch rows from self + pulled ship ledgers
                    let mut total_fired: i64 = 0;
                    let mut total_stalled: i64 = 0;
                    let c = ledger::open()?;
                    for r in ledger::progress(&c, 1)? {
                        total_fired += r.fired;
                        total_stalled += r.stalled;
                    }
                    let ships_dir = dirs::home_dir().expect("home").join(".fleetd/ships");
                    if let Ok(entries) = std::fs::read_dir(&ships_dir) {
                        for e in entries.flatten() {
                            let path = e.path();
                            if path.extension().map(|x| x == "db").unwrap_or(false) {
                                if let Ok(rc) = rusqlite::Connection::open(&path) {
                                    for r in ledger::progress(&rc, 1).unwrap_or_default() {
                                        total_fired += r.fired;
                                        total_stalled += r.stalled;
                                    }
                                }
                            }
                        }
                    }
                    println!(
                        "FLEET: fired={} stalled={} (self + pulled ships)",
                        total_fired, total_stalled
                    );
                }
                // Seat-machine map (FLEET-FLEETVIEW-001): machine -> seats
                // / in-flight / queue / load, self ledger + pulled ships.
                // One command answers "which machines run how many tasks",
                // consistent with the ledger.
                Some("map") => {
                    let m = fleet_map::build()?;
                    println!(
                        "{:<18}{:>7}{:>9}{:>7}  {:>7}{:>6}{:>6}  {:<6}{:>7}",
                        "MACHINE", "SEATS", "INFLIGHT", "QUEUE", "CPU%", "MEM%", "DISK%",
                        "GATE", "AGE"
                    );
                    let mut ts = (0, 0, 0);
                    for r in &m.machines {
                        let (cpu, mem, disk, gate, age) = match &r.load {
                            Some(l) => (
                                format!("{:.1}", l.cpu_pct),
                                format!("{:.1}", l.mem_pct),
                                format!("{:.1}", l.disk_pct),
                                l.gate.clone(),
                                format!("{}s", l.age_secs.max(0)),
                            ),
                            None => (
                                "-".into(),
                                "-".into(),
                                "-".into(),
                                "-".into(),
                                "-".into(),
                            ),
                        };
                        println!(
                            "{:<18}{:>7}{:>9}{:>7}  {:>7}{:>6}{:>6}  {:<6}{:>7}",
                            r.machine, r.seats, r.inflight, r.queued, cpu, mem, disk, gate, age
                        );
                        ts.0 += r.seats;
                        ts.1 += r.inflight;
                        ts.2 += r.queued;
                    }
                    println!(
                        "FLEET: machines={} seats={} inflight={} queue={} (self + pulled ships)",
                        m.machines.len(),
                        ts.0,
                        ts.1,
                        ts.2
                    );
                }
                _ => {
                    // Presence face (FLEETD-PRESENCE-001): live seat
                    // classification, same verdicts the 60 s reconciler
                    // writes into the presence table — drop-in replacement
                    // for the orchestrator's temporary seat_state.py.
                    // Enumerate workspace dirs (python-parity seat set).
                    // A seat is a GIT REPO under workspaces (has .git) — dot
                    // dirs (.cache/.claude/...), tmp scratch trees (\tmp\...,
                    // leftovers from a windows run) and non-repo folders are
                    // not seats and never appear in the table.
                    let root = Path::new("/home/cui/workspaces");
                    let mut seats: Vec<String> = std::fs::read_dir(root)
                        .map(|rd| {
                            rd.flatten()
                                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                                .filter(|e| e.path().join(".git").exists())
                                // worktree checkouts (worktrees/<name>) are
                                // lane copies, not seats: skip anything that
                                // has a sibling -wt- suffix or lives under a
                                // known reference/vendored name
                                .filter(|e| {
                                    let binding = e.file_name();
                                    let n = binding.to_string_lossy();
                                    // worktree checkouts (croupier-wt-*,
                                    // kode-fixverify, rillane-gate, ...) are
                                    // lane copies of a seat's repo — a lane
                                    // without its own session is "no seat";
                                    // they only surface when their session
                                    // is live. Reference/scratch repos
                                    // (brimdeck-ref, cpython, go, pa6-probe,
                                    // venue-seats) are never seats.
                                    !n.contains("-wt-")
                                        && !n.contains("-lane-")
                                        && n != "croupier-sui-reland"
                                        && !n.ends_with("-gate")
                                        && !n.contains("fixverify")
                                        && !n.contains("-t44")
                                        && !n.contains("-t45")
                                        && n != "brimdeck-ref"
                                        && n != "cpython"
                                        && n != "go"
                                        && n != "pa6-probe"
                                        && n != "venue-seats"
                                })
                                .map(|e| e.file_name().to_string_lossy().to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    seats.sort();
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or_default();
                    // Executor dimension (FLEETD-EXECUTOR-001): registered
                    // environment per seat; workspace-scan seats without a
                    // row read as tmux.
                    let executors: std::collections::HashMap<String, String> = ledger::open()
                        .and_then(|c| ledger::executor_map(&c))
                        .unwrap_or_default();
                    println!(
                        "{:<24} {:<9} {:<10} {:<5} {:<8} {:<10} {}",
                        "seat", "state", "executor", "open", "blocked", "last", "signal"
                    );
                    let mut fire_candidate = false;
                    for seat in &seats {
                        let (state, ev, _) = presence::classify_seat(seat, now);
                        let (open, blocked) = fleetd_core::presence::todo_counts(seat);
                        if state == fleetd_core::presence::State::Idle && open > 0 {
                            fire_candidate = true;
                        }
                        let last = ev
                            .last_event_age
                            .map(|a| format!("{a:.0}s"))
                            .unwrap_or_else(|| "-".into());
                        println!(
                            "{:<24} {:<9} {:<10} {:<5} {:<8} {:<10} {}",
                            seat,
                            state.as_str(),
                            executors.get(seat).map(String::as_str).unwrap_or("tmux"),
                            open,
                            blocked,
                            last,
                            ev.signal
                        );
                    }
                    // Exit-code parity with seat_state.py: 0 when some IDLE
                    // seat has open todos (fire candidates exist).
                    std::process::exit(if fire_candidate { 0 } else { 1 });
                }
            }
        }
        // --- remote execution face (FLEETD-HOSTRUN-001): the native
        // five-piece set replacing hand-rolled scp+ssh+ps1 chains. Stdout
        // stays clean (cleaner strips ANSI/banner noise) so output pastes
        // straight into a conversation; diagnostics go to stderr. ---
        Some("host") => {
            let sub = args
                .get(2)
                .map(String::as_str)
                .context("usage: fleetd host <run|ps1|shot|log|put|get|hosts> ...")?;
            let cfg = load_config_reporting(None)?;
            // "--timeout N" / "--log PATH" may sit anywhere in the tail.
            let mut timeout: u64 = fleetd_core::hostexec::DEFAULT_TIMEOUT_SECS;
            let mut log_copy: Option<PathBuf> = None;
            let mut rest: Vec<String> = Vec::new();
            let mut it = args[3..].iter().cloned();
            while let Some(a) = it.next() {
                if a == "--timeout" {
                    timeout = it.next().and_then(|v| v.parse().ok()).unwrap_or(timeout);
                } else if a == "--log" {
                    log_copy = it.next().map(PathBuf::from);
                } else {
                    rest.push(a);
                }
            }
            let h = |name: &str| -> Result<Host> { fleetd_core::hostexec::resolve(&cfg, name) };
            let report = |out: &fleetd_core::hostexec::RunOutcome| {
                eprintln!(
                    "[host] exit {} in {}ms{}",
                    out.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".into()),
                    out.duration_ms,
                    if out.timed_out { " TIMEOUT" } else { "" }
                );
            };
            // Op capture (FLEETD-OPLOG-001): every host op lands an events
            // row + full-output file on this ship; --log PATH additionally
            // saves a plain copy (the redirection ask). Best effort — a
            // capture failure warns, it never fails the operation itself.
            let capture =
                |host: &str, op: &str, cmd_desc: &str, output: &str, exit: i64, ms: u128| {
                    if let Some(p) = &log_copy {
                        match std::fs::write(p, output.as_bytes()) {
                            Ok(()) => eprintln!("[host] log copy -> {}", p.display()),
                            Err(e) => eprintln!("[host] log copy failed: {e}"),
                        }
                    }
                    if let Err(e) = ledger::open().and_then(|c| {
                        store::oplog::record(&c, host, op, cmd_desc, output, exit, ms as i64)
                    }) {
                        eprintln!("[host] oplog capture skipped: {e:#}");
                    }
                };
            match sub {
                "hosts" => {
                    println!(
                        "{:<14} {:<12} {:<8} {:<28} {}",
                        "NAME", "SSH", "OS", "WORKDIR", "SCRATCH"
                    );
                    for h in &cfg.hosts {
                        println!(
                            "{:<14} {:<12} {:<8} {:<28} {}",
                            h.name,
                            h.ssh,
                            h.os,
                            h.workdir_or_home(),
                            h.scratch_dir()
                        );
                    }
                }
                "run" => {
                    let host = h(rest
                        .first()
                        .context("usage: fleetd host run <host> <cmd...>")?)?;
                    let cmd = rest[1..].join(" ");
                    anyhow::ensure!(!cmd.is_empty(), "empty command");
                    // D-14: auto-reconnect on flapping links (2s/5s/15s ladder)
                    let out = fleetd_core::hostexec::run_with_retry(&host, &cmd, timeout)?;
                    let combined = if out.stderr.is_empty() {
                        out.stdout.clone()
                    } else {
                        format!("{}\n--- stderr ---\n{}", out.stdout, out.stderr)
                    };
                    let exit = if out.timed_out {
                        124
                    } else {
                        out.exit_code.map(|c| c as i64).unwrap_or(1)
                    };
                    capture(&host.name, "run", &cmd, &combined, exit, out.duration_ms);
                    report(&out);
                    println!("{}", out.stdout);
                    if !out.stderr.is_empty() {
                        eprintln!("{}", out.stderr);
                    }
                    if out.timed_out {
                        std::process::exit(124);
                    }
                    std::process::exit(out.exit_code.unwrap_or(1));
                }
                "ps1" => {
                    let host = h(rest
                        .first()
                        .context("usage: fleetd host ps1 <host> <script.ps1> [--timeout N]")?)?;
                    let script =
                        std::path::PathBuf::from(rest.get(1).context("missing script path")?);
                    let out = fleetd_core::hostexec::ps1(&host, &script, timeout)?;
                    let combined = if out.stderr.is_empty() {
                        out.stdout.clone()
                    } else {
                        format!("{}\n--- stderr ---\n{}", out.stdout, out.stderr)
                    };
                    let exit = if out.timed_out {
                        124
                    } else {
                        out.exit_code.map(|c| c as i64).unwrap_or(1)
                    };
                    capture(
                        &host.name,
                        "ps1",
                        &script.display().to_string(),
                        &combined,
                        exit,
                        out.duration_ms,
                    );
                    report(&out);
                    println!("{}", out.stdout);
                    if !out.stderr.is_empty() {
                        eprintln!("{}", out.stderr);
                    }
                    if out.timed_out {
                        std::process::exit(124);
                    }
                    std::process::exit(out.exit_code.unwrap_or(1));
                }
                "shot" => {
                    let host = h(rest
                        .first()
                        .context("usage: fleetd host shot <host> [out.png]")?)?;
                    let out_path = rest
                        .get(1)
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|| {
                            std::path::PathBuf::from(format!("{}-shot.png", host.name))
                        });
                    let started = std::time::Instant::now();
                    match fleetd_core::hostexec::shot(&host, &out_path, timeout) {
                        Ok(()) => {
                            let ms = started.elapsed().as_millis();
                            capture(
                                &host.name,
                                "shot",
                                &out_path.display().to_string(),
                                &format!("saved {}", out_path.display()),
                                0,
                                ms,
                            );
                            eprintln!("[host] screenshot {} in {}ms", out_path.display(), ms);
                        }
                        Err(e) => {
                            capture(
                                &host.name,
                                "shot",
                                &out_path.display().to_string(),
                                &format!("error: {e:#}"),
                                1,
                                started.elapsed().as_millis(),
                            );
                            return Err(e);
                        }
                    }
                }
                "log" => {
                    let host = h(rest
                        .first()
                        .context("usage: fleetd host log <host> <path> [--tail N]")?)?;
                    let path = rest.get(1).context("missing log path")?;
                    let n = rest
                        .iter()
                        .position(|a| a == "--tail")
                        .and_then(|p| rest.get(p + 1))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(100usize);
                    let text = fleetd_core::hostexec::log_tail(&host, path, n)?;
                    capture(&host.name, "log", &format!("tail {n} {path}"), &text, 0, 0);
                    println!("{text}");
                }
                "put" => {
                    let host = h(rest
                        .first()
                        .context("usage: fleetd host put <host> <local> [remote]")?)?;
                    let local =
                        std::path::PathBuf::from(rest.get(1).context("missing local path")?);
                    let started = std::time::Instant::now();
                    let remote =
                        fleetd_core::hostexec::put(&host, &local, rest.get(2).map(String::as_str))?;
                    let status = format!("{} -> {}:{}", local.display(), host.name, remote);
                    capture(
                        &host.name,
                        "put",
                        &status,
                        &status,
                        0,
                        started.elapsed().as_millis(),
                    );
                    eprintln!("[host] put {status}");
                }
                "get" => {
                    let host = h(rest
                        .first()
                        .context("usage: fleetd host get <host> <remote> [local]")?)?;
                    let remote = rest.get(1).context("missing remote path")?;
                    let local = rest.get(2).map(std::path::PathBuf::from);
                    let started = std::time::Instant::now();
                    let got = fleetd_core::hostexec::get(&host, remote, local.as_deref())?;
                    let status = format!("{}:{} -> {}", host.name, remote, got.0.display());
                    capture(
                        &host.name,
                        "get",
                        &status,
                        &status,
                        0,
                        started.elapsed().as_millis(),
                    );
                    eprintln!("[host] get {status}");
                }
                other => anyhow::bail!(
                    "unknown host subcommand {other:?} (run|ps1|shot|log|put|get|hosts)"
                ),
            }
        }
        // --- resource plane (hosts/tools/devices facts) ---
        Some("health") => {
            // Seat health face (TRAY-SEATS-EMPTY): the serve's answer first
            // (what the tray's seats block reads — mirror merge included),
            // the local ledger only when no serve is listening.
            let body = scheduler::events::fetch_health_via_socket()
                .or_else(|| scheduler::health::health_json().ok())
                .context("no fleetd serve on this machine and no local ledger")?;
            println!("{body}");
        }
        Some("blocked") => {
            // blocked — list every seat's blocked todo items so the user can
            // pick one, resolve it interactively (attach / provide creds /
            // approve), then unblock. These are exactly the items the
            // scheduler no longer burns cycles on (blocked != open).
            let root = std::path::Path::new("/home/cui/workspaces");
            let mut any = false;
            let mut entries: Vec<(String, i64)> = Vec::new();
            let rd = std::fs::read_dir(root)?;
            for e in rd {
                let e = e?;
                if !e.file_type()?.is_dir() {
                    continue;
                }
                let seat = e.file_name().to_string_lossy().to_string();
                let todo = e.path().join("todo.md");
                let todo = if todo.exists() {
                    todo
                } else {
                    let t = e.path().join("TODO.md");
                    if t.exists() {
                        t
                    } else {
                        continue;
                    }
                };
                let body = std::fs::read_to_string(&todo).unwrap_or_default();
                // open items carrying a blocker marker, same rule as the hook
                let lines: Vec<&str> = body
                    .lines()
                    .filter(|l| {
                        let t = l.trim_start();
                        t.starts_with("- [ ]")
                    })
                    .collect();
                let open = lines.len() as i64;
                if open == 0 {
                    continue;
                }
                let blocked: Vec<&str> = lines
                    .into_iter()
                    .filter(|l| l.contains("BLOCKED") || l.contains("阻塞") || l.contains('⛔'))
                    .collect();
                if blocked.is_empty() {
                    continue;
                }
                entries.push((seat.clone(), blocked.len() as i64));
                println!("== {seat} (open={open}, blocked={}) ==", blocked.len());
                for l in &blocked {
                    let t = l.trim();
                    // first line of the item + any BLOCKED marker, trimmed to 110 cols
                    let snippet: String = t.chars().take(110).collect();
                    println!("  {snippet}");
                }
                any = true;
            }
            if any {
                let total: i64 = entries.iter().map(|(_, b)| b).sum();
                println!(
                    "\n{} seat(s), {} blocked item(s). Resolve one (attach / provide creds / approve), then clear its marker — the scheduler picks it up automatically.",
                    entries.len(),
                    total
                );
            } else {
                println!("no blocked items anywhere");
            }
        }
        Some("resources") => {
            let c = ledger::open()?;
            resources::init(&c).context("init resources table")?;
            match args.get(2).map(String::as_str) {
                Some("probe") => {
                    // fleetd resources probe [host...] — default sweep: the
                    // resource registry (local/work-runner/openclaw/imac +
                    // shanghai-pve). OS routing: registry hosts carry their
                    // syntax (Windows boxes go through the PowerShell file
                    // channel); config hosts fall back to their os field.
                    let hosts: Vec<String> = match args.get(3) {
                        Some(_) => args[3..].to_vec(),
                        None => probe::registry_hosts(),
                    };
                    for h in &hosts {
                        if h == probe::PVE_HOST {
                            let (state, detail) = probe::probe_pve(&c, h)?;
                            println!("{h}: vm:pve={detail} [{}]", state.as_str());
                            continue;
                        }
                        let os = probe::FLEET_HOSTS
                            .iter()
                            .find(|(n, _)| n == h)
                            .map(|(_, os)| *os)
                            .or_else(|| {
                                cfg.as_ref()?.hosts.iter()
                                    .find(|x| &x.name == h)
                                    .and_then(|x| probe::HostOs::from_config(&x.os))
                            })
                            .unwrap_or(probe::HostOs::Linux);
                        let (t, d) = probe::probe_all(&c, h, os)?;
                        println!("{h}: tools={t} devices={d}");
                    }
                }
                Some("profile") => {
                    // fleetd resources profile <host> [--fresh] | profile --all
                    // (RES-DISCOVER-001): one command, one host capability
                    // profile — hardware, compilers, runtimes, apps, package
                    // managers, LLM gateways. Cache keyed on the resource-row
                    // signature; --fresh forces a re-probe.
                    let fresh = args.iter().any(|a| a == "--fresh");
                    let hosts: Vec<String> = if args.iter().any(|a| a == "--all") {
                        probe::registry_hosts()
                    } else {
                        let h = args
                            .get(3)
                            .filter(|a| a.as_str() != "--fresh")
                            .context("usage: fleetd resources profile <host>|--all [--fresh]")?;
                        vec![h.clone()]
                    };
                    for h in &hosts {
                        let os = probe::FLEET_HOSTS
                            .iter()
                            .find(|(n, _)| n == h)
                            .map(|(_, os)| *os)
                            .or_else(|| {
                                cfg.as_ref()?.hosts.iter()
                                    .find(|x| &x.name == h)
                                    .and_then(|x| probe::HostOs::from_config(&x.os))
                            })
                            .unwrap_or(probe::HostOs::Linux);
                        let (p, from_cache) = discover::profile_face(&c, h, os, fresh)?;
                        let source = if from_cache { "cached" } else { "fresh" };
                        println!("=== {h} capability profile [{source}] ===");
                        println!("{}", discover::render_profile(&p));
                        println!("{}", serde_json::to_string(&p)?);
                    }
                }
                Some("list") => {
                    // fleetd resources list [kind] [host] — or `list <host>`
                    // for all kinds of one host. RES-CAPS-001: caps column
                    // renders alongside the facts (JSON array, '[]' = none).
                    let (kind, host) =
                        match args.get(3).and_then(|k| resources::ResourceKind::from_str(k)) {
                            Some(k) => (Some(k), args.get(4).map(String::as_str)),
                            None => (None, args.get(3).map(String::as_str)),
                        };
                    let rows = resources::query(&c, kind, host)?;
                    println!("{:<10} {:<12} {:<22} {:<10} {:<8} {:<28} {}", "kind", "host", "name", "state", "holder", "caps", "detail");
                    for r in rows {
                        println!("{:<10} {:<12} {:<22} {:<10} {:<8} {:<28} {}", r.kind, r.host, r.name, r.state, r.holder, r.caps, r.detail);
                    }
                }
                Some("query") => {
                    // RES-CAPS-001: `query --caps android-real[,ios-sign]`
                    // lists every row covering ALL tokens; without --caps
                    // the original <host> <name> exact lookup still works.
                    if let Some(caps_flag) = args.iter().position(|a| a == "--caps") {
                        let spec = args
                            .get(caps_flag + 1)
                            .context("usage: fleetd resources query --caps <cap[,cap...]>")?;
                        let caps: Vec<String> = spec
                            .split([',', '，'])
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect();
                        anyhow::ensure!(!caps.is_empty(), "--caps needs at least one token");
                        let rows = resources::query_by_caps(&c, &caps)?;
                        if rows.is_empty() {
                            println!("(no resource covers all caps: {})", caps.join(", "));
                        }
                        for r in rows {
                            println!(
                                "{}/{} {}: state={} holder={} caps={} detail={}",
                                r.host, r.name, r.kind, r.state, r.holder, r.caps, r.detail
                            );
                        }
                    } else {
                    let host = args.get(3).context("usage: fleetd resources query <host> <name>")?;
                    let name = args.get(4).context("usage: fleetd resources query <host> <name>")?;
                    let rows = resources::query(&c, None, Some(host))?;
                    match rows.iter().find(|r| r.name.as_str() == name.as_str()) {
                        Some(r) => println!(
                            "{} {host}/{name} state={} holder={} caps={} detail={}",
                            r.kind, r.state, r.holder, r.caps, r.detail
                        ),
                        None => anyhow::bail!("{host}/{name}: not found (run `fleetd resources probe {host}` first?)"),
                    }
                    }
                }
                Some("register") => {
                    // RES-CAPS-001: human registration for caps the probes
                    // cannot discover (iOS signing rigs, purpose-assigned
                    // test phones, VM roles). Upsert touches detail/caps
                    // only — existing occupancy is never disturbed.
                    let flag = |name: &str| -> Option<String> {
                        args.iter()
                            .position(|a| a == name)
                            .and_then(|i| args.get(i + 1))
                            .map(String::clone)
                            .filter(|v| !v.is_empty())
                    };
                    let kind = flag("--kind").context("usage: fleetd resources register --kind device --host H --name N [--caps a,b] [--detail ...]")?;
                    let kind = resources::ResourceKind::from_str(&kind)
                        .with_context(|| format!("unknown --kind `{kind}` (host|tool|device|vm)"))?;
                    let host = flag("--host").context("--host is required")?;
                    let name = flag("--name").context("--name is required")?;
                    let caps: Vec<String> = flag("--caps")
                        .map(|spec| {
                            spec.split([',', '，'])
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default();
                    let detail = flag("--detail").unwrap_or_else(|| "manual registration".into());
                    resources::register_caps(&c, kind, &host, &name, &detail, &caps)?;
                    println!(
                        "REGISTERED {}/{}/{} caps=[{}]",
                        kind.as_str(),
                        host,
                        name,
                        caps.join(",")
                    );
                }
                Some("summary") => {
                    // fleetd resources summary — one line per host
                    // (FLEETD-RES-002): tools=N docker=online(29.7.2)
                    // carrier=native-linux vm:pve=2vm+2lxc
                    let rows = resources::query(&c, None, None)?;
                    if rows.is_empty() {
                        println!("(no resources recorded — run `fleetd resources probe`)");
                    }
                    for s in resources::summarize(&rows) {
                        println!(
                            "{}: tools={} docker={} podman={} carrier={} vm:pve={}",
                            s.host,
                            s.tools,
                            s.docker.as_deref().unwrap_or("-"),
                            s.podman.as_deref().unwrap_or("-"),
                            s.carrier.as_deref().unwrap_or("-"),
                            s.vm.as_deref().unwrap_or("-")
                        );
                    }
                }
                Some("claim") => {
                    let host = args.get(3).context("usage: fleetd resources claim <host> <device> <holder>")?;
                    let dev = args.get(4).context("usage: fleetd resources claim <host> <device> <holder>")?;
                    let holder = args.get(5).context("usage: fleetd resources claim <host> <device> <holder>")?;
                    let ok = resources::claim_device(&c, host, dev, holder)?;
                    println!("{host}/{dev}: {}", if ok { "claimed" } else { "NOT claimable (busy/offline/missing)" });
                }
                Some("release") => {
                    let host = args.get(3).context("usage: fleetd resources release <host> <device>")?;
                    let dev = args.get(4).context("usage: fleetd resources release <host> <device>")?;
                    let ok = resources::release_device(&c, host, dev)?;
                    println!("{host}/{dev}: {}", if ok { "released" } else { "not found" });
                }
                _ => println!("fleetd resources: probe [host...] | profile <host>|--all [--fresh] | list [kind|host] [host] | query <host> <name> | query --caps <cap[,cap...]> | register --kind K --host H --name N [--caps a,b] [--detail ...] | summary | claim <host> <device> <holder> | release <host> <device>"),
            }
        }
        // --- MCP server for coding agents (stdio) ---
        Some("mcp") => {
            // MCP-SCHEMA-STALE: list the running servers older than the
            // ledger instead of serving.
            if args.get(2).map(String::as_str) == Some("stale") {
                let self_version = scheduler::selfupdate::version_string()
                    .strip_prefix("fleetd ")
                    .unwrap_or("?")
                    .to_string();
                let code = mcp::stale::run_report(&self_version)?;
                std::process::exit(code);
            }
            // TOOLFACE-001: per-seat registration view of the fleetd MCP
            // server. Diagnostic face like `stale` — it must run even on a
            // binary the ledger would call stale, so it sits before the
            // startup probe below.
            if args.get(2).map(String::as_str) == Some("list") {
                let code = mcp::registered::run_list()?;
                std::process::exit(code);
            }
            // Startup probe (MCP-SCHEMA-STALE): a server older than the
            // ledger would fail every call — say so and exit instead of
            // serving. Its binary was frozen at start; only a restart on the
            // current binary fixes it.
            if let Err(hint) = mcp_server::stale_at_startup() {
                eprintln!("{hint}");
                std::process::exit(mcp_server::STALE_EXIT_CODE);
            }
            // blocks until the client disconnects; needs an async runtime
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(mcp_server::run_stdio())?;
        }
        // Schema this binary supports (MCP-SCHEMA-STALE): one integer, the
        // face `fleetd mcp stale` probes running servers with.
        Some("schema") => println!("{}", ledger::SCHEMA_VERSION),
        // --- init / bootstrap ---
        Some("init") => {
            let c = ledger::open()?;
            println!(
                "fleetd ledger initialized at {}",
                ledger::db_path().display()
            );
            let n: i64 = c
                .query_row("SELECT COUNT(*) FROM dispatches", [], |r| r.get(0))
                .unwrap_or(0);
            println!(
                "dispatches={n} seats={}",
                c.query_row("SELECT COUNT(*) FROM seats", [], |r| r.get(0))
                    .unwrap_or(0)
            );
        }
        Some("machines") => machines(cfg.as_ref().context("config required")?)?,
        Some("iroh") => iroh_cli(&args, cfg.as_ref())?,
        Some("cleanup") => {
            // `cleanup targets` is the workspaces build-artifact face
            // (EXECUTOR-002); it needs no fleet.toml. The rest is the
            // per-host scratch sweep.
            if args.iter().any(|a| a == "targets") {
                cleanup_targets(&args)?;
            } else {
                cleanup(cfg.as_ref().context("config required")?)?;
            }
        }
        // CLI-002: registered dispatch callbacks (sidecar files under
        // ~/.fleetd/callbacks/), one line per seat, for reconciliation.
        Some("callback") => {
            let rows = scheduler::callback::list();
            if rows.is_empty() {
                println!("no callbacks registered");
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            for r in rows {
                println!(
                    "{} {:>7}s ago  {}  via {}  {}",
                    r.seat,
                    (now - r.registered_at).max(0),
                    r.url,
                    r.source,
                    r.task.as_deref().unwrap_or("")
                );
            }
        }
        // VAULT-001: the credential seam. `cred check` resolves a reference
        // and prints backend, length and a sha256 prefix (never the value);
        // `cred resolve` prints the value, for `$(…)`. The backend is the
        // box's `FLEETD_CRED_BACKEND` (persona | file). One ledger row per
        // call, reference + backend in it, never the value.
        Some("cred") => {
            cred_face(&args[2..])?;
        }
        Some("dispatch") => {
            // Natural-language dispatch: fleetd dispatch "fix the kode login timeout"
            // — resolves repo by fuzzy match over /home/cui/workspaces (name +
            // todo content), picks an idle seat on the resolved repo, fires.
            // No IDs, no file paths — the user speaks, fleetd finds the target.
            // `--callback <url>` (CLI-002) rides along and is not part of the task.
            let (nl_parts, callback) = split_callback_flag(&args[2..])?;
            let nl = nl_parts.join(" ");
            anyhow::ensure!(
                !nl.is_empty(),
                "usage: fleetd dispatch \"自然语言任务描述\" [--callback <url>]"
            );
            let c = ledger::open()?;
            let root = std::path::Path::new("/home/cui/workspaces");
            // score every workspace dir against the description (name tokens + todo hits)
            let mut scored: Vec<(i64, String)> = Vec::new();
            let nl_low = nl.to_lowercase();
            let tokens: Vec<&str> = nl_low
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .filter(|t| t.len() >= 2)
                .collect();
            let rd = std::fs::read_dir(root)?;
            for e in rd {
                let e = e?;
                if !e.file_type()?.is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_lowercase();
                let mut score = 0i64;
                for t in &tokens {
                    // Exact workspace-name match dominates: a worktree copy
                    // (e.g. pentimento-ui) has a bigger todo and would win on
                    // raw token frequency, but the user naming a repo means
                    // that repo, not its double.
                    if name == *t {
                        score += 1000;
                    } else if name.contains(t) {
                        score += 10;
                    }
                }
                let todo = e.path().join("todo.md");
                let todo = if todo.exists() {
                    todo
                } else {
                    let t2 = e.path().join("TODO.md");
                    if t2.exists() {
                        t2
                    } else {
                        if score > 0 {
                            scored.push((score, e.file_name().to_string_lossy().to_string()));
                        }
                        continue;
                    }
                };
                let body = std::fs::read_to_string(&todo)
                    .unwrap_or_default()
                    .to_lowercase();
                for t in &tokens {
                    // count token hits inside the todo body (capped to avoid flood)
                    let hits = body.matches(t).count().min(20) as i64;
                    score += hits;
                }
                if score > 0 {
                    scored.push((score, e.file_name().to_string_lossy().to_string()));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0));
            let (top_score, seat_dir) = scored
                .first()
                .cloned()
                .context("no workspace matched the description; name the repo explicitly")?;
            let runner = scored
                .get(1)
                .filter(|(s, _)| *s >= top_score / 2)
                .map(|(_, n)| n.as_str());
            match runner {
                Some(r) => println!("match: {seat_dir} (also near: {r})"),
                None => println!("match: {seat_dir}"),
            }
            // fire the natural-language task itself (seat fire handles tmux paste)
            let task = nl.clone();
            let has = std::process::Command::new("tmux")
                .args(["has-session", "-t", &seat_dir])
                .output()?
                .status
                .success();
            if !has {
                anyhow::bail!("{seat_dir}: NO_SESSION — cannot deliver");
            }
            if ledger::is_disabled(&c, &seat_dir)? {
                anyhow::bail!("{seat_dir} is GATED — fleetd seat enable {seat_dir} first");
            }
            let text = format!(
                "{task} (fleetd dispatch {})",
                chrono::Local::now().format("%Y-%m-%d %H:%M")
            );
            let mut paste = std::process::Command::new("tmux")
                .args(["load-buffer", "-b", "fleetd-fire", "-"])
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = paste.stdin.take() {
                use std::io::Write;
                stdin.write_all(text.as_bytes())?;
            }
            let _ = paste.wait();
            let _ = std::process::Command::new("tmux")
                .args(["paste-buffer", "-b", "fleetd-fire", "-t", &seat_dir, "-p"])
                .output()?;
            std::thread::sleep(std::time::Duration::from_secs(2));
            let cap = std::process::Command::new("tmux")
                .args(["capture-pane", "-p", "-S", "-30", "-t", &seat_dir])
                .output()?;
            let body = String::from_utf8_lossy(&cap.stdout);
            let delivered = body.contains(&task);
            let _ = std::process::Command::new("tmux")
                .args(["send-keys", "-t", &seat_dir, "Enter"])
                .output()?;
            ledger::record_dispatch(&c, &seat_dir, &task, None)?;
            if let Some(url) = callback.as_deref() {
                let r = scheduler::callback::register(&seat_dir, url, "dispatch", Some(&task))?;
                println!(
                    "CALLBACK {seat_dir} -> {} (fires once on the seat's next stop)",
                    r.url
                );
            }
            println!(
                "{seat_dir} | {}",
                if delivered {
                    "DELIVERED"
                } else {
                    "PASTED (verify fold)"
                }
            );
        }
        Some("dispatch-file") => {
            let task_file = args
                .get(2)
                .context("usage: fleetd dispatch-file <task.md> <repo> [--force] [--headless] [--callback <url>]")?;
            let repo = args
                .get(3)
                .context("usage: fleetd dispatch-file <task.md> <repo> [--force] [--headless] [--callback <url>]")?;
            // `--callback <url>` (CLI-002): the seat's next terminal event is
            // POSTed there once. The seat is the workspace dir name, which is
            // the repo name under the seat=workspace-dir convention.
            let (_, callback) = split_callback_flag(&args[4..])?;
            // --headless: new structured channel (2026-11-27). Spawns one
            // `claude -p` process on the picked host, streams JSONL events to
            // /tmp/fleetd-runs/<id>/, outcome read from the event file.
            if args.iter().any(|a| a == "--headless") {
                anyhow::ensure!(
                    callback.is_none(),
                    "--callback needs a seat dispatch: a --headless run has no seat, so no Stop event would ever fire it (poll `fleetd watch` instead)"
                );
                // --agent claude|codex|opencode (default claude)
                let kind = args
                    .iter()
                    .position(|a| a == "--agent")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
                    .unwrap_or("claude");
                let _ = repo; // reserved: repo binding for the run workspace
                let run_id = format!(
                    "{}-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    &task_file
                        .rsplit('/')
                        .next()
                        .unwrap_or("task")
                        .trim_end_matches(".md")
                );
                let host = "local"; // step 1: local runs; remote pick lands with step 2
                headless::launch(host, kind, &run_id, task_file, "bypassPermissions")
                    .context("headless launch failed")?;
                // Wait for the protocol-level ack (agent start marker) before
                // declaring delivery — no screen scraping.
                let mut delivered = false;
                for _ in 0..30 {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    if headless::confirm_start(host, kind, &run_id) {
                        delivered = true;
                        break;
                    }
                }
                let ledger_c = ledger::open()?;
                ledger::record_dispatch(&ledger_c, &format!("headless-{kind}"), &run_id, None)?;
                // claude writes its session id, codex/opencode a JSONL stream.
                let out_file = headless::spec_for(kind).map_or("stream.jsonl", |s| s.out_file);
                println!(
                    "HEADLESS {kind}/{run_id} | {} | stream: /tmp/fleetd-runs/{run_id}/{out_file}",
                    if delivered {
                        "DELIVERED"
                    } else {
                        "NO-INIT (poll: fleetd watch)"
                    }
                );
            } else {
                // BOARD-R4: --force passes the same-repo double-run gate.
                let force = args.iter().any(|a| a == "--force");
                dispatch(
                    cfg.as_ref().context("config required")?,
                    task_file,
                    repo,
                    &[],
                    &std::collections::HashMap::new(),
                    force,
                )?;
                if let Some(url) = callback.as_deref() {
                    let first_line = std::fs::read_to_string(task_file)
                        .ok()
                        .and_then(|t| t.lines().find(|l| !l.trim().is_empty()).map(str::to_string));
                    let r = scheduler::callback::register(
                        repo,
                        url,
                        "dispatch-file",
                        first_line.as_deref(),
                    )?;
                    println!(
                        "CALLBACK {repo} -> {} (fires once on the seat's next stop)",
                        r.url
                    );
                }
            }
        }
        // --- relay F2: queue pull-dispatch + agent liveness ---
        Some("relay") => match args.get(2).map(String::as_str) {
            Some("queue") => {
                let seat = args
                    .get(3)
                    .context("usage: fleetd relay queue <seat> <task.md> <repo>")?;
                let task_file = args
                    .get(4)
                    .context("usage: fleetd relay queue <seat> <task.md> <repo>")?;
                let repo = args
                    .get(5)
                    .context("usage: fleetd relay queue <seat> <task.md> <repo>")?;
                let id = relay::forward::queue_pull(seat, task_file, repo)?;
                println!("queued pull id={id} seat={seat} (delivered on next heartbeat)");
            }
            Some("alive") => {
                for (seat, ts) in relay::relay::alive_since(15)? {
                    println!("{seat} last-heartbeat {ts}s-epoch");
                }
            }
            Some("exec") => {
                // AGENT-F2: a typed exec request rides the pull exchange —
                // the ship's agent claims it on a heartbeat, runs it
                // bounded, and answers with structured JSON.
                // fleetd relay exec <seat> [--workdir D] [--timeout S]
                //   [--collect p1,p2] -- <cmd...>
                let mut it = args.iter().skip(3);
                let seat = it
                    .next()
                    .context("usage: fleetd relay exec <seat> -- <cmd...>")?
                    .clone();
                let mut workdir = String::new();
                let mut timeout: u64 = 120;
                let mut collect: Vec<String> = Vec::new();
                let mut cmd: Vec<String> = Vec::new();
                while let Some(a) = it.next() {
                    match a.as_str() {
                        "--workdir" => {
                            workdir = it.next().context("--workdir needs a value")?.clone()
                        }
                        "--timeout" => {
                            timeout = it
                                .next()
                                .context("--timeout needs a value")?
                                .parse()
                                .context("--timeout takes seconds")?
                        }
                        "--collect" => {
                            collect = it
                                .next()
                                .context("--collect needs a value")?
                                .split(',')
                                .map(String::from)
                                .collect()
                        }
                        "--" => {
                            cmd = it.cloned().collect();
                            break;
                        }
                        other => {
                            // Flags done: the rest is the command.
                            cmd.push(other.to_string());
                            cmd.extend(it.cloned());
                            break;
                        }
                    }
                }
                anyhow::ensure!(
                    !cmd.is_empty(),
                    "usage: fleetd relay exec <seat> [--workdir D] [--timeout S] [--collect p1,p2] -- <cmd...>"
                );
                let id = relay::forward::queue_exec(
                    &seat,
                    &relay::ExecRequest {
                        cmd: cmd.join(" "),
                        workdir,
                        timeout_secs: timeout,
                        collect,
                    },
                )?;
                println!(
                    "queued exec id={id} seat={seat} (delivered on next heartbeat; answer lands in `fleetd relay tasks`)"
                );
            }
            Some("tasks") => {
                // AGENT-F2: the relay task table — id, seat, state, and the
                // exec answer JSON once it has landed.
                let seat = args.get(3).map(String::as_str);
                let c = ledger::open()?;
                let mut stmt = c.prepare(
                    "SELECT id, host, state, result, created_at FROM tasks
                     WHERE (?1 IS NULL OR host = ?1)
                     ORDER BY created_at DESC LIMIT 30",
                )?;
                let rows = stmt.query_map(
                    rusqlite::params![seat],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )?;
                for row in rows {
                    let (id, host, state, result, created) = row?;
                    println!(
                        "{id} {host} {state} created={created}{}",
                        result
                            .map(|r| format!(" result={r}"))
                            .unwrap_or_default()
                    );
                }
            }
            _ => println!(
                "usage: fleetd relay queue <seat> <task.md> <repo> | relay exec <seat> -- <cmd...> | relay tasks [seat] | relay alive"
            ),
        },
        // --- self service registration (per-OS native mechanism) ---
        Some("service") => {
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "fleetd".into());
            match args.get(2).map(String::as_str) {
                Some("start") | Some("stop") => {
                    let verb = args.get(2).map(String::as_str).unwrap();
                    match service::detect() {
                        service::Platform::Windows => {
                            let r = Command::new("cmd")
                                .args(["/c", &format!("sc {} FleetD", verb)])
                                .output()?;
                            println!("windows: sc {} FleetD → {}", verb, r.status.success());
                        }
                        service::Platform::Linux => {
                            let r = Command::new("systemctl")
                                .args(["--user", verb, "fleetd"])
                                .output()?;
                            println!("linux: systemctl --user {} → {}", verb, r.status.success());
                        }
                        service::Platform::Macos => {
                            let verb_launch = if verb == "start" { "load" } else { "unload" };
                            let plist = format!(
                                "{}/Library/LaunchAgents/ai.fleetd.plist",
                                std::env::var("HOME").unwrap_or_default()
                            );
                            let r = Command::new("launchctl")
                                .args([verb_launch, &plist])
                                .output()?;
                            println!("macos: launchctl {} → {}", verb_launch, r.status.success());
                        }
                    }
                }
                Some("status") => match service::detect() {
                    service::Platform::Windows => {
                        let r = Command::new("cmd")
                            .args(["/c", "sc query FleetD"])
                            .output()?;
                        print!("{}", String::from_utf8_lossy(&r.stdout));
                    }
                    _ => {
                        let r = Command::new("systemctl")
                            .args(["--user", "status", "fleetd"])
                            .output()?;
                        print!("{}", String::from_utf8_lossy(&r.stdout));
                    }
                },
                Some("install") | Some("uninstall") => {
                    let uninstall = args.get(2).map(String::as_str) == Some("uninstall");
                    match service::detect() {
                        service::Platform::Linux => {
                            let unit_path = format!(
                                "{}/.config/systemd/user/fleetd.service",
                                std::env::var("HOME").unwrap_or_default()
                            );
                            if uninstall {
                                let _ = Command::new("systemctl")
                                    .args(["--user", "stop", "fleetd"])
                                    .output();
                                let _ = std::fs::remove_file(&unit_path);
                                let _ = Command::new("systemctl")
                                    .args(["--user", "daemon-reload"])
                                    .output();
                                println!("linux: unit removed");
                            } else {
                                std::fs::create_dir_all(
                                    std::path::Path::new(&unit_path).parent().unwrap(),
                                )?;
                                std::fs::write(&unit_path, service::systemd_unit(&exe))?;
                                let _ = Command::new("systemctl")
                                    .args(["--user", "daemon-reload"])
                                    .output();
                                let en = Command::new("systemctl")
                                    .args(["--user", "enable", "--now", "fleetd"])
                                    .output()?;
                                println!(
                                    "linux: unit written to {unit_path}, enable --now = {}",
                                    en.status.success()
                                );
                            }
                        }
                        service::Platform::Windows => {
                            // Real SCM service + a separate tray ONLOGON task.
                            if uninstall {
                                let _ = Command::new("cmd").args(["/c", "sc stop FleetD"]).output();
                                let _ = Command::new("cmd")
                                    .args(["/c", "sc delete FleetD"])
                                    .output();
                                let _ = Command::new("schtasks")
                                    .args(["/Delete", "/TN", "FleetDTray", "/F"])
                                    .output();
                                println!("windows: service deleted");
                            } else {
                                for c in service::windows_commands(&exe) {
                                    let _ = Command::new("cmd").args(["/c", &c]).output();
                                }
                                println!("windows: SCM service created+started, tray ONLOGON task registered");
                            }
                        }
                        service::Platform::Macos => {
                            let plist = format!(
                                "{}/Library/LaunchAgents/ai.fleetd.plist",
                                std::env::var("HOME").unwrap_or_default()
                            );
                            if uninstall {
                                let _ = Command::new("launchctl").args(["unload", &plist]).output();
                                let _ = std::fs::remove_file(&plist);
                                println!("macos: plist unloaded+removed");
                            } else {
                                std::fs::create_dir_all(
                                    std::path::Path::new(&plist).parent().unwrap(),
                                )?;
                                std::fs::write(&plist, service::launchd_plist(&exe))?;
                                let l =
                                    Command::new("launchctl").args(["load", &plist]).output()?;
                                println!("macos: plist loaded = {}", l.status.success());
                            }
                        }
                    }
                }
                _ => {
                    println!("usage: fleetd service install|uninstall|start|stop|status");
                }
            }
        }
        // --- agent toolchain lifecycle: install/inventory across hosts ---
        Some("tools") => match args.get(2).map(String::as_str) {
            Some("list") => {
                let hosts = ["local", "work-runner", "imac"];
                for t in [
                    tools::Tool::Claude,
                    tools::Tool::Codex,
                    tools::Tool::Opencode,
                ] {
                    println!("{}:", t.name());
                    for (h, v) in tools::inventory(&hosts, t) {
                        println!("  {h:<14} {v}");
                    }
                }
            }
            Some("install") => {
                let agent = args.get(3).context(
                    "usage: fleetd tools install <claude|codex|opencode> [--host <alias>]",
                )?;
                let tool = tools::Tool::from_str(agent)
                    .context("unknown agent; supported: claude codex opencode")?;
                let host = args
                    .iter()
                    .position(|a| a == "--host")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
                    .unwrap_or("local");
                let os = host_os(&host);
                println!(
                    "installing {} on {host} (official installer, os={os})...",
                    tool.name()
                );
                match tools::install(host, tool, &os) {
                    Ok(v) => {
                        println!("OK: {} now {v}", tool.name());
                        // TOOLS-CONFIG-001: auto-configure right after a
                        // proven install — the section must exist in
                        // fleet.toml, else this is a silent skip.
                        auto_configure(&host, &os, tool);
                    }
                    Err(e) => anyhow::bail!("install failed: {e}"),
                }
            }
            Some("configure") => {
                let agent = args
                    .get(3)
                    .context("usage: fleetd tools configure <claude|codex> [--host <alias>]")?;
                let tool = tools::Tool::from_str(agent)
                    .context("unknown agent; supported: claude codex")?;
                let host = args
                    .iter()
                    .position(|a| a == "--host")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
                    .unwrap_or("local");
                let os = host_os(&host);
                match tools::config_body(&FleetConfig::load(None)?, tool) {
                    Some(body) => match tools::configure(host, tool, &os, &body) {
                        Ok(s) => println!("CONFIG: {s}"),
                        Err(e) => anyhow::bail!("configure failed: {e}"),
                    },
                    None => println!(
                        "no [tools-config.{}] section in fleet.toml; nothing to configure",
                        tool.name()
                    ),
                }
            }
            Some("config") => match args.get(3).map(String::as_str) {
                // VAULT-002: the distribution face — flagship pulls the
                // named persona items, seals each to the ship's registered
                // public half, and queues the sealed batch on the pull
                // exchange. Default off: nothing moves without this exact
                // command naming both a scope and at least one ref.
                Some("sync") => {
                    let usage = "usage: fleetd tools config sync --scope <ship> --ref IDENTITY/ITEM/FIELD [--ref ...]";
                    let scope = args
                        .iter()
                        .position(|a| a == "--scope")
                        .and_then(|i| args.get(i + 1))
                        .map(String::as_str)
                        .context(usage)?;
                    let refs: Vec<String> = args
                        .iter()
                        .enumerate()
                        .filter(|(_, a)| a.as_str() == "--ref")
                        .filter_map(|(i, _)| args.get(i + 1).cloned())
                        .collect();
                    anyhow::ensure!(!refs.is_empty(), "{usage} (at least one --ref)");
                    let pubkey_hex = register::registry::agent_pubkey(scope)?
                        .context(format!(
                            "ship {scope} has no registered agent key yet — it registers on its first heartbeat; run the ship's agent first"
                        ))?;
                    let pk = vault::seal::pubkey_from_hex(&pubkey_hex)
                        .context("registered agent key is malformed")?;
                    let provider = vault::from_env().context("no credential backend")?;
                    let mut items = Vec::with_capacity(refs.len());
                    for raw in &refs {
                        let r = fleetd_core::cred::SecretRef::parse(raw)?;
                        let secret = provider.fetch(&r)?;
                        // Seal, then drop the plaintext: `Secret` zeroes on
                        // drop and nothing here prints or persists it — the
                        // ledger only ever sees the sealed batch.
                        let sealed =
                            vault::seal::seal_b64(&pk, secret.expose().as_bytes())?;
                        items.push(relay::SecretItem {
                            reference: raw.clone(),
                            sealed,
                        });
                    }
                    let id = relay::queue_secret(scope, &items)?;
                    let names: Vec<&str> = refs.iter().map(String::as_str).collect();
                    println!(
                        "queued secret sync id={id} scope={scope} items={} refs=[{}] (sealed to {scope}'s key; delivered on the next heartbeat)",
                        items.len(),
                        names.join(", ")
                    );
                }
                _ => {
                    println!("usage: fleetd tools config sync --scope <ship> --ref IDENTITY/ITEM/FIELD [--ref ...]");
                }
            },
            _ => {
                println!(
                    "usage: fleetd tools list | tools install <agent> [--host <alias>] | tools configure <claude|codex> [--host <alias>] | tools config sync --scope <ship> --ref <IDENTITY/ITEM/FIELD>"
                );
            }
        },
        // --- package-manager plane (PM-001): detect / source report /
        // mirror switch with backup+restore. Reads and writes CONFIG only. ---
        Some("pkgmgr") => match args.get(2).map(String::as_str) {
            Some("detect") => {
                let host = args
                    .iter()
                    .position(|a| a == "--host")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
                    .unwrap_or("local");
                let os = host_os(host);
                let fresh = args.iter().any(|a| a == "--fresh");
                let mgrs = if fresh {
                    pkgmgr::detect(&os, |cmd| run_pkgmgr_cmd(host, cmd)).map_err(anyhow::Error::msg)?
                } else {
                    // probe-face reuse: the discovery sweep already stores
                    // pkg:* facts as resource rows; detection reads them
                    // (zero remote traffic). Refresh with resources probe.
                    let c = Connection::open(ledger::db_path())?;
                    let rows = resources::query(&c, Some(resources::ResourceKind::Tool), Some(host))?;
                    let pkg_rows: Vec<(String, String)> = rows
                        .iter()
                        .filter(|r| r.name.starts_with("pkg:"))
                        .map(|r| (r.name.clone(), r.detail.clone()))
                        .collect();
                    pkgmgr::detect::from_rows(&os, &pkg_rows)
                };
                println!("{} (os={os}):", if fresh { "detected fresh" } else { "detected (probe cache)" });
                for m in &mgrs {
                    println!(
                        "  {:<9} {:<24} {}",
                        m.name,
                        if m.present { &m.version } else { "not installed" },
                        if m.present { "present" } else { "missing" }
                    );
                }
            }
            Some("sources") => {
                let host = args
                    .iter()
                    .position(|a| a == "--host")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
                    .unwrap_or("local");
                let os = host_os(host);
                let record = args.iter().any(|a| a == "--record");
                let reports = pkgmgr::detect_and_report(&os, |cmd| run_pkgmgr_cmd(host, cmd)).map_err(anyhow::Error::msg)?;
                println!("pkg sources on {host} (os={os}):");
                println!("  {:<9} {:<50} {:<8} {}", "mgr", "current_source", "mirror", "latency_ms");
                for r in &reports {
                    println!(
                        "  {:<9} {:<50} {:<8} {}",
                        r.mgr,
                        truncate(&r.current_source, 50),
                        if r.is_mirror { "yes" } else { "no" },
                        match r.latency_ms {
                            Some(ms) => ms.to_string(),
                            None => "-".into(),
                        }
                    );
                }
                if record {
                    let c = Connection::open(ledger::db_path())?;
                    let n = pkgmgr::setsource::record(&c, host, &reports)?;
                    println!("recorded {n} pkg_source rows into resources");
                }
            }
            Some("set-source") => {
                let flag_host = args
                    .iter()
                    .position(|a| a == "--host")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str);
                // positionals after the subcommand, flags dropped:
                // positional form [host, mgr, mirror] / flag form [mgr, mirror]
                let mut pos = args
                    .iter()
                    .skip(3)
                    .map(String::as_str)
                    .filter(|a| !a.starts_with('-') && Some(*a) != flag_host)
                    .collect::<Vec<_>>();
                let host = flag_host.or_else(|| pos.first().copied()).unwrap_or("local");
                if flag_host.is_none() {
                    pos.remove(0); // positional form consumed the host slot
                }
                let os = host_os(host);
                let restore = args.iter().any(|a| a == "--restore");
                let mgr = pos.first().copied().context(
                    "usage: fleetd pkgmgr set-source <host> <mgr> <mirror> | set-source <host> <mgr> --restore",
                )?;
                let summary = if restore {
                    pkgmgr::setsource::apply_restore(&os, mgr, |cmd| run_pkgmgr_cmd(host, cmd)).map_err(anyhow::Error::msg)?
                } else {
                    let mirror = pos.get(1).copied().context("mirror name required (e.g. npmmirror, tsinghua, rsproxy); use --restore to roll back")?;
                    pkgmgr::setsource::apply_set_source(&os, mgr, mirror, |cmd| run_pkgmgr_cmd(host, cmd)).map_err(anyhow::Error::msg)?
                };
                println!("SET: {summary}");
            }
            _ => {
                println!(
                    "usage: fleetd pkgmgr detect [--host <alias>] [--fresh] | pkgmgr sources [--host <alias>] [--record] | pkgmgr set-source <host> <mgr> <mirror> | pkgmgr set-source <host> <mgr> --restore"
                );
            }
        },
        // --- headless run observability: tail the event stream ---
        Some("watch") => {
            let run_id = args
                .get(2)
                .context("usage: fleetd watch <run-id> [--host <alias>] [lines]")?;
            let host = args
                .iter()
                .position(|a| a == "--host")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str)
                .unwrap_or("local");
            let lines: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(20);
            let kind = args
                .iter()
                .position(|a| a == "--agent")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str)
                .unwrap_or("claude");
            match headless::poll_state(host, kind, run_id) {
                headless::RunState::Finished(sub) => println!("state: FINISHED result={sub}"),
                headless::RunState::Working => println!("state: WORKING"),
                headless::RunState::NotStarted => println!("state: NOT-STARTED"),
            }
            print!("{}", headless::tail(host, run_id, lines));
        }
        // --- event plane (completion callbacks) ---
        Some("event") => {
            // fleetd event <seat> — body from stdin (JSON) or minimal fallback
            let seat = args.get(2).context("usage: fleetd event <seat>")?.clone();
            let mut raw = String::new();
            std::io::stdin().read_to_string(&mut raw)?;
            let body = if raw.trim().is_empty() {
                format!(r#"{{"seat":"{seat}"}}"#)
            } else {
                raw
            };
            let verdict = events::ingest(&body)?;
            println!("{seat} -> {verdict}");
        }
        // --- attach face (FLEETD-ATTACH-001): access orchestration only —
        // never proxy raw terminal streams (docs/agent-support.md §4.1).
        Some("attach") => {
            // fleetd attach <seat|run-id>
            // fleetd attach --snapshot <seat>
            // fleetd attach --tail <seat> [-n LINES]
            match args.get(2).map(String::as_str) {
                Some("--snapshot") => {
                    let seat = args
                        .get(3)
                        .context("usage: fleetd attach --snapshot <seat>")?;
                    let text = scheduler::attach::snapshot(seat)
                        .with_context(|| format!("seat {seat}: no live tmux session"))?;
                    print!("{text}");
                }
                Some("--tail") => {
                    let seat = args
                        .get(3)
                        .context("usage: fleetd attach --tail <seat> [-n LINES]")?;
                    let n = args
                        .iter()
                        .position(|a| a == "-n")
                        .and_then(|i| args.get(i + 1))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(50);
                    let text = scheduler::attach::tail_transcript(seat, n).with_context(|| {
                        format!("seat {seat}: no transcript (never ran in this workspace)")
                    })?;
                    println!("{text}");
                }
                Some(target) => match scheduler::attach::route(target) {
                    scheduler::attach::Route::Interactive { session } => {
                        // A live seat session: the human attaches with their
                        // own real terminal — fleetd only prints the command.
                        println!("{}", scheduler::attach::attach_command(&session));
                    }
                    scheduler::attach::Route::Headless { run_id } => {
                        let text = scheduler::attach::run_stream(&run_id)
                            .with_context(|| format!("run {run_id}: no readable stream"))?;
                        println!("{text}");
                    }
                    scheduler::attach::Route::Nothing => {
                        anyhow::bail!("seat {target}: no live session and no headless runs");
                    }
                },
                None => {
                    anyhow::bail!(
                        "usage: fleetd attach <seat|run-id> | attach --snapshot <seat> | attach --tail <seat> [-n LINES]"
                    );
                }
            }
        }
        // --- fleet-memory face (FLEETD-MEM-001, docs/agent-support.md §4.2):
        // the convention + storage surface. Keys are structured
        // (`seat:<name>:blocked`, `global:<topic>`), content comes from
        // stdin on put — compose with heredocs, never inline secrets.
        Some("memory") => {
            let sub = args
                .get(2)
                .context("usage: fleetd memory put|get|list|rm ...")?
                .as_str()
                .to_string();
            // Optional flag lookup (--seat/--tag/--source/-n) anywhere after
            // the subcommand; empty values count as unset.
            let flag = |name: &str| -> Option<String> {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1))
                    .map(String::clone)
                    .filter(|v| !v.is_empty())
            };
            let open_ledger = || store::ledger::open();
            match sub.as_str() {
                "put" => {
                    let key = args
                        .get(3)
                        .context(
                            "usage: fleetd memory put <key> [--seat S] [--tag T] [--source SRC]",
                        )?
                        .clone();
                    let mut raw = String::new();
                    std::io::stdin().read_to_string(&mut raw)?;
                    let content = raw.trim().to_string();
                    anyhow::ensure!(!content.is_empty(), "memory content required on stdin");
                    store::ledger::memory_put(
                        &open_ledger()?,
                        &key,
                        flag("--seat").as_deref(),
                        flag("--tag").as_deref(),
                        &content,
                        flag("--source").as_deref(),
                    )?;
                    println!("saved {key}");
                }
                "get" => {
                    let key = args
                        .get(3)
                        .context("usage: fleetd memory get <key>")?
                        .clone();
                    let row = open_ledger()
                        .and_then(|c| store::ledger::memory_get(&c, &key))?
                        .with_context(|| format!("no such key: {key}"))?;
                    let fmt = |t: i64| {
                        fleetd_core::schedule::ts(t)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    };
                    println!("key: {}", row.key);
                    println!(
                        "seat: {} | tag: {} | source: {}",
                        row.seat.as_deref().unwrap_or("-"),
                        row.tag.as_deref().unwrap_or("-"),
                        row.source.as_deref().unwrap_or("-")
                    );
                    println!(
                        "created: {} | updated: {}",
                        fmt(row.created_at),
                        fmt(row.updated_at)
                    );
                    println!("{}", row.content);
                }
                "list" => {
                    let n = flag("-n").and_then(|v| v.parse::<i64>().ok()).unwrap_or(20);
                    let rows = open_ledger().and_then(|c| {
                        store::ledger::memory_list(
                            &c,
                            flag("--seat").as_deref(),
                            flag("--tag").as_deref(),
                            n.clamp(1, 500),
                        )
                    })?;
                    for r in rows {
                        let t = fleetd_core::schedule::ts(r.updated_at)
                            .format("%m-%d %H:%M")
                            .to_string();
                        let first = r.content.lines().next().unwrap_or("");
                        let short: String = first.chars().take(72).collect();
                        println!(
                            "{} | {:<10} | {:<9} | {} :: {}",
                            t,
                            r.seat.as_deref().unwrap_or("-"),
                            r.tag.as_deref().unwrap_or("-"),
                            r.key,
                            short
                        );
                    }
                }
                "rm" => {
                    let key = args
                        .get(3)
                        .context("usage: fleetd memory rm <key>")?
                        .clone();
                    let removed =
                        open_ledger().and_then(|c| store::ledger::memory_delete(&c, &key))?;
                    anyhow::ensure!(removed, "no such key: {key}");
                    println!("removed {key}");
                }
                _ => anyhow::bail!("usage: fleetd memory put|get|list|rm"),
            }
        }
        // --- adversarial review gate (FLEETD-GATE-001, 2026-11-28): a
        // seat's "done" is only a claim until a checker passes it with
        // evidence. review list = the checker's queue; pass = land as done
        // (evidence mandatory); fail = bounce back to the seat with a
        // recorded reason (>=2 rejections escalate to the orchestrator).
        Some("selfupdate") => {
            // Version reconciliation face (FLEETD-SELFBUILD-001, T3): this
            // build vs origin, then every configured host's installed
            // binary — the same `.fleetd` paths update_remote_* manages.
            // `channel` (DIST-SH-WINGET ④, 2026-12-04): the installed-node
            // face — download the rolling nightly, verify sha256, swap in
            // place with one .bak. No checkout, no cargo.
            match args.get(2).map(String::as_str) {
                Some("channel") => {
                    let mut check = false;
                    let mut base = scheduler::selfupdate::DEFAULT_CHANNEL_BASE.to_string();
                    let mut rest = args.iter().skip(3);
                    while let Some(a) = rest.next() {
                        match a.as_str() {
                            "--check" => check = true,
                            "--base" => {
                                base = rest.next().context("--base needs a URL")?.clone();
                            }
                            other => anyhow::bail!(
                                "usage: fleetd selfupdate channel [--check] [--base <url>] (unknown {other})"
                            ),
                        }
                    }
                    println!("{}", scheduler::selfupdate::channel_self_update(&base, check)?);
                }
                None | Some("status") => {}
                other => anyhow::bail!(
                    "usage: fleetd selfupdate <status|channel [--check] [--base <url>]> (unknown {:?})",
                    other
                ),
            }
            if args.get(2).map(String::as_str) == Some("channel") {
                return Ok(());
            }
            println!("{:<14} {:<30} {}", "HOST", "VERSION", "STATE");
            match scheduler::selfupdate::check() {
                Ok(c) => println!(
                    "{:<14} {:<30} {}",
                    "local",
                    scheduler::selfupdate::version_string(),
                    if c.up_to_date {
                        "up to date".into()
                    } else {
                        format!(
                            "behind origin {}{}",
                            c.origin_main,
                            c.behind_by.map(|b| format!(" ({b})")).unwrap_or_default()
                        )
                    },
                ),
                Err(e) => println!(
                    "{:<14} {:<30} {}",
                    "local",
                    scheduler::selfupdate::version_string(),
                    format!("origin unreachable: {e:#}"),
                ),
            }
            // hosts=[] ships (the imac flagship has exactly that) — an
            // unreadable config degrades to the local row, it never bails.
            let loaded = FleetConfig::load(None);
            if let Err(e) = &loaded {
                println!("config unreadable ({e:#}) — local row only");
            }
            if let Ok(cfg) = loaded {
                for h in &cfg.hosts {
                    if h.name == "local" {
                        continue;
                    }
                    let row = match fleetd_core::hostexec::resolve(&cfg, &h.name) {
                        Ok(host) => {
                            let cmd = if host.os == "windows" {
                                r"C:\Users\cui\.fleetd\fleetd.exe --version"
                            } else {
                                ".fleetd/fleetd --version"
                            };
                            match fleetd_core::hostexec::run(&host, cmd, 15) {
                                Ok(out) if out.ok() => {
                                    let v = out.stdout.lines().next().unwrap_or("").trim();
                                    format!("{:<14} {:<30} {}", h.name, v, "installed")
                                }
                                Ok(out) => format!(
                                    "{:<14} {:<30} {}",
                                    h.name,
                                    "-",
                                    format!(
                                        "probe failed (exit {})",
                                        out.exit_code
                                            .map(|c| c.to_string())
                                            .unwrap_or_else(|| "?".into())
                                    ),
                                ),
                                Err(e) => format!(
                                    "{:<14} {:<30} {}",
                                    h.name,
                                    "-",
                                    format!("unreachable: {e:#}")
                                ),
                            }
                        }
                        Err(e) => format!(
                            "{:<14} {:<30} {}",
                            h.name,
                            "-",
                            format!("resolve failed: {e:#}")
                        ),
                    };
                    println!("{row}");
                }
            }
        }
        Some("update") => {
            // Self-update face (FLEETD-SELFUPDATE-001). No hosts config
            // needed for a single `--host`; `--all` reads the optional
            // `[update] hosts` list and falls back to the built-in ships.
            let flag = |name: &str| -> Option<String> {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1))
                    .cloned()
                    .filter(|v| !v.is_empty())
            };
            let restart = args.iter().any(|a| a == "--restart");
            let host = flag("--host").unwrap_or_else(|| "local".into());
            if args.iter().any(|a| a == "--check") {
                // Read-only: report the gap between this build and origin.
                match scheduler::selfupdate::check() {
                    Ok(c) => {
                        println!(
                            "build {} | origin/main {} | {}",
                            c.build_hash,
                            c.origin_main,
                            if c.up_to_date {
                                "up to date".into()
                            } else {
                                format!(
                                    "update available{}",
                                    c.behind_by.map(|b| format!(" ({b})")).unwrap_or_default()
                                )
                            }
                        );
                    }
                    Err(e) => {
                        // No half-updates offline: say why and exit nonzero.
                        eprintln!("update --check: {e:#}");
                        anyhow::bail!("check failed; nothing was touched");
                    }
                }
            } else if args.iter().any(|a| a == "--auto") {
                // One tick of the serve's 6-hourly loop, by hand: same plan
                // (check, busy/dirty deferral, guarded rollback), one line.
                // `[update] token_ref` is honored here and in the walk below:
                // the gh children read GITHUB_TOKEN from the environment, so
                // the scheduler stays untouched (VAULT-001).
                let _token = export_update_token(FleetConfig::load(None).ok().as_ref())?;
                println!("{}", scheduler::selfupdate::auto_tick());
            } else if args.iter().any(|a| a == "--rollback") {
                scheduler::selfupdate::rollback(&host, restart)?;
                println!("rollback on {host} done (binary restored from .bak)");
            } else if args.iter().any(|a| a == "--drain") {
                // Graceful upgrade (VERSION-NEGOT-001): pause dispatch,
                // wait for in-flight (default 10 min, --drain-timeout N),
                // guarded swap, health probe with automatic rollback.
                // Local shape only: a drained hub still runs the same
                // local flow; ships keep their own swap scripts.
                let drain_timeout: u64 = flag("--drain-timeout")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(scheduler::selfupdate::DEFAULT_DRAIN_TIMEOUT_SECS);
                match scheduler::selfupdate::update_local_drained(drain_timeout, restart) {
                    Ok(line) => println!(
                        "update on local: {}{}",
                        line,
                        if restart { " (restarted, health probe passed)" } else { "" }
                    ),
                    Err(e) => {
                        eprintln!("update on local: {e}");
                        anyhow::bail!("drained update failed");
                    }
                }
            } else {
                // `--all` walks the config's `[update] hosts` (or the
                // built-in three when there is no fleet.toml); a single
                // `--host X` takes that one ship. The live-work guard runs
                // once for the whole walk — it covers every path that
                // bounces a face.
                let cfg = FleetConfig::load(None).ok();
                let targets: Vec<String> = if args.iter().any(|a| a == "--all") {
                    scheduler::selfupdate::update_hosts(cfg.as_ref())
                } else {
                    vec![host.clone()]
                };
                scheduler::selfupdate::guard_live_work(restart)?;
                let _token = export_update_token(cfg.as_ref())?;
                let mut failed = 0usize;
                for h in &targets {
                    let shape = scheduler::selfupdate::shape_for(h, cfg.as_ref());
                    match scheduler::selfupdate::run_update(h, shape, restart) {
                        // Both versions are read off the target's binaries —
                        // never this CLI's own build hash, which is usually
                        // the new one already (UPDATE-FACE-LABEL).
                        Ok(swap) => println!(
                            "update on {h}: {}{}",
                            swap.line(),
                            if restart { " (restarted)" } else { "" }
                        ),
                        Err(e) => {
                            failed += 1;
                            eprintln!("update on {h}: failed: {e:#}");
                        }
                    }
                }
                if failed > 0 {
                    anyhow::bail!("{failed} of {} ship(s) failed to update", targets.len());
                }
            }
        }
        Some("infra-check") => {
            // One infra-watch round (FLEETD-SERVE-001): probe the registered
            // machine list, record state changes as infra_down/infra_up
            // events. The `fleetd-infra-watch` job calls this every 5 min.
            let written = scheduler::infra::check_round(&scheduler::infra::state_path())?;
            if written.is_empty() {
                println!("infra-check: all hosts unchanged");
            } else {
                for (host, kind) in &written {
                    println!("infra-check: {host} -> {kind}");
                }
            }
            // VAULT-004: the gateway stack rides the same 5m watch —
            // gateway_down/gateway_up events, state in svc-watch.json.
            let svc_written = scheduler::svcwatch::check_round(&scheduler::svcwatch::state_path())?;
            for (svc, kind) in &svc_written {
                println!("infra-check: {svc} -> {kind}");
            }
        }
        Some("kb") => {
            // Seat knowledge base (SEATKB-001): fleetd kb init <seat> |
            // kb show <seat> | kb search <seat> <query...>
            let sub = args
                .get(2)
                .map(String::as_str)
                .context("usage: fleetd kb init <seat> | show <seat> | search <seat> <query...>")?;
            match sub {
                "init" => {
                    let seat = args.get(3).context("usage: fleetd kb init <seat>")?;
                    let repo_dir = std::path::PathBuf::from("/home/cui/workspaces").join(seat);
                    let c = ledger::open()?;
                    let mut events: Vec<String> = Vec::new();
                    if let Ok(mut st) = c.prepare(
                        "SELECT kind, COALESCE(head,''), COALESCE(note,'') FROM events
                         WHERE seat = ?1 ORDER BY ts DESC LIMIT 20",
                    ) {
                        let rows = st
                            .query_map(rusqlite::params![seat], |r| {
                                let kind: String = r.get(0)?;
                                let head: String = r.get(1)?;
                                let note: String = r.get(2)?;
                                Ok(if note.is_empty() {
                                    format!("{kind} {head}")
                                } else {
                                    format!("{kind} {} {note}", &head[..head.len().min(8)])
                                })
                            })
                            .context("query events")?;
                        for r in rows.flatten() {
                            events.push(r);
                        }
                    }
                    let kb = store::kb::init_under(
                        &dirs::home_dir().context("home dir")?.join(".claude"),
                        seat,
                        &repo_dir,
                        &events,
                    )?;
                    println!("KB initialized: {}", kb.display());
                }
                "show" => {
                    let seat = args.get(3).context("usage: fleetd kb show <seat>")?;
                    match store::kb::read_kb(seat) {
                        Some(text) => println!("{text}"),
                        None => println!("(no KB for {seat} — run: fleetd kb init {seat})"),
                    }
                }
                "search" => {
                    let seat = args
                        .get(3)
                        .context("usage: fleetd kb search <seat> <query...>")?;
                    let query = args[4..].join(" ");
                    anyhow::ensure!(!query.trim().is_empty(), "empty search query");
                    let hits = store::kb::search(seat, &query);
                    if hits.is_empty() {
                        println!("(no hit for `{query}` in {seat} KB)");
                    } else {
                        for h in hits {
                            println!("{h}");
                        }
                    }
                }
                other => anyhow::bail!("unknown kb subcommand `{other}` (init|show|search)"),
            }
        }
        // --- database schema report (FLEETD-DBMETA-001) ---
        // Plain Connection::open, deliberately NOT ledger::open(): the value
        // of this face is reporting exactly the state migrate() would refuse
        // or upgrade — legacy (pre-meta) and too-new databases included.
        Some("db") => {
            let path = args
                .get(3)
                .map(PathBuf::from)
                .unwrap_or_else(ledger::db_path);
            anyhow::ensure!(
                path.exists(),
                "no ledger database at {} (set FLEETD_DB or pass a path)",
                path.display()
            );
            let c = rusqlite::Connection::open(&path)
                .with_context(|| format!("open {}", path.display()))?;
            let info = ledger::db_schema_info(&c)?;
            let sv = ledger::SCHEMA_VERSION;
            println!("db:            {}", path.display());
            println!("binary schema: {sv}");
            match info.db_version {
                0 if !info.has_meta => {
                    println!("db schema:     legacy (no meta table; migrates to {sv} on next open)")
                }
                0 => println!("db schema:     unset (meta exists; migrates to {sv} on next open)"),
                v if v == sv => println!("db schema:     {v} (up to date)"),
                v if v < sv => println!("db schema:     {v} (migrates to {sv} on next open)"),
                v => println!(
                    "db schema:     {v} — NEWER THAN BINARY: this fleetd refuses to start (downgrade not supported)"
                ),
            }
            if info.history.is_empty() {
                println!("history:       (empty)");
            } else {
                println!("history:");
                for h in &info.history {
                    let at = chrono::DateTime::from_timestamp(h.applied_at, 0)
                        .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                        .unwrap_or_else(|| h.applied_at.to_string());
                    println!("  v{} {}  {}", h.version, at, h.description);
                }
            }
        }
        Some("serve") => {
            // Tray is a SEPARATE process now (`fleetd tray`, 2026-11-27 user order:
            // split tray and serve): serve never spawns it; the OS service
            // face (FleetDTray ONLOGON / launchd agent) launches `fleetd tray`
            // in the interactive session. Serve headless always.
            run_serve_cli(&args)?;
        }
        _ => {
            println!("fleetd: dispatch <自然语言任务> [--callback <url>] | machines | cleanup | cleanup targets [--apply] | dispatch-file <task.md> <repo> [--callback <url>] | callback | cred check|resolve <IDENTITY/ITEM/FIELD> | event <seat> | blocked | memory ... | infra-check | serve [--no-agent] [--no-iroh] [--no-tmux-hooks]");
            status(cfg.as_ref().context("config required")?)?;
        }
    }
    Ok(())
}

// --- clap front door execution (CLI-CLAP-001) ------------------------------
// One typed invocation per arm; bodies moved verbatim out of the legacy
// match. Config resolution here is --config > $FLEETD_CONFIG > the default
// two-level discovery.

fn cli_config(flag: Option<PathBuf>) -> Result<FleetConfig> {
    let path = flag.or_else(|| std::env::var_os("FLEETD_CONFIG").map(PathBuf::from));
    FleetConfig::load(path)
}

fn run_cli(cli: &cli::Cli) -> Result<()> {
    match &cli.command {
        cli::Command::Status => {
            let cfg = cli_config(cli.config.clone())?;
            status(&cfg)?;
            status_progress()?;
        }
        cli::Command::Hosts => hosts(&cli_config(cli.config.clone())?)?,
        cli::Command::Seat { cmd } => {
            let c = ledger::open()?;
            match cmd {
                cli::SeatCmd::Stop { name } => seat_stop(&c, name, true)?,
                cli::SeatCmd::Disable { name } => seat_stop(&c, name, false)?,
                cli::SeatCmd::Enable { name } => seat_enable(&c, name)?,
                cli::SeatCmd::List => seat_list(&c)?,
                cli::SeatCmd::Register { name, executor } => {
                    seat_register(&c, name, executor.as_deref())?
                }
                cli::SeatCmd::GateCheck { name } => seat_gate_check(&c, name)?,
                cli::SeatCmd::Bootstrap {
                    name,
                    workdir,
                    stream,
                    agent,
                } => seat_bootstrap(
                    &c,
                    name,
                    workdir.as_deref(),
                    *stream,
                    agent.as_deref(),
                )?,
                cli::SeatCmd::Fire {
                    name,
                    task,
                    callback,
                } => seat_fire(&c, name, task, callback.as_deref())?,
                cli::SeatCmd::Send { name, message } => seat_send(&c, name, &message.join(" "))?,
                cli::SeatCmd::Attach {
                    name,
                    lines,
                    follow,
                    via,
                } => seat_attach(name, lines.unwrap_or(50), *follow, via.as_deref())?,
                cli::SeatCmd::StreamRun { name } => scheduler::seatstream::run_turns_with(name)?,
            }
        }
        cli::Command::SeatFeed { cmd } => {
            let c = ledger::open()?;
            let limit = match cmd {
                Some(cli::SeatFeedCmd::List { limit }) => *limit,
                None => 20,
            };
            seat_feed_list(&c, limit)?;
        }
        cli::Command::Review { cmd } => {
            let c = ledger::open()?;
            match cmd {
                cli::ReviewCmd::List => review_list_face(&c)?,
                cli::ReviewCmd::Pass { id, evidence } => review_pass_face(&c, *id, evidence)?,
                cli::ReviewCmd::Fail { id, reason } => review_fail_face(&c, *id, reason)?,
                cli::ReviewCmd::Auto { id } => review_auto_face(&c, *id)?,
            }
        }
        cli::Command::Load {
            host,
            overrides,
            cmd,
        } => {
            // Legacy tolerance kept: the load faces stand alone — no config
            // anywhere still gives the default thresholds (acceptance hooks).
            let mut gcfg = cli_config(cli.config.clone())
                .map(|c| c.loadguard.gate_config())
                .unwrap_or_default();
            if let Some(v) = overrides.cpu_sustain_secs {
                gcfg.cpu_sustain_secs = v;
            }
            if let Some(v) = overrides.recover_secs {
                gcfg.recover_sustain_secs = v;
            }
            if let Some(v) = overrides.disk_frozen {
                gcfg.disk_frozen_pct = v;
            }
            if let Some(v) = overrides.disk_alert {
                gcfg.disk_alert_pct = v;
            }
            if let Some(v) = overrides.sample_max_age {
                gcfg.sample_max_age_secs = v;
            }
            match cmd {
                Some(cli::LoadCmd::Sample) => scheduler::loadwatch::face_sample(&gcfg)?,
                Some(cli::LoadCmd::SampleRemote { host: remote }) => {
                    let cfg = cli_config(cli.config.clone())?;
                    scheduler::loadwatch::face_sample_remote(&cfg, remote)?;
                }
                None => {
                    // "show" is the explicit table form, anything else is a
                    // single-host view (same rule the legacy parser used).
                    let host = host.as_deref().filter(|h| *h != "show");
                    scheduler::loadwatch::face_load(host)?;
                }
            }
        }
    }
    Ok(())
}

/// Event-plane progress panel under `status` (SQLite-backed, survives
/// restarts): the 1d dispatch counters from the ledger.
fn status_progress() -> Result<()> {
    let c = ledger::open()?;
    let rows = ledger::progress(&c, 1)?;
    if rows.is_empty() {
        return Ok(());
    }
    println!("\n--- 1d dispatch progress (ledger) ---");
    println!(
        "{:<20} {:>6} {:>8} {:>9} {:>8} {:>8} {:>7} {:>8}",
        "seat", "fired", "done", "inflight", "stall", "partial", "review", "bounced"
    );
    for r in rows {
        println!(
            "{:<20} {:>6} {:>8} {:>9} {:>8} {:>8} {:>7} {:>8}",
            r.seat, r.fired, r.completed, r.inflight, r.stalled, r.partial, r.review,
            r.review_failed
        );
    }
    Ok(())
}

/// seat stop|disable: kill session+processes (stop) and write a gate no
/// auto-start path may bypass (falcon incident 2026-11-26).
fn seat_stop(c: &Connection, name: &str, hard: bool) -> Result<()> {
    // Stream channel (SEAT-CHANNEL-STREAM): no tmux session exists — stop
    // means signaling the runner's process group and marking the state
    // exited; the gate closes the same way.
    if ledger::executor_of(c, name)? == "stream" {
        let line = scheduler::seatstream::stop(name, hard)?;
        ledger::set_gate(c, name, true, "user")?;
        println!("{line} + gate=disabled");
        return Ok(());
    }
    if hard {
        // Layer 1: session
        let _ = std::process::Command::new("tmux")
            .args(["kill-session", "-t", name])
            .output();
        // Layer 2: processes living in the seat workdir
        let _ = std::process::Command::new("pkill")
            .args(["-f", &format!("workspaces/{name}")])
            .output();
    }
    // Layer 3: gate
    ledger::set_gate(c, name, true, "user")?;
    println!(
        "{name}: {} + gate=disabled",
        if hard {
            "session+procs killed"
        } else {
            "gate only"
        }
    );
    Ok(())
}

fn seat_enable(c: &Connection, name: &str) -> Result<()> {
    ledger::set_gate(c, name, false, "user")?;
    println!("{name}: gate cleared (idle)");
    Ok(())
}

/// AUTO-DISPATCH-001 ⑥: the auto-feeder's trail — one row per feed with
/// which unit it pointed at. The retired shell watcher kept no such ledger.
fn seat_feed_list(c: &Connection, limit: i64) -> Result<()> {
    let mut st = c.prepare(
        "SELECT ts, seat, note FROM events WHERE kind='seat_feed' ORDER BY ts DESC LIMIT ?1",
    )?;
    let rows = st.query_map([limit], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for r in rows {
        let (ts, seat, note) = r?;
        let when = chrono::DateTime::from_timestamp(ts, 0)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|| ts.to_string());
        println!("{when} {seat:16} {}", note.unwrap_or_default());
    }
    Ok(())
}

fn seat_list(c: &Connection) -> Result<()> {
    let mut st = c.prepare("SELECT seat, status, stopped_by, executor FROM seats ORDER BY seat")?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for r in rows {
        let (seat, status, by, executor) = r?;
        let gate = if status == "disabled" { " [GATED]" } else { "" };
        println!(
            "{seat:20} {status}{gate}{} exec={executor}",
            by.map(|b| format!(" by={b}")).unwrap_or_default()
        );
    }
    Ok(())
}

/// Explicit environment registration (FLEETD-EXECUTOR-001). Default tmux;
/// auto-discovery never sets anything but tmux.
fn seat_register(c: &Connection, name: &str, executor: Option<&str>) -> Result<()> {
    let executor = executor.unwrap_or("tmux");
    ledger::set_executor(c, name, executor)?;
    println!("{name}: registered executor={executor}");
    Ok(())
}

fn seat_gate_check(c: &Connection, name: &str) -> Result<()> {
    println!(
        "{}",
        if ledger::is_disabled(c, name)? {
            "DISABLED"
        } else {
            "ALLOWED"
        }
    );
    Ok(())
}

/// D-15 (2026-11-29 user order: the bootstrapped session was never told to
/// use fleet): the ONE command that creates a fleet-native seat —
///   1. tmux session rooted at <workdir>/<name>
///   2. `claude mcp add fleetd` inside the seat (the agent gets queue
///      heartbeat/done/status tools natively)
///   3. claude interactive start (bypassPermissions)
///   4. first-message injection: seat contract + KB quick sheet
/// The SEAT-CHANNEL-STREAM variant (`--stream`) skips tmux entirely: no
/// session, no pane — turns are `claude -p --output-format stream-json`
/// processes fleetd spawns and reads (SEAT-CHANNEL-STREAM ①).
fn seat_bootstrap(
    c: &Connection,
    name: &str,
    workdir: Option<&str>,
    stream: bool,
    agent: Option<&str>,
) -> Result<()> {
    let workdir = workdir.unwrap_or("/home/cui/workspaces");
    let seat_dir = format!("{workdir}/{name}");
    std::fs::create_dir_all(&seat_dir).with_context(|| format!("create seat dir {seat_dir}"))?;
    let self_exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("fleetd"));
    let self_exe = self_exe.to_string_lossy().to_string();
    if ledger::is_disabled(c, name)? {
        anyhow::bail!("{name} is GATED — fleetd seat enable {name} first");
    }
    let kind = match agent.map(|a| a.to_ascii_lowercase()).as_deref() {
        None | Some("claude") => scheduler::seatstream::AgentKind::Claude,
        Some("codex") => scheduler::seatstream::AgentKind::Codex,
        Some(other) => anyhow::bail!("unknown agent '{other}' (claude | codex)"),
    };
    if agent.is_some() && !stream {
        anyhow::bail!("--agent only applies to --stream seats (tmux seats run claude by definition)");
    }
    if stream {
        // Stream channel: workspace + channel dir + agent kind + fleetd MCP
        // registration (best effort — a missing agent binary only means no
        // queue tools in the seat's turns, never a broken bootstrap). No
        // tmux anywhere.
        let ch = scheduler::seatstream::channel_dir(name);
        std::fs::create_dir_all(&ch).with_context(|| format!("create channel dir {}", ch.display()))?;
        scheduler::seatstream::set_agent_kind(&ch, kind)?;
        if let Some(agent_bin) = fleetd_core::launch::locate(kind.binary()) {
            if kind == scheduler::seatstream::AgentKind::Claude {
                let _ = std::process::Command::new(agent_bin)
                    .current_dir(&seat_dir)
                    .args(["mcp", "add", "fleetd", "--", &self_exe, "mcp"])
                    .output();
            }
        }
        // SEAT-FEED-B1: upsert, not insert-or-ignore — every seat a
        // migration touches already has a row, and the old write left its
        // executor column untouched (bootstrap reported success, the seat
        // stayed on tmux).
        ledger::upsert_seat_executor(c, name, &seat_dir, "stream")?;
        // FLEET-FLEETVIEW-001: this machine owns the seat from bootstrap on.
        ledger::set_machine(c, name, &topology::hostname())?;
        println!(
            "{name} | BOOTSTRAPPED channel=stream agent={} dir={seat_dir} ch={} (turns: fleetd seat fire {name} \"<task>\")",
            kind.binary(),
            ch.display()
        );
        return Ok(());
    }
    // 1. tmux session rooted in the seat dir, claude inside.
    //    The MCP registration runs first inside the same shell.
    let inner = format!(
        "claude mcp add fleetd -- {self_exe} mcp; exec claude --dangerously-skip-permissions --permission-mode bypassPermissions"
    );
    let created = std::process::Command::new("tmux")
        .args([
            "new-session",
            "-d",
            "-s",
            name,
            "-c",
            &seat_dir,
            "bash",
            "-lc",
            &inner,
        ])
        .output()
        .context("tmux new-session")?;
    if !created.status.success() {
        anyhow::bail!(
            "tmux new-session failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
    }
    // SEATKB-001: first-message injection — the seat's KB quick sheet (pit
    // list, key commands) lands as the very first prompt text, so the fresh
    // session starts with everything the seat already learned. Best effort:
    // no KB yet = nothing injected.
    {
        std::thread::sleep(std::time::Duration::from_millis(2500));
        let kb = store::kb::read_kb(name).unwrap_or_default();
        if !kb.is_empty() {
            let buf = std::process::Command::new("tmux")
                .args(["load-buffer", "-b", "fleetd-bootstrap", "-"])
                .stdin(std::process::Stdio::piped())
                .spawn();
            if let Ok(mut child) = buf {
                use std::io::Write as _;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(kb.as_bytes());
                }
                let _ = child.wait();
                let _ = std::process::Command::new("tmux")
                    .args(["paste-buffer", "-b", "fleetd-bootstrap", "-t", name, "-p"])
                    .output();
                let _ = std::process::Command::new("tmux")
                    .args(["send-keys", "-t", name, "Enter"])
                    .output();
            }
        }
    }
    // 2. ledger row so presence/dispatch see it.
    c.execute(
        "INSERT OR IGNORE INTO seats (seat, cwd, status, executor) VALUES (?1, ?2, 'idle', 'tmux')",
        rusqlite::params![name, seat_dir],
    )?;
    // FLEET-FLEETVIEW-001: same ownership stamp as the stream channel above.
    ledger::set_machine(c, name, &topology::hostname())?;
    println!(
        "{name} | BOOTSTRAPPED dir={seat_dir} mcp=fleetd (native tools: queue heartbeat/done/status)"
    );
    Ok(())
}

/// Paste a task into a live seat (KB sheet rides in front), verify it is
/// visible in the pane, then Enter (CLI-002 callback rides along).
/// Stream-channel seats (SEAT-CHANNEL-STREAM) branch before any tmux IO:
/// the task becomes a turn spawned and read by the stream runner.
fn seat_fire(c: &Connection, name: &str, task: &str, callback: Option<&str>) -> Result<()> {
    if ledger::is_disabled(c, name)? {
        anyhow::bail!("{name} is GATED — fleetd seat enable {name} first");
    }
    if ledger::executor_of(c, name)? == "stream" {
        return scheduler::seatstream::fire(c, name, task, callback);
    }
    // Liveness via the typed libtmux probe (LIBTMUX-PROD-001); best-effort
    // false keeps the old shell-out behavior (missing tmux = NO_SESSION).
    let has = fleetd_core::executor::tmux_session_alive(None, name).unwrap_or(false);
    if !has {
        anyhow::bail!("{name}: NO_SESSION");
    }
    // FLEET-FLEETVIEW-001: a seat fired here runs here — stamp the machine
    // so the fleet map keeps its attribution fresh (no-op without a row).
    ledger::set_machine(c, name, &topology::hostname())?;
    // SEATKB-001: the seat's KB quick sheet rides in front of the task
    // text — a new session reads the pit list before touching anything.
    // Missing KB = silent skip.
    let kb = store::kb::read_kb(name).unwrap_or_default();
    let text = format!(
        "{kb}\n执行 {task} (dispatch {})",
        chrono::Local::now().format("%Y-%m-%d")
    );
    let mut paste = std::process::Command::new("tmux")
        .args(["load-buffer", "-b", "fleetd-fire", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = paste.stdin.take() {
        use std::io::Write;
        stdin.write_all(text.as_bytes())?;
    }
    let _ = paste.wait();
    let _ = std::process::Command::new("tmux")
        .args(["paste-buffer", "-b", "fleetd-fire", "-t", name, "-p"])
        .output()?;
    // delivery check: task path visible in the pane (reads ride the typed
    // face, the paste/send-keys writes stay CLI; a dead pane = empty capture)
    std::thread::sleep(std::time::Duration::from_secs(2));
    let body = fleetd_core::executor::tmux_pane_capture(None, name, Some(30)).unwrap_or_default();
    let delivered = body.contains(task);
    // fold retry (composer fold hides long text)
    if body.contains("paste again to expand") {
        let _ = std::process::Command::new("tmux")
            .args(["paste-buffer", "-b", "fleetd-fire", "-t", name, "-p"])
            .output()?;
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    ledger::record_dispatch(c, name, task, None)?;
    if let Some(url) = callback {
        let r = scheduler::callback::register(name, url, "seat fire", Some(task))?;
        println!("CALLBACK {name} -> {} (fires once on the seat's next stop)", r.url);
    }
    // composer submit: the paste lands as text; Enter commits it
    let _ = std::process::Command::new("tmux")
        .args(["send-keys", "-t", name, "Enter"])
        .output()?;
    println!(
        "{name} | {}",
        if delivered {
            "DELIVERED"
        } else {
            "PASTED (verify fold)"
        }
    );
    Ok(())
}

/// Reliable message send (FLEETD-RELIABILITY-001 R1): paste → verify
/// composer → Enter → verify accepted (spinner OR queued message), retry
/// once on silent failure. Stream seats take the text as an inbox entry
/// (busy) or a fresh turn (idle) — no tmux (SEAT-CHANNEL-STREAM ④).
fn seat_send(c: &Connection, name: &str, msg: &str) -> Result<()> {
    if ledger::executor_of(c, name)? == "stream" {
        let line = scheduler::seatstream::send(name, msg)?;
        println!("{line}");
        return Ok(());
    }
    tmux_paste(name, msg)?;
    // verify the text landed in the composer
    let mut landed = false;
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(800));
        let probe = tmux_capture(name, 3)?;
        if probe.contains(&msg[..msg.len().min(30)]) {
            landed = true;
            break;
        }
    }
    if !landed {
        println!("{name} | SEND-FAILED (composer never showed text)");
        return Ok(());
    }
    std::thread::sleep(std::time::Duration::from_millis(400));
    let _ = std::process::Command::new("tmux")
        .args(["send-keys", "-t", name, "Enter"])
        .output()?;
    // verify accepted: spinner (running) OR queued message notice
    let mut accepted = false;
    for _ in 0..6 {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let probe = tmux_capture(name, 6)?;
        let running = probe.contains("✢")
            || probe.contains("✻")
            || probe.contains("✶")
            || probe.contains("esc to interrupt");
        let queued = probe.contains("Press up to edit queued messages")
            || probe.contains("ctrl+x ctrl+s to send now");
        if running || queued {
            accepted = true;
            break;
        }
    }
    println!(
        "{name} | {}",
        if accepted { "SENT" } else { "SENT-UNVERIFIED" }
    );
    Ok(())
}

/// Human attach (SEAT-CHANNEL-STREAM ⑥): a stream seat's channel
/// transcript tail (or live follow); a tmux seat prints the ONE command a
/// human uses to attach with their own terminal (the fleetd-ATTACH-001
/// rule — fleetd never proxies the pane).
fn seat_attach(name: &str, lines: usize, follow: bool, via: Option<&str>) -> Result<()> {
    if let Some(via) = via {
        if via == "relay" {
            return seat_attach_via_relay(name, follow);
        }
        let target = scheduler::attach_remote::target_from_url(via)
            .map_err(|e| anyhow::anyhow!("bad --via {via:?}: {e}"))?;
        // This one duration is both the connect bound and the read bound.
        // A following attach must outlive a quiet seat (no frame arrives
        // while a turn is idle), so it gets a long read bound; a one-shot
        // read stays short so a dead endpoint fails fast.
        let timeout = if follow {
            std::time::Duration::from_secs(300)
        } else {
            std::time::Duration::from_secs(10)
        };
        // The credential the face's edge imposes: FLEETD_FLAGSHIP_AUTH is
        // a complete header value (e.g. `Basic <b64>` for the nginx
        // basic-auth public board); FLEETD_RELAY_TOKEN is the flagship's
        // relay token, sent as `Bearer <token>`.
        let auth = std::env::var("FLEETD_FLAGSHIP_AUTH").ok().or_else(|| {
            std::env::var("FLEETD_RELAY_TOKEN")
                .ok()
                .filter(|t| !t.trim().is_empty())
                .map(|t| format!("Bearer {t}"))
        });
        return scheduler::attach_remote::attach(&target, name, follow, timeout, auth.as_deref())
            .map_err(|e| anyhow::anyhow!("attach {name} via {via}: {e}"));
    }
    let c = ledger::open()?;
    if ledger::executor_of(&c, name)? == "stream" {
        let out = scheduler::seatstream::attach(name, lines, follow, &|| false)?;
        if !out.is_empty() {
            println!("{out}");
        }
        return Ok(());
    }
    match scheduler::attach::route(name) {
        scheduler::attach::Route::Interactive { session } => {
            println!("{}", scheduler::attach::attach_command(&session));
        }
        scheduler::attach::Route::Headless { run_id } => {
            let text = scheduler::attach::run_stream(&run_id)
                .context("no readable stream for that run")?;
            println!("{text}");
        }
        scheduler::attach::Route::Nothing => {
            anyhow::bail!("{name}: no tmux session and no headless run by that name");
        }
    }
    Ok(())
}

/// The relay arm of `seat attach --via relay` (ATTACH-REMOTE-001 face 2):
/// no HTTP route to the flagship at all, so the attach runs on the
/// flagship machine and its output rides back over the iroh/relay exec
/// channel. The target machine is the one that owns the `fleetd` seat —
/// the flagship itself; the relay exec channel answers against that
/// machine's agent. Bounded exec is not a live stream: it collects
/// stdout and prints it (the SSE face above is the live one; relay is
/// the fallback for machines with no HTTP path).
fn seat_attach_via_relay(name: &str, follow: bool) -> Result<()> {
    let c = ledger::open()?;
    let flagship_machine: Option<String> = c
        .query_row(
            "SELECT machine FROM seats WHERE seat = 'fleetd' AND machine != ''",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok();
    let flagship_machine = flagship_machine
        .filter(|m| !m.is_empty())
        .ok_or_else(|| anyhow::anyhow!(
            "no flagship machine recorded on the fleetd seat: --via relay needs one"
        ))?;
    let timeout: u64 = if follow { 3600 } else { 300 };
    let mut argv = vec![
        "relay".to_string(),
        "exec".to_string(),
        flagship_machine,
        "--timeout".to_string(),
        timeout.to_string(),
        "--collect".to_string(),
        "stdout,stderr".to_string(),
        "--".to_string(),
        "fleetd".to_string(),
        "seat".to_string(),
        "attach".to_string(),
        name.to_string(),
    ];
    // Forward follow: the relayed attach must keep watching live, not print
    // one transcript snapshot and exit.
    if follow {
        argv.push("-f".to_string());
    }
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(argv)
        .spawn()
        .with_context(|| "spawn fleetd for the relay arm")?;
    let status = child
        .wait()
        .with_context(|| "wait for the relay arm")?;
    anyhow::ensure!(
        status.success(),
        "relay attach failed: {status}"
    );
    Ok(())
}

/// Review backlog table (stale watchdog rows first-class): STALE>24h /
/// USER-VERIFY / ESCALATED flags, per-seat dirty count, base->head.
fn review_list_face(c: &Connection) -> Result<()> {
    // Stale watchdog: reviews waiting >24h raise one review_stale event
    // each; never auto-passed.
    let stale = ledger::review_stale_alerts(c)?;
    let rows = ledger::review_list(c)?;
    if rows.is_empty() {
        println!("no dispatches awaiting review");
        return Ok(());
    }
    println!(
        "{:<5} {:<14} {:<14} {:<12} {:>3} {:>7}  {}",
        "id", "seat", "state", "acc", "rej", "age", "tag"
    );
    for r in &rows {
        let anchor = r.finished_at.unwrap_or(r.fired_at);
        let age_h = (now().saturating_sub(anchor as u64)) / 3600;
        let age = format!("{}h", age_h);
        let tag_first = r.tag.lines().next().unwrap_or("");
        let tag_short: String = tag_first.chars().take(60).collect();
        // Workspace truth for the checker: uncommitted changes in the
        // seat's repo (best effort, "-" off-host).
        let dirty = seat_dirty_count(&r.seat)
            .map(|d| d.to_string())
            .unwrap_or_else(|| "-".into());
        let mut flags = Vec::new();
        if stale.contains(&r.id) {
            flags.push("STALE>24h");
        }
        if r.acceptance.as_deref() == Some("user-verify") {
            flags.push("USER-VERIFY");
        }
        if r.reject_count >= 2 {
            flags.push("ESCALATED");
        }
        println!(
            "{:<5} {:<14} {:<14} {:<12} {:>3} {:>7}  {}{}",
            r.id,
            r.seat,
            r.state,
            r.acceptance.as_deref().unwrap_or("adversarial"),
            r.reject_count,
            age,
            tag_short,
            if flags.is_empty() {
                format!("  dirty={dirty}")
            } else {
                format!("  dirty={dirty} [{}]", flags.join(","))
            },
        );
        if let Some(base) = &r.baseline_head {
            println!(
                "      base {} -> head {}{}",
                base,
                r.head_at_finish.as_deref().unwrap_or("-"),
                r.review_note
                    .as_deref()
                    .map(|n| format!("  note: {n}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

fn review_pass_face(c: &Connection, id: i64, evidence: &str) -> Result<()> {
    ledger::review_pass(c, id, evidence)?;
    println!("dispatch {id}: done (evidence: {evidence})");
    Ok(())
}

fn review_fail_face(c: &Connection, id: i64, reason: &str) -> Result<()> {
    let escalated = ledger::review_fail(c, id, reason)?;
    println!("dispatch {id}: bounced back to the seat (reason recorded)");
    if escalated {
        println!("ESCALATED: {id} rejected >=2 times — orchestrator must intervene");
    }
    Ok(())
}

/// The checker seat face (GATE-002): one idempotent pass over the review
/// backlog, or one dispatch by id. Verdicts print one line each; the exit
/// code is about the checker, never about the work it judged.
fn review_auto_face(c: &Connection, only: Option<i64>) -> Result<()> {
    let opts = scheduler::review_check::Options::from_env();
    let tick = scheduler::review_check::auto_tick(c, only, &opts)?;
    if tick.busy {
        println!("review auto: another checker tick is running; nothing done");
        return Ok(());
    }
    for o in &tick.outcomes {
        match &o.log {
            Some(log) => println!(
                "dispatch {} ({}): {} — {} [{}]",
                o.id,
                o.seat,
                o.verdict.as_str(),
                o.detail,
                log.display()
            ),
            None => println!(
                "dispatch {} ({}): {} — {}",
                o.id,
                o.seat,
                o.verdict.as_str(),
                o.detail
            ),
        }
    }
    if let Some(id) = only {
        if tick.outcomes.is_empty() {
            println!("dispatch {id}: not in the review state; nothing to check");
        }
    }
    let (p, f, s, d) = tick.counts();
    println!("review auto: {p} passed, {f} failed, {s} skipped, {d} deferred");
    Ok(())
}

/// `fleetd cred [check|resolve] <IDENTITY/ITEM/FIELD>` (VAULT-001). `check`
/// is the safe face: backend, source, length and a sha256 prefix. `resolve`
/// is the one face that prints the value, for `$(fleetd cred resolve …)`;
/// nothing else reaches stdout. Each call writes one `cred.resolved` /
/// `cred.denied` row (reference + backend + the typed error, never the
/// value). A malformed reference gets no row: a token pasted where a
/// reference belongs must not land in the ledger.
fn cred_face(args: &[String]) -> Result<()> {
    let provider = vault::from_env().context("no credential backend")?;
    let Some((mode, raw)) = args
        .split_first()
        .map(|(m, rest)| (m.as_str(), rest.first()))
    else {
        println!(
            "credential backend {} (source {}); usage: fleetd cred check <IDENTITY/ITEM/FIELD>  (length + sha256 prefix, never the value)",
            provider.kind(),
            provider.source()
        );
        println!("                                       fleetd cred resolve <IDENTITY/ITEM/FIELD>  (the value, for $(...))");
        return Ok(());
    };
    let Some(raw) = raw else {
        anyhow::bail!("usage: fleetd cred {mode} <IDENTITY/ITEM/FIELD>");
    };
    anyhow::ensure!(
        matches!(mode, "check" | "resolve"),
        "usage: fleetd cred check|resolve <IDENTITY/ITEM/FIELD> (got {mode})"
    );
    let r = fleetd_core::cred::SecretRef::parse(raw).map_err(|e| anyhow::anyhow!("{e}"))?;
    let line = format!(
        "backend={} source={} ref={r}",
        provider.kind(),
        provider.source()
    );
    match provider.fetch(&r) {
        Ok(secret) => {
            cred_note(
                "cred.resolved",
                &format!(
                    "{line} len={} sha256={} face={mode}",
                    secret.len(),
                    secret.fingerprint()
                ),
            );
            if mode == "check" {
                println!(
                    "ok {line} len={} sha256={}",
                    secret.len(),
                    secret.fingerprint()
                );
            } else {
                println!("{}", secret.expose());
            }
            Ok(())
        }
        Err(e) => {
            cred_note("cred.denied", &format!("{line} face={mode} error={e}"));
            anyhow::bail!("{e}")
        }
    }
}

fn cred_note(kind: &str, note: &str) {
    if let Ok(c) = ledger::open() {
        let _ = ledger::record_event(
            &c,
            &scheduler::loadwatch::ledger_self_name(),
            kind,
            None,
            Some(note),
        );
    }
}

/// Restores GITHUB_TOKEN to what it was before the update face exported
/// its token, so nothing downstream of the face sees it.
#[derive(Debug)]
struct UpdateToken(Option<std::ffi::OsString>);

impl Drop for UpdateToken {
    fn drop(&mut self) {
        match &self.0 {
            Some(v) => std::env::set_var("GITHUB_TOKEN", v),
            None => std::env::remove_var("GITHUB_TOKEN"),
        }
    }
}

/// `[update] token_ref` (VAULT-001; D10 reserved the hook): resolve the
/// reference through the credential seam and hand the value to the gh
/// children as `GITHUB_TOKEN`. `gh api` (artifact label) and `gh run
/// download` (windows artifact) both inherit the environment, so the
/// scheduler is not touched. One ledger row, reference + fingerprint, never
/// the value. Unset = the box's own gh login, nothing is exported.
fn export_update_token(cfg: Option<&FleetConfig>) -> Result<UpdateToken> {
    let previous = std::env::var_os("GITHUB_TOKEN");
    let Some(raw) = cfg.and_then(|c| c.update.token_ref.as_deref()) else {
        return Ok(UpdateToken(previous));
    };
    let r = fleetd_core::cred::SecretRef::parse(raw)
        .map_err(|e| anyhow::anyhow!("[update] token_ref: {e}"))?;
    let provider = vault::from_env().context("[update] token_ref: no credential backend")?;
    let secret = provider
        .fetch(&r)
        .map_err(|e| anyhow::anyhow!("[update] token_ref {r} via {}: {e}", provider.kind()))?;
    std::env::set_var("GITHUB_TOKEN", secret.expose());
    println!(
        "update: token {r} via {} (len={} sha256={})",
        provider.kind(),
        secret.len(),
        secret.fingerprint()
    );
    cred_note(
        "cred.resolved",
        &format!(
            "backend={} source={} ref={r} len={} sha256={} face=update",
            provider.kind(),
            provider.source(),
            secret.len(),
            secret.fingerprint()
        ),
    );
    Ok(UpdateToken(previous))
}

/// CLI serve path: flags respected (`--port`, `--public`, `--bind host:port`,
/// `--no-scheduler`, `--no-agent`, `--no-iroh`, `--no-tmux-hooks`). Bind resolution (FLEETD-DASHBOARD-001): default
/// loopback < config `[serve] bind` < CLI flags. Config load is best-effort —
/// serve must not depend on fleet.toml being valid.
fn run_serve_cli(args: &[String]) -> Result<()> {
    // Queue durability gate (SRCQUEUE-001 persistence increment ②): before
    // any other face touches the ledger, probe task_queue through a raw
    // connection — a corrupt table recovers from the newest snapshot here,
    // at boot, while no other connection holds the db.
    match store::queue_snapshot::restore_if_corrupt() {
        Ok(true) => eprintln!("fleetd serve: task queue recovered from snapshot"),
        Ok(false) => {}
        Err(e) => return Err(e.context("fleetd serve: queue recovery failed")),
    }
    // Drain flag is a crash-survivable byproduct, never a wish: a serve
    // that (re)starts always resumes dispatch. The pre-restart drain
    // either finished (update swapped the binary) or died with the
    // process — either way the new process starts clean.
    if let Ok(c) = store::ledger::open() {
        match store::queue::drain_since(&c) {
            Ok(Some(since)) => {
                store::queue::drain_set(&c, false, since)?;
                let _ = store::ledger::record_event(
                    &c,
                    &scheduler::loadwatch::ledger_self_name(),
                    "drain_cleared",
                    None,
                    Some("serve start: dispatch resumed"),
                );
                eprintln!("fleetd serve: dispatch drain flag cleared at start");
            }
            Ok(None) => {}
            Err(e) => eprintln!("fleetd serve: drain flag read failed: {e:#}"),
        }
    }
    // Schema ahead of this binary (VERSION-NEGOT-001, graceful upgrade):
    // the ledger opened read-only. Say so once, loudly, and skip the
    // write-side loops (queue/cron) — their writes would only error.
    if let Some((db, binary)) = store::ledger::schema_degraded() {
        eprintln!(
            "fleetd serve: LEDGER READ-ONLY — schema {db} > binary schema {binary}; upgrade this binary. Queue dispatch and cron jobs are idle."
        );
    }
    let mut port: u16 = fleetd_core::config::DEFAULT_PORT;
    let mut bind = "127.0.0.1".to_string();
    // One line in the journal naming the file serve actually read.
    match FleetConfig::load_with_source(None) {
        Ok((c, p)) => {
            eprintln!("fleetd serve: config {}", p.display());
            if let Some(b) = c.serve.bind {
                match fleetd_core::config::parse_bind(&b) {
                    Some((h, p)) => {
                        bind = h;
                        port = p;
                    }
                    None => eprintln!("fleetd serve: ignoring unparseable [serve] bind ({b})"),
                }
            }
        }
        Err(e) => eprintln!("fleetd serve: fleet config not loaded ({e:#})"),
    }
    let flag = |name: &str| -> Option<&str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    if let Some(p) = flag("--port").and_then(|p| p.parse::<u16>().ok()) {
        port = p;
    }
    if args.iter().any(|a| a == "--public") {
        bind = "0.0.0.0".to_string();
    }
    if let Some(b) = flag("--bind") {
        match fleetd_core::config::parse_bind(b) {
            Some((h, p)) => {
                bind = h;
                port = p;
            }
            None => eprintln!("fleetd serve: ignoring unparseable --bind (want host:port)"),
        }
    }
    // SERVE-NO-IROH-001: scratch/test serves stay side-effect-free. These
    // flags (or their FLEETD_NO_IROH / FLEETD_NO_TMUX_HOOKS=1 env forms)
    // skip the iroh endpoint bind and the tmux death-awareness install —
    // nothing listens beyond the faces the scratch serve was explicitly
    // given, and the machine's global tmux server is never touched.
    let no_iroh = args.iter().any(|a| a == "--no-iroh")
        || std::env::var("FLEETD_NO_IROH").map(|v| v == "1").unwrap_or(false);
    let no_tmux_hooks = args.iter().any(|a| a == "--no-tmux-hooks")
        || std::env::var("FLEETD_NO_TMUX_HOOKS").map(|v| v == "1").unwrap_or(false);
    // Pure control plane (CLI-002): `--no-agent` keeps this box from
    // executing — dispatch skips its own [[hosts]] entry. Same switch as
    // FLEETD_NO_AGENT=1 or `[flagship] agent_enabled=false` in fleet.toml;
    // the flag wins over both for this process.
    if args.iter().any(|a| a == "--no-agent") {
        fleetd_core::config::set_agent_enabled(Some(false));
    } else if args.iter().any(|a| a == "--agent") {
        fleetd_core::config::set_agent_enabled(Some(true));
    }
    if !fleetd_core::config::agent_enabled() {
        eprintln!("fleetd serve: agent disabled on this box (pure control plane; dispatch skips its own host entry)");
    }
    // Degraded (schema ahead): cron and queue both write — run neither.
    if store::ledger::schema_degraded().is_some() {
        eprintln!("fleetd serve: cron and queue loops not started (ledger read-only)");
    } else if !args.iter().any(|a| a == "--no-scheduler") {
        std::thread::spawn(|| {
            sched::serve(|| {
                let c = store::ledger::open()?;
                scheduler::jobs::tick(&c)
            });
        });
        // Built-in queue jobs (SRCQUEUE-001 persistence + archive): the
        // RDB-style snapshot (300s or 50 writes, gated inside) and the
        // 24h-terminal archiver. job_add upserts, so the command's exe
        // path refreshes on every boot — a selfupdate never leaves the
        // cron pointing at a dead binary.
        if let Ok(c) = store::ledger::open() {
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "fleetd".to_string());
            if let Err(e) = scheduler::jobs::job_add(
                &c,
                "queue-snapshot",
                "every 1m",
                &format!("{exe} queue snapshot-tick"),
            ) {
                eprintln!("fleetd serve: queue-snapshot job registration failed: {e:#}");
            }
            if let Err(e) = scheduler::jobs::job_add(
                &c,
                "queue-archive",
                "every 60m",
                &format!("{exe} queue archive-tick"),
            ) {
                eprintln!("fleetd serve: queue-archive job registration failed: {e:#}");
            }
            // LOADGUARD-001 cron fallback: water-level sampling survives a
            // dead serve (same pattern as the infra-check job).
            if let Err(e) = scheduler::jobs::job_add(
                &c,
                "load-sample",
                "every 1m",
                &format!("{exe} load sample"),
            ) {
                eprintln!("fleetd serve: load-sample job registration failed: {e:#}");
            }
        }
        // Global task queue loop (FLEETD-QUEUE-001): every 5 s reclaim
        // dead claims and drain the queue by priority. Shares the
        // scheduler kill switch; ships without fleet.toml simply skip it.
        static LAST_CI_CHECK_SWAP: std::sync::atomic::AtomicI64 =
            std::sync::atomic::AtomicI64::new(0);
        // DEAD-SEAT-001: the previous tmux snapshot (seats this flagship
        // has actually hosted) and the sweep throttle. First round only
        // learns the snapshot — judging seats before we have seen tmux
        // once would requeue work on seats we cannot vouch for.
        static LAST_LOCAL_SEATS: std::sync::Mutex<Option<Vec<String>>> =
            std::sync::Mutex::new(None);
        static LAST_DEAD_SEAT_SWAP: std::sync::atomic::AtomicI64 =
            std::sync::atomic::AtomicI64::new(0);
        if let Ok(qcfg) = FleetConfig::load(None) {
            std::thread::spawn(move || loop {
                // Sleep in slices so a Stop-hook wakeup (WEBHOOK-001 item 4:
                // seat idle -> drain now, all sources) cuts the wait short.
                for _ in 0..50 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if scheduler::events::take_queue_wakeup() {
                        break;
                    }
                }
                let Ok(c) = store::ledger::open() else {
                    continue;
                };
                if let Err(e) = queue_tick(&qcfg, &c) {
                    eprintln!("fleetd queue tick: {e:#}");
                }
                // WEBHOOK-001 supplement: sweep due ci_check_pending rows
                // (60 s cadence — the loop itself runs every ~5 s). Each
                // due repo runs the existing sync_ci; a consumed row that
                // found a failure lands its ci-fail job like a webhook
                // would, so the delayed path needs no public address.
                let now = store::loadsample::now_secs();
                if now >= LAST_CI_CHECK_SWAP.load(std::sync::atomic::Ordering::Relaxed) {
                    LAST_CI_CHECK_SWAP.store(now + 60, std::sync::atomic::Ordering::Relaxed);
                    let n = scheduler::sources::run_pending_ci_checks(&c);
                    if n > 0 {
                        eprintln!("fleetd ci check tick: {n} pending row(s) consumed");
                    }
                }
                // DEAD-SEAT-001 (60 s cadence): seats this flagship hosted
                // whose tmux session vanished while holding in-flight jobs
                // — requeue the work (attempt+1, dead-letter at the cap)
                // and raise seat.dead alerts. tmux unavailable = skip the
                // round (a broken tmux must never read as every seat gone);
                // seats never hosted locally are never judged.
                if now >= LAST_DEAD_SEAT_SWAP.load(std::sync::atomic::Ordering::Relaxed) {
                    LAST_DEAD_SEAT_SWAP.store(now + 60, std::sync::atomic::Ordering::Relaxed);
                    match scheduler::presence::tmux_seats_checked() {
                        Ok(live) => {
                            let known = LAST_LOCAL_SEATS
                                .lock()
                                .expect("dead-seat snapshot lock")
                                .clone()
                                .unwrap_or_default();
                            match store::queue::reclaim_dead_seats(&c, &live, &known) {
                                Ok((requeued, dead)) => {
                                    if !requeued.is_empty() || !dead.is_empty() {
                                        eprintln!(
                                            "fleetd dead-seat sweep: {} requeued, {} dead-lettered",
                                            requeued.len(),
                                            dead.len()
                                        );
                                        for seat in known.iter().filter(|s| !live.contains(s)) {
                                            let ts = store::loadsample::now_secs();
                                            let note = format!(
                                                "tmux session gone; dead-seat sweep requeued {} job(s), dead-lettered {}",
                                                requeued.len(),
                                                dead.len()
                                            );
                                            let _ = c.execute(
                                                "INSERT INTO events (ts, seat, kind, note)
                                                 VALUES (?1, ?2, 'seat.dead', ?3)",
                                                rusqlite::params![ts, seat, note],
                                            );
                                        }
                                    }
                                }
                                Err(e) => eprintln!("fleetd dead-seat sweep: {e:#}"),
                            }
                            if let Ok(mut slot) = LAST_LOCAL_SEATS.lock() {
                                *slot = Some(live);
                            }
                        }
                        Err(e) => {
                            eprintln!("fleetd dead-seat sweep: tmux unavailable, skipped ({e})")
                        }
                    }
                }
            });
            // CI poll fallback (WEBHOOK-001 item 3): sweep every active
            // repo (commit activity within 24 h) every 10 min, so a lost
            // webhook still lands its ci-fail job. Webhook enqueues make
            // the sweep a no-op via the same 600 s rate limit.
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(600));
                let Ok(c) = store::ledger::open() else {
                    continue;
                };
                for repo in scheduler::sources::active_repos() {
                    if let Err(e) = scheduler::sources::sync_ci(&c, &repo) {
                        eprintln!("fleetd ci poll: {repo}: {e:#}");
                    }
                }
            });
        }
        // LOADGUARD-001 load tick: local water levels every 60 s, remote
        // ships every 5th round (300 s, resources-probe cadence). Best
        // effort — a sampling failure never takes the serve down.
        if let Ok(lcfg) = FleetConfig::load(None) {
            std::thread::spawn(move || {
                let mut round: u64 = 0;
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    round += 1;
                    if let Err(e) = scheduler::loadwatch::load_tick(&lcfg, round) {
                        eprintln!("fleetd load tick: {e:#}");
                    }
                }
            });
        }
    }
    // Death-aware tmux layer (FLEETD-TMUXHOOK-001): global remain-on-exit +
    // pane-died/session-closed hooks posting pane_died to /v1/events. The
    // watch re-ensures each round, so a tmux server restart heals itself.
    if no_tmux_hooks {
        eprintln!("fleetd: tmux death-awareness skipped (--no-tmux-hooks)");
    } else if scheduler::presence::ensure_tmux_death_awareness(port) {
        eprintln!("fleetd: tmux death-awareness installed (remain-on-exit, pane-died hooks)");
    }
    // Presence watch (FLEETD-PRESENCE-001): reconcile seat liveness into the
    // presence table every 60 s, independent of the job scheduler flag. With
    // `--no-tmux-hooks` (SERVE-NO-IROH-001) the rounds only reconcile: the
    // watch would otherwise re-install the death hooks within a minute, so
    // skipping the startup install alone would not keep a scratch serve
    // side-effect-free.
    std::thread::spawn(move || scheduler::presence::watch_forever(port, !no_tmux_hooks));
    // Dead-row reaper (DASH-TRUTH-001 ③): the tasks-table reaper's only
    // resident driver was the machine-pool tick, which idles when no
    // machine jobs flow — dispatched rows piled up for days and every
    // open-work count counted the corpses. This pass runs unconditionally,
    // every 15 min: quiet-log rows and unsignalled rows past the hard age
    // stamp 'skipped', finished dispatch rows missing their finished_at
    // get it.
    std::thread::spawn(|| scheduler::reap::watch_forever());
    // Fleet health mirror (TRAY-SEATS-EMPTY): a ship pulls the flagship's
    // /v1/health into ~/.fleetd/fleet-health.json every 60 s so the tray
    // seats block and `fleetd health` show the whole fleet. Not configured
    // as a ship (no FLEETD_FLAGSHIP_URL) = this serve IS the flagship, its
    // health is already fleet-wide — the loop idles.
    std::thread::spawn(|| scheduler::fleet_health::mirror_loop());
    // Machine pool (FLEETD-SCHED-MACHINE-001): the CSP runtime face. One
    // resident pool per serve process; the scheduler select loop keeps the
    // /v1/machines snapshot fresh on its reconcile tick (job/event sources
    // stay open for future server-side routing). Best effort: ships without
    // fleet.toml have no pool and the face reads [].
    if let Ok(pool_cfg) = fleetd_core::config::FleetConfig::load(None) {
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(_) => return,
            };
            rt.block_on(async move {
                let machines = fleetd_core::machine::build_machines(&pool_cfg, false);
                let stats_pool = fleetd_core::machine::Pool::new(machines.clone());
                let sched_pool = fleetd_core::machine::Pool::new(machines);
                let snapshot = std::sync::Arc::new(std::sync::RwLock::new(Vec::new()));
                scheduler::events::publish_machines(std::sync::Arc::clone(&snapshot));
                let (_ptx, prx) = tokio::sync::mpsc::channel::<fleetd_core::machine::Job>(16);
                let (_etx, erx) = tokio::sync::mpsc::channel::<String>(16);
                let snap = std::sync::Arc::clone(&snapshot);
                let reap_cfg = std::sync::Arc::new(pool_cfg);
                let sched = fleetd_core::machine::Scheduler::new(
                    sched_pool,
                    prx,
                    erx,
                    std::sync::Arc::new(|_: &str| {}),
                    std::sync::Arc::new(move || {
                        // MACHINE-ACCOUNTING-001: release adopted CLI jobs
                        // whose seat posted a finish event (Stop hooks land
                        // in the ledger even when the hook's direct POST to
                        // this process fails), then publish the merged
                        // snapshot — CLI-routed jobs add to the mailbox's
                        // own running count.
                        scheduler::events::drain_adopt_releases_from_ledger();
                        // BOARD-R2: headless `claude -p` turns post no Stop
                        // hook, so adopted rows never release and running
                        // stuck until the 24h TTL (12-05 field evidence: 30s
                        // double sample 9 -> 9 while the process count was
                        // 0). A seat log quiet past the idle window is the
                        // same finish signal — reap those rows so running
                        // falls within one window. No signal never reaps.
                        for id in fleetd_core::adopt::reap_quiet(
                            &reap_cfg.hosts,
                            scheduler::events::now_secs(),
                            fleetd_core::jobstatus::IDLE_DONE_SECS,
                        ) {
                            eprintln!("machines: running released, seat log quiet: {id}");
                        }
                        // BOARD-R3: the tasks-table reaper — the launcher's
                        // job-done callback is the fast close; this pass
                        // catches everything it misses (old rows, a watcher
                        // that never fired, the flagship down at exit). No
                        // signal never closes; rows younger than the window
                        // are never candidates; the per-tick scan cap keeps
                        // a big orphan backlog from turning one 30 s tick
                        // into an ssh storm (probes are ≤ distinct
                        // host/repo groups, and the next tick picks up the
                        // rest).
                        match store::ledger::open() {
                            Ok(c) => match store::ledger::close_stale_tasks(
                                &c,
                                &reap_cfg.hosts,
                                scheduler::events::now_secs(),
                                fleetd_core::jobstatus::STALE_DONE_SECS,
                                scheduler::reap::HARD_AGE_SECS,
                                200,
                            ) {
                                Ok(ids) => {
                                    for id in ids {
                                        eprintln!("tasks: stale-completed closed: {id}");
                                    }
                                }
                                Err(e) => eprintln!("tasks: stale reaper error: {e}"),
                            },
                            Err(e) => eprintln!("tasks: stale reaper cannot open the ledger: {e}"),
                        }
                        if let Ok(mut w) = snap.write() {
                            *w = fleetd_core::adopt::merge_into(
                                stats_pool.stats(),
                                scheduler::events::now_secs(),
                            );
                        }
                    }),
                );
                sched.run(std::time::Duration::from_secs(30)).await;
            });
        });
    }
    // Self-update loop (FLEETD-SELFBUILD-001, T2): every 6 h the flagship
    // checks origin/main; behind + idle -> pull, rebuild, restart. Only a
    // failure after the swap started rolls the binary back; a failed check
    // or a busy/dirty checkout leaves everything untouched. The checkout is
    // derived from the binary, never from this process's cwd ($HOME here).
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(6 * 3600));
        let line = scheduler::selfupdate::auto_tick();
        eprintln!("fleetd selfupdate: {line}");
    });
    // Transport faces (D-1): the local IPC face is the default (unix=AF_UNIX
    // ~/.fleetd/flagship.sock, windows=named pipe \\.\pipe\flagship); TCP HTTP
    // comes only with an explicit --http. 2026-11-29 user order: windows no
    // longer defaults to loopback TCP (the TRAY-001 deviation from D-1 has
    // been backfilled as serve_on_named_pipe). --http keeps BOTH faces for relay.
    // TCP also comes up when [serve] bind is configured: that key IS the
    // explicit user intent behind the dashboard face (FLEETD-DASHBOARD-001,
    // bind="0.0.0.0:3790" for ZT-net boards) — plain `serve` must not lose
    // it just because --http is absent (regression caught live 2026-11-29).
    let serve_cfg = FleetConfig::load(None).ok();
    let http = args.iter().any(|a| a == "--http")
        || serve_cfg
            .as_ref()
            .map(|c| c.serve.bind.is_some())
            .unwrap_or(false);
    // IROH-001: flagship-side iroh accept face (best effort — a failed bind
    // never takes serve down; HTTP fallback keeps the fleet on its feet).
    // IROH-007: the config is also a pin source (`[[hosts]] iroh_id`).
    if no_iroh {
        eprintln!("fleetd: iroh faces skipped (--no-iroh)");
    } else {
        start_iroh_face(serve_cfg.as_ref());
        // IROH-HB-PERIODIC: on a ship (FLEETD_FLAGSHIP_URL set) the periodic
        // liveness beat to the flagship; without the variable it is one line.
        scheduler::iroh_liveness::start_from_env();
        // GATEWAY-FORWARD-001: on a ship, the loopback listener forwarding LLM
        // traffic to the flagship's gateway over the mesh; without a flagship
        // configured it is one line and nothing listens. The tunnel rides the
        // iroh mesh, so `--no-iroh` skips it together with the faces above.
        scheduler::gateway::start_from_env();
    }
    #[cfg(unix)]
    {
        if http {
            let uds = scheduler::events::flagship_socket_path();
            std::thread::spawn(move || {
                if let Err(e) = events::serve_on_unix(&uds) {
                    eprintln!("fleetd unix socket face: {e:#}");
                }
            });
            events::serve_on(&bind, port)?;
        } else {
            events::serve_on_unix(&scheduler::events::flagship_socket_path())?;
        }
    }
    #[cfg(windows)]
    {
        // FLEETD-TRAY-002: flagship.sock (AF_UNIX via WinSock) is always
        // listening — the tray's face, no HTTP on its wire. D-1 named pipe
        // stays for the machines CLI; TCP only with --http.
        let sock = scheduler::events::flagship_socket_path();
        std::thread::spawn(move || {
            if let Err(e) = events::serve_on_unix(&sock) {
                eprintln!("fleetd flagship socket face: {e:#}");
            }
        });
        if http {
            let bind_copy = bind.clone();
            std::thread::spawn(move || {
                if let Err(e) = events::serve_on(&bind_copy, port) {
                    eprintln!("fleetd tcp face: {e:#}");
                }
            });
        }
        // hold the main thread on the pipe loop; it never returns normally.
        if let Err(e) = events::serve_on_named_pipe("\\\\.\\pipe\\flagship") {
            eprintln!("fleetd named pipe face: {e:#}");
        }
    }
    Ok(())
}

/// SCM path (windows, `--service` arg from `sc create`): fixed flags —
/// scheduler on, loopback bind (the service IS the flagship).
#[cfg(target_os = "windows")]
pub fn run_serve_from_service() -> anyhow::Result<()> {
    let args = vec![
        "fleetd".to_string(),
        "serve".to_string(),
        "--port".to_string(),
        fleetd_core::config::DEFAULT_PORT.to_string(),
    ];
    run_serve_cli(&args)
}

#[cfg(not(target_os = "windows"))]
pub fn run_serve_from_service() -> anyhow::Result<()> {
    anyhow::bail!("SCM service face is windows-only")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that mutate process env (FLEETD_DB / HOME) take this lock:
    /// two save/restore windows running concurrently revert each other
    /// mid-test (a restored var silently retargets the other test's
    /// ledger::open — DISPATCH-LEDGER-001 suite run caught the vault test
    /// red exactly this way).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn stream_park_reason_names_each_cause() {
        // A free local seat with no same-repo job in flight and an idle
        // turn queue dispatches — no note.
        assert_eq!(stream_park_reason(true, false, false), None);
        // Each blocker gets its own note so the ledger distinguishes a
        // permanent gate (no local host) from a transient busy seat.
        let gated = stream_park_reason(false, false, false).unwrap();
        assert!(gated.contains("no local host"));
        assert_ne!(Some(gated), Some(stream_park_reason(true, true, false).unwrap()));
        assert!(stream_park_reason(true, true, false).unwrap().contains("in flight"));
        assert!(stream_park_reason(true, false, true).unwrap().contains("turn running"));
        // A gated host outranks busy/held: the permanent cause is the one
        // worth surfacing even when the seat is also busy.
        assert_eq!(
            stream_park_reason(false, true, true),
            stream_park_reason(false, false, false)
        );
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    /// A scratch ledger for one test; the caller holds ENV_LOCK.
    fn scratch_ledger(name: &str) -> rusqlite::Connection {
        let dir = std::env::temp_dir().join(format!("fleetd-preempt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = ledger::open().unwrap();
        c
    }

    /// Seed one running victim (delivered to `seat`) and one queued
    /// waiter; returns (victim_id, waiter_row).
    fn preempt_seed(c: &rusqlite::Connection, victim_pri: i64, waiter_pri: i64) -> (String, store::queue::QueueRow) {
        let victim_path = std::env::temp_dir().join(format!("preempt-victim-{}.md", now()));
        std::fs::write(&victim_path, "# victim\nacceptance: resume later\n").unwrap();
        let victim = store::queue::submit(c, victim_path.to_str().unwrap(), "r", victim_pri, true).unwrap();
        store::queue::claim_next(c, "serve").unwrap();
        store::queue::mark_delivered(c, &victim, "seat-x").unwrap();
        let waiter_path = std::env::temp_dir().join(format!("preempt-waiter-{}.md", now()));
        std::fs::write(&waiter_path, "# waiter\nacceptance: urgent\n").unwrap();
        let waiter_id = store::queue::submit(c, waiter_path.to_str().unwrap(), "r", waiter_pri, true).unwrap();
        let waiter = store::queue::get_row(c, &waiter_id).unwrap();
        (victim, waiter)
    }

    fn event_count(c: &rusqlite::Connection, kind: &str) -> i64 {
        c.query_row(
            "SELECT count(*) FROM events WHERE kind = ?1",
            [kind],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// QUEUE-EDIT-001: reprioritising and body-editing amend in place, keeping
    /// the attempt counter and audit trail that `fail` + resubmit would burn.
    #[test]
    fn queue_edit_changes_priority_and_body_in_place() {
        let _env = ENV_LOCK.lock().unwrap();
        let c = scratch_ledger("edit");
        let md = std::env::temp_dir().join(format!("preempt-edit-{}.md", now()));
        std::fs::write(&md, "# v1\nacceptance: one\n").unwrap();
        let id = store::queue::submit(&c, md.to_str().unwrap(), "r", 3, true).unwrap();

        // Priority edit: clamped, and the audit trail survives untouched.
        let edited = store::queue::set_priority(&c, &id, 99).unwrap();
        assert_eq!(edited.priority, 9); // clamped into 0..=9
        assert_eq!(edited.attempt, 0, "edit must not burn the attempt counter");
        assert_eq!(edited.claimed_by, None);
        let bumped = store::queue::set_priority(&c, &id, 1).unwrap();
        assert_eq!(bumped.priority, 1);

        // Body edit: rewrites task_brief and re-derives `requires` from the new
        // header — the gate was read once at submit, so it must follow the edit.
        let with_caps = "# v2\n[requires: android-real]\nacceptance: two\n";
        let body = store::queue::set_task_body(&c, &id, Some(with_caps)).unwrap();
        assert_eq!(body.task_brief.as_deref(), Some(with_caps));
        assert!(
            body.requires.contains("android-real"),
            "requires must be re-parsed from the edited body, got {}",
            body.requires
        );

        // Dropping the caps header releases the hold.
        let no_caps = store::queue::set_task_body(&c, &id, Some("# v3\n")).unwrap();
        assert_eq!(no_caps.requires, "[]");
        assert_eq!(no_caps.priority, 1, "a body edit must not touch priority");

        // An unknown id is an error, not a silent no-op.
        assert!(store::queue::set_priority(&c, "nope", 1).is_err());

        // A terminal row rejects both edits — this is the property that keeps
        // the edit face honest: a `done`/`failed`/`skipped` job cannot be
        // quietly moved, since claim_next never selects a terminal row and the
        // change would be invisible.
        store::queue::mark_skipped(&c, &id, "gate check").unwrap();
        assert_eq!(store::queue::get_row(&c, &id).unwrap().status, "skipped");
        assert!(
            store::queue::set_priority(&c, &id, 1).is_err(),
            "priority edit must reject a skipped row"
        );
        assert!(
            store::queue::set_task_body(&c, &id, Some("# too late\n")).is_err(),
            "body edit must reject a skipped row"
        );
    }

    /// QUEUE-GET-001: the per-id read face must show who holds the job, when
    /// it heart-beated, and where its evidence landed — plus the brief body.
    #[test]
    fn queue_get_renders_holder_heartbeat_and_evidence() {
        let _env = ENV_LOCK.lock().unwrap();
        let c = scratch_ledger("get");
        let md = std::env::temp_dir().join(format!("preempt-get-{}.md", now()));
        std::fs::write(&md, "# get body\nacceptance: visible\n").unwrap();
        // QUEUE-CLAIM-ORDER-001: a bound seat only claims its own repo, so the
        // seeded job must carry repo = seat or claim_next cannot see it.
        let id = store::queue::submit(&c, md.to_str().unwrap(), "seat-x", 3, true).unwrap();
        // Queued: nobody holds it, no heartbeat, no evidence yet.
        let queued = store::queue::get_row(&c, &id).unwrap();
        let q = queue_get_render(&queued, false);
        assert!(q.contains("status       queued"), "{q}");
        assert!(q.contains("claimed_by   -"), "{q}");
        assert!(q.contains("priority     3"), "{q}");
        assert!(q.contains("--- task body ---\n# get body"), "{q}");

        // Claimed + delivered + heart-beated: the face must expose all three.
        store::queue::claim_next(&c, "seat-x").unwrap();
        store::queue::mark_delivered(&c, &id, "seat-x").unwrap();
        store::queue::heartbeat(&c, &id, "seat-x").unwrap();
        let held = store::queue::get_row(&c, &id).unwrap();
        let h = queue_get_render(&held, false);
        assert!(h.contains("claimed_by   seat-x"), "{h}");
        assert!(h.contains("heartbeat_at 202"), "{h}");
        assert!(h.contains("attempt      "), "{h}");
        // --brief is body-only, no metadata header.
        assert_eq!(queue_get_render(&held, true), store::queue::task_body(&held));
    }

    /// QUEUE-002 tier 2: a live session gets Esc, the job returns to
    /// queued for resume, and the execution is audited on the seat.
    #[test]
    fn preempt_exec_evicts_a_live_session_and_resumes_the_job() {
        let _env = ENV_LOCK.lock().unwrap();
        let c = scratch_ledger("evict");
        let (victim, waiter) = preempt_seed(&c, 6, 5);
        let sent: std::cell::RefCell<Vec<(String, String)>> = std::cell::RefCell::new(Vec::new());
        let send = |seat: &str, keys: &str| {
            sent.borrow_mut().push((seat.to_string(), keys.to_string()));
            true
        };
        let alive = |_: &str| true;

        let action = fleetd_core::queue::PreemptAction::SessionEvict { victim: victim.clone() };
        let running = store::queue::running_rows(&c).unwrap();
        assert!(execute_preempt(&c, &action, &waiter, &running, &send, &alive).unwrap());
        assert_eq!(sent.into_inner(), vec![("seat-x".to_string(), "Escape".to_string())]);
        let row = store::queue::get_row(&c, &victim).unwrap();
        assert_eq!(row.status, "queued", "evicted for resume, not failed");
        assert_eq!(row.claimed_by, None);
        assert_eq!(event_count(&c, "queue.preempt.session"), 1);
    }

    /// QUEUE-002 tier 3: the kill sends C-c and fails the job outright.
    #[test]
    fn preempt_exec_kills_and_fails_the_victim() {
        let _env = ENV_LOCK.lock().unwrap();
        let c = scratch_ledger("kill");
        let (victim, waiter) = preempt_seed(&c, 9, 5);
        let sent: std::cell::RefCell<Vec<(String, String)>> = std::cell::RefCell::new(Vec::new());
        let send = |seat: &str, keys: &str| {
            sent.borrow_mut().push((seat.to_string(), keys.to_string()));
            true
        };
        let alive = |_: &str| true;

        let action = fleetd_core::queue::PreemptAction::ProcessKill { victim: victim.clone() };
        let running = store::queue::running_rows(&c).unwrap();
        assert!(execute_preempt(&c, &action, &waiter, &running, &send, &alive).unwrap());
        assert_eq!(sent.into_inner(), vec![("seat-x".to_string(), "C-c".to_string())]);
        let row = store::queue::get_row(&c, &victim).unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(event_count(&c, "queue.preempt.kill"), 1);
    }

    /// Guards: no live tmux session (a CLI claim or a remote ship), a
    /// failed send, or a victim no longer running — each leaves the queue
    /// untouched and reports "not executed".
    #[test]
    fn preempt_exec_skips_without_a_session_or_a_send_or_a_victim() {
        let _env = ENV_LOCK.lock().unwrap();
        let c = scratch_ledger("skip");
        let (victim, waiter) = preempt_seed(&c, 6, 5);
        let sent: std::cell::RefCell<Vec<(String, String)>> = std::cell::RefCell::new(Vec::new());
        let send = |seat: &str, keys: &str| {
            sent.borrow_mut().push((seat.to_string(), keys.to_string()));
            true
        };
        let action = fleetd_core::queue::PreemptAction::SessionEvict { victim: victim.clone() };

        // Dead session: no send, no transition.
        let alive = |_: &str| false;
        let running = store::queue::running_rows(&c).unwrap();
        assert!(!execute_preempt(&c, &action, &waiter, &running, &send, &alive).unwrap());
        assert!(sent.borrow().is_empty());
        assert_eq!(store::queue::get_row(&c, &victim).unwrap().status, "delivered");

        // Live session but the send fails: queue still untouched.
        let alive = |_: &str| true;
        let failing = |_: &str, _: &str| false;
        assert!(!execute_preempt(&c, &action, &waiter, &running, &failing, &alive).unwrap());
        assert_eq!(store::queue::get_row(&c, &victim).unwrap().status, "delivered");

        // The victim vanished from running_rows (settled elsewhere): no-op.
        assert!(!execute_preempt(&c, &action, &waiter, &[], &send, &alive).unwrap());
        assert_eq!(store::queue::get_row(&c, &victim).unwrap().status, "delivered");
        assert_eq!(event_count(&c, "queue.preempt.session"), 0);
        assert!(sent.into_inner().is_empty());
    }

    #[test]
    fn injected_job_header_declares_repo_for_the_bidirectional_check() {
        // REPO-BIND-001: queue_tick injects this header and dispatch()
        // verifies the repo it declares against the repo it targets. If
        // the header format drifts (repo= token renamed or dropped), the
        // verify side silently sees "no declaration" and the check dies —
        // pin the exact shape both sides agree on.
        let header = format!(
            "[fleetd-job] id={} repo={} (dispatched by flagship serve)\n\
             [fleetd-job] completion: fleetd queue done {} <seat>\n\
             [fleetd-job] liveness: fleetd queue heartbeat {} <seat>\n",
            "j123", "fleetd", "j123", "j123"
        );
        assert_eq!(
            fleetd_core::queue::parse_repo_decl(&header).as_deref(),
            Some("fleetd")
        );
    }

    #[test]
    fn tray_default_port_mirrors_the_core_constant() {
        // The tray is dependency-free on purpose, so it cannot import the
        // constant; the source text is pinned instead (include_str! is
        // relative to this file, so the check needs no working directory).
        let tray_src = include_str!("../crates/tray/src/board.rs");
        let needle = format!(
            "pub const DEFAULT_PORT: u16 = {};",
            fleetd_core::config::DEFAULT_PORT
        );
        assert!(
            tray_src.contains(&needle),
            "tray DEFAULT_PORT drifted from fleetd_core::config::DEFAULT_PORT; want `{needle}`"
        );
        assert!(
            !tray_src.contains("DEFAULT_FLAGSHIP"),
            "a flagship address belongs in dashboard.conf / FLEETD_FLAGSHIP_URL, not in the tray source"
        );
    }

    #[test]
    fn host_config_is_required_only_by_host_faces() {
        // `fleetd iroh status` showed "config required" without --config:
        // the table keyed on the first word alone and `iroh` is ledger-only.
        assert!(cmd_needs_hosts(Some("iroh"), Some("status")));
        for sub2 in [
            Some("id"),
            Some("peers"),
            Some("hb-send"),
            Some("exec"),
            Some("trust"),
            None,
        ] {
            assert!(
                !cmd_needs_hosts(Some("iroh"), sub2),
                "iroh {sub2:?} is ledger-only"
            );
        }
        assert!(cmd_needs_hosts(Some("status"), None));
        assert!(cmd_needs_hosts(None, None), "bare `fleetd` prints status");
        assert!(!cmd_needs_hosts(Some("event"), None));
        assert!(!cmd_needs_hosts(Some("mcp"), None));
    }

    #[test]
    fn trust_argv_pin_reads_host_and_id_after_the_subcommand() {
        // fleetd iroh trust <host> <endpoint-id> — rest starts at the host.
        let id: iroh::EndpointId = "a".repeat(64).parse().unwrap();
        match parse_trust_args(&argv(&["work-runner", &id.to_string()])).unwrap() {
            TrustCmd::Pin(host, got) => {
                assert_eq!(host, "work-runner");
                assert_eq!(got, id);
            }
            other => panic!("expected pin, got {other:?}"),
        }
    }

    #[test]
    fn trust_argv_unpin_and_malformed_shapes() {
        match parse_trust_args(&argv(&["--unpin", "work-runner"])).unwrap() {
            TrustCmd::Unpin(host) => assert_eq!(host, "work-runner"),
            other => panic!("expected unpin, got {other:?}"),
        }
        assert!(parse_trust_args(&argv(&[])).is_err());
        assert!(parse_trust_args(&argv(&["work-runner"])).is_err());
        assert!(parse_trust_args(&argv(&["work-runner", "not-an-id"])).is_err());
        assert!(parse_trust_args(&argv(&["--unpin"])).is_err());
    }

    #[test]
    fn callback_flag_leaves_the_task_words_in_order() {
        // CLI-002: `--callback` may sit anywhere in the tail; the task text
        // keeps its words and order, the url is returned separately.
        let (rest, url) = split_callback_flag(&argv(&[
            "fix",
            "--callback",
            "http://127.0.0.1:9/cb",
            "the",
            "build",
        ]))
        .unwrap();
        assert_eq!(rest, ["fix", "the", "build"]);
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:9/cb"));
        let (rest, url) = split_callback_flag(&argv(&["plain", "task"])).unwrap();
        assert_eq!(rest, ["plain", "task"]);
        assert!(url.is_none());
    }

    #[test]
    fn callback_flag_without_url_twice_or_unusable_is_an_error() {
        // A dangling flag is a usage error, never a silent skip.
        let e = split_callback_flag(&argv(&["fix", "--callback"]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("needs a url"), "{e}");
        let e = split_callback_flag(&argv(&[
            "--callback",
            "http://127.0.0.1:9/a",
            "--callback",
            "http://127.0.0.1:9/b",
        ]))
        .unwrap_err()
        .to_string();
        assert!(e.contains("twice"), "{e}");
        for bad in ["ftp://127.0.0.1/x", "http://", "http://127.0.0.1:99999/"] {
            assert!(
                split_callback_flag(&argv(&["fix", "--callback", bad])).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn update_token_ref_exports_the_resolved_value_and_restores_the_env() {
        // VAULT-001: the update face hands `[update] token_ref` to gh as
        // GITHUB_TOKEN through the file backend (scratch tree, scratch
        // ledger — the row lands there, never in the real one). The guard
        // puts the previous value back; a refused file exports nothing.
        let _env = ENV_LOCK.lock().unwrap();
        let scratch = std::env::temp_dir().join(format!("fleetd-cred-face-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        let secrets = scratch.join("secrets");
        std::fs::create_dir_all(secrets.join("fleet/github")).unwrap();
        let file = secrets.join("fleet/github/token");
        std::fs::write(&file, "ghp_dummy_0123456789\n").unwrap();
        set_mode(&file, 0o600);
        let saved: Vec<(String, Option<std::ffi::OsString>)> = [
            "FLEETD_CRED_BACKEND",
            "FLEETD_SECRETS_DIR",
            "FLEETD_DB",
            "GITHUB_TOKEN",
        ]
        .iter()
        .map(|k| (k.to_string(), std::env::var_os(k)))
        .collect();
        std::env::set_var("FLEETD_CRED_BACKEND", "file");
        std::env::set_var("FLEETD_SECRETS_DIR", &secrets);
        std::env::set_var("FLEETD_DB", scratch.join("ledger.db"));
        std::env::remove_var("GITHUB_TOKEN");
        let cfg: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[update]\ntoken_ref=\"fleet/github/token\"\n",
        )
        .unwrap();
        let without: FleetConfig = toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();

        // No token_ref: nothing exported, the guard is a no-op.
        {
            let _g = export_update_token(Some(&without)).unwrap();
            assert!(std::env::var_os("GITHUB_TOKEN").is_none());
        }
        // token_ref + a 0600 file: exported while the guard lives, restored after.
        {
            let _g = export_update_token(Some(&cfg)).unwrap();
            assert_eq!(
                std::env::var("GITHUB_TOKEN").unwrap(),
                "ghp_dummy_0123456789"
            );
        }
        assert!(
            std::env::var_os("GITHUB_TOKEN").is_none(),
            "restored to the previous (unset) value"
        );
        // A previous value is put back, not dropped.
        std::env::set_var("GITHUB_TOKEN", "ghp_previous");
        {
            let _g = export_update_token(Some(&cfg)).unwrap();
            assert_eq!(
                std::env::var("GITHUB_TOKEN").unwrap(),
                "ghp_dummy_0123456789"
            );
        }
        assert_eq!(std::env::var("GITHUB_TOKEN").unwrap(), "ghp_previous");
        // World-readable file: refused before anything is exported. The
        // mode gate is unix-only (file.rs checks are cfg(unix)), so on
        // windows assert the export path still works with the same file.
        #[cfg(unix)]
        {
            set_mode(&file, 0o644);
            let e = export_update_token(Some(&cfg)).unwrap_err().to_string();
            assert!(e.contains("0600"), "{e}");
            assert_eq!(std::env::var("GITHUB_TOKEN").unwrap(), "ghp_previous");
            set_mode(&file, 0o600);
        }
        // The ledger rows carry the reference and the fingerprint, not the value.
        let c = ledger::open().unwrap();
        let mut st = c
            .prepare(
                "SELECT kind, COALESCE(note,'') FROM events WHERE kind LIKE 'cred.%' ORDER BY ts",
            )
            .unwrap();
        let rows: Vec<(String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(rows.len() >= 2, "{rows:?}");
        assert!(rows.iter().all(|(k, _)| k == "cred.resolved"), "{rows:?}");
        assert!(
            rows.iter()
                .all(|(_, n)| n.contains("ref=fleet/github/token") && n.contains("face=update")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .all(|(_, n)| !n.contains("ghp_dummy") && !n.contains("ghp_previous")),
            "{rows:?}"
        );

        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn dispatch_routes_record_in_the_unified_ledger_not_the_legacy_db() {
        // DISPATCH-LEDGER-001: both routes record the tasks row through
        // dispatch_ledger_conn() -> ledger::open() — the unified ledger —
        // and never through the legacy dispatch_db_path() candidates
        // (~/.fleetd/fleetd.db, then ~/.hermes/fleetd.db). The env guard
        // also gives the test teeth: if the seam is ever reverted to
        // Connection::open(dispatch_db_path()), the open ignores FLEETD_DB,
        // lands in HOME (scratch here, never the real one) and the row
        // cannot be read back from the ledger — red, with the legacy file
        // assertion pointing at where it went.
        let _env = ENV_LOCK.lock().unwrap();
        let scratch =
            std::env::temp_dir().join(format!("fleetd-dl001-{}-{}", std::process::id(), now()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let db = scratch.join("ledger.db");
        let saved: Vec<(String, Option<std::ffi::OsString>)> = ["FLEETD_DB", "HOME"]
            .iter()
            .map(|k| (k.to_string(), std::env::var_os(k)))
            .collect();
        std::env::set_var("FLEETD_DB", &db);
        std::env::set_var("HOME", &scratch);
        let opened = dispatch_ledger_conn();
        let wrote = opened
            .as_ref()
            .ok()
            .map(|c| record_dispatch_row(c, "123-local", "local", "demo", "/tmp/task.md"));
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let conn = opened.expect("seam opens the unified ledger");
        let id = wrote.expect("tasks row inserted").expect("insert ok");
        let (host, repo, state): (String, String, String) = conn
            .query_row(
                "SELECT host, repo, state FROM tasks WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("row readable from the unified ledger");
        assert_eq!(
            (host.as_str(), repo.as_str(), state.as_str()),
            ("local", "demo", "dispatched")
        );
        // The legacy candidates the old db_path() would have opened: untouched.
        assert!(!scratch.join(".fleetd/fleetd.db").exists());
        assert!(!scratch.join(".hermes/fleetd.db").exists());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn refuse_if_flying_blocks_the_second_same_repo_order() {
        // BOARD-R4: the second dispatch-file to a repo with an open job is
        // refused with the flying id in the message; --force passes; and
        // once the row closes (callback/reaper/backfill) the gate opens by
        // itself. In-memory ledger, no host contact anywhere.
        let c = Connection::open_in_memory().unwrap();
        ledger::migrate(&c).unwrap();
        assert!(
            refuse_if_flying(&c, "rillane", false).is_ok(),
            "an empty ledger never refuses"
        );
        record_dispatch_row(&c, "1796435000-rillane", "seep", "rillane", "/tmp/t.md")
            .unwrap();
        let err = refuse_if_flying(&c, "rillane", false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("已有在飞 1796435000-rillane"), "{msg}");
        assert!(msg.contains("--force"), "{msg}");
        // Other repos are invisible to the gate.
        assert!(refuse_if_flying(&c, "kode", false).is_ok());
        // The operator's pass-through.
        assert!(refuse_if_flying(&c, "rillane", true).is_ok());
        // After the job closes, the same gate lets the next order through.
        ledger::close_task_done(&c, "1796435000-rillane", now() as i64).unwrap();
        assert!(refuse_if_flying(&c, "rillane", false).is_ok());
    }

    #[test]
    fn fallback_refused_when_the_attempt_may_have_started() {
        // DISPATCH-FALLBACK-001: a NoRelaunch-tagged machine-route error
        // (delivery timed out with the state unknown; a post-acceptance
        // lookup failed) refuses the legacy fall-through — the attempt may
        // already run on the machine, and a legacy launch would execute the
        // same task twice. Untagged errors (route refused, launch failed,
        // cancelled) may still fall back.
        assert!(legacy_fallback_allowed(&anyhow::anyhow!(
            "no machine accepted the job (all backpressured or unreachable)"
        )));
        assert!(!legacy_fallback_allowed(
            &anyhow::anyhow!("machine delivery timed out").context(NoRelaunch)
        ));
        // The tag is found anywhere in the context chain.
        let chained = anyhow::anyhow!("lookup miss")
            .context(NoRelaunch)
            .context("chosen machine vanished");
        assert!(!legacy_fallback_allowed(&chained));
    }

    #[test]
    fn fallback_eligibility_mirrors_the_pool_requires_rule() {
        // DISPATCH-FALLBACK-001: the legacy fallback filters hosts through
        // the same builder + Caps::satisfies the pool route uses — probed
        // caps participate exactly as they do at route time (RES-CAPS-001),
        // so a task the pool refused for missing `requires` cannot quietly
        // launch on an incapable host via the fallback.
        let cfg: FleetConfig = toml::from_str(
            r#"
[[hosts]]
name = "capable"
ssh = "local"
max_concurrent = 1

[[hosts]]
name = "incapable"
ssh = "local"
max_concurrent = 1
"#,
        )
        .unwrap();
        let mut host_caps = std::collections::HashMap::new();
        host_caps.insert("capable".to_string(), vec!["cargo".to_string()]);
        // With requires=["cargo"], only the host whose probed caps carry
        // cargo is eligible — the incapable one stays refused.
        let eligible = requires_eligible_hosts(&cfg, &host_caps, &["cargo".to_string()]);
        assert!(eligible.contains("capable"));
        assert!(!eligible.contains("incapable"));
        // Empty requires matches any host.
        let all = requires_eligible_hosts(&cfg, &host_caps, &[]);
        assert!(all.contains("capable") && all.contains("incapable"));
    }

    #[cfg(unix)]
    fn set_mode(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    fn set_mode(p: &Path, mode: u32) {
        let _ = (p, mode);
    }
}
