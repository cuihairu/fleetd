//! Loopback harness for the gateway forward face (GATEWAY-FORWARD-001
//! acceptance, docs/evidence/gateway-forward/): the two ends of the mesh
//! hop as separate processes, without a second `fleetd serve`.
//!
//! ```text
//! gateway_sim id           --key K                         (prints the EndpointId of K, creating it)
//! gateway_sim flagship     --key K --ledger L --http-port P --trust <ship-id> [--upstream 127.0.0.1:8081] [--max 16]
//! gateway_sim ship         --key K --ledger L --flagship http://127.0.0.1:P --listen 127.0.0.1:18081 --trust <flagship-id>
//! gateway_sim fake-upstream --port P [--hold-secs N] [--sse-chunks N --sse-every-ms M]
//! ```
//!
//! Both roles share one ledger file (`--ledger`): the pins live there, as
//! `fleetd iroh trust` writes them. The flagship prints `flagship id <id>`
//! once its endpoint is bound; the ship is given that id as `--trust` and
//! follows it exactly as serve's ship face does ([`scheduler::gateway::run_ship`]).
//! `fake-upstream` stands in for Bifrost when a deterministic upstream is
//! wanted (held connections for the concurrency gate, paced SSE chunks).

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use fleetd_core::iroh_proto;
use scheduler::{
    gateway::{self, GatewayAccept, Gate, PeerGate, ShipCfg},
    iroh_face::{self, LedgerOpener},
    iroh_liveness,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let role = args.first().map(String::as_str).unwrap_or("");
    let flag = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let number = |name: &str, default: u64| flag(name).and_then(|v| v.parse().ok()).unwrap_or(default);

    match role {
        "id" => {
            let key = flag("--key").expect("--key");
            let secret = iroh_face::load_or_create_secret(&PathBuf::from(&key)).unwrap();
            println!("{}", secret.public());
        }
        "flagship" => {
            let key = flag("--key").expect("--key");
            let ledger = flag("--ledger").expect("--ledger");
            let http_port: u16 = flag("--http-port").expect("--http-port").parse().unwrap();
            let trust = flag("--trust").expect("--trust");
            let upstream: SocketAddr = flag("--upstream")
                .unwrap_or_else(|| gateway::DEFAULT_UPSTREAM.into())
                .parse()
                .unwrap();
            let max: usize = number("--max", gateway::DEFAULT_MAX_CONNS as u64) as usize;
            let ship_id: iroh::EndpointId = trust.parse().expect("--trust is an EndpointId");
            let secret = iroh_face::load_or_create_secret(&PathBuf::from(&key)).unwrap();
            let opener = ledger_opener(PathBuf::from(&ledger));
            let c = opener().unwrap();
            iroh_face::apply_pins(&c, &[("ship".into(), ship_id)]).unwrap();
            drop(c);
            let face = iroh_face::spawn_accept_face_full(
                secret,
                Arc::new(|_, _| {}),
                Arc::new(|_, _| iroh_proto::ExecResult::refused("no exec here")),
                Some(Arc::new(GatewayAccept {
                    gate: Gate::new(max),
                    upstream,
                    peers: Arc::new(PeerGate::new([ship_id], Some(Arc::clone(&opener)))),
                })),
            );
            let ep = face.endpoint.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            println!("flagship id {}", ep.id());
            println!("flagship iroh bound {:?}", ep.bound_sockets());
            println!("flagship upstream {upstream} cap {max}");
            let doc = iroh_liveness::discovery_doc(&ep.id(), &ep.bound_sockets(), "flagship");
            let http = TcpListener::bind(("127.0.0.1", http_port)).unwrap();
            http.set_nonblocking(true).unwrap();
            println!("flagship http {}", http.local_addr().unwrap());
            let _ = std::io::stdout().flush();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                doc.len(),
                doc
            );
            loop {
                match http.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 1024];
                        let _ = s.read(&mut buf);
                        let _ = s.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) => panic!("discovery accept: {e}"),
                }
            }
        }
        "ship" => {
            let key = flag("--key").expect("--key");
            let ledger = flag("--ledger").expect("--ledger");
            let flagship = flag("--flagship").expect("--flagship");
            let listen: SocketAddr = flag("--listen").expect("--listen").parse().unwrap();
            let trust = flag("--trust").expect("--trust");
            let flagship_id: iroh::EndpointId = trust.parse().expect("--trust is an EndpointId");
            let secret = iroh_face::load_or_create_secret(&PathBuf::from(&key)).unwrap();
            let opener = ledger_opener(PathBuf::from(&ledger));
            let c = opener().unwrap();
            iroh_face::apply_pins(&c, &[("flagship".into(), flagship_id)]).unwrap();
            drop(c);
            let cfg = ShipCfg {
                listen,
                flagship_url: flagship,
                self_host: "sim-ship".into(),
                probe_secs: gateway::DEFAULT_PROBE_SECS,
                retry_secs: gateway::DEFAULT_RETRY_SECS,
                fail_threshold: gateway::DEFAULT_FAIL_THRESHOLD,
                dial_timeout: gateway::DIAL_TIMEOUT,
            };
            println!("ship id {}", secret.public());
            println!(
                "ship listen {listen} -> flagship {} (probe {}s retry {}s fail-after {})",
                cfg.flagship_url, cfg.probe_secs, cfg.retry_secs, cfg.fail_threshold
            );
            let _ = std::io::stdout().flush();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            if let Err(e) = rt.block_on(gateway::run_ship(&cfg, &secret, &opener)) {
                eprintln!("ship face stopped: {e:#}");
                std::process::exit(1);
            }
        }
        "fake-upstream" => {
            let port: u16 = flag("--port").expect("--port").parse().unwrap();
            let hold_secs = number("--hold-secs", 0);
            let sse_chunks = number("--sse-chunks", 0);
            let sse_every_ms = number("--sse-every-ms", 500);
            let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
            println!("fake-upstream {} hold {hold_secs}s sse-chunks {sse_chunks} every {sse_every_ms}ms", listener.local_addr().unwrap());
            let _ = std::io::stdout().flush();
            for s in listener.incoming() {
                let Ok(s) = s else { continue };
                std::thread::spawn(move || {
                    let served = serve(s, hold_secs, sse_chunks as usize, sse_every_ms as u64);
                    eprintln!("fake-upstream: {served}");
                });
            }
        }
        other => {
            eprintln!("gateway_sim: unknown role {other:?}; want id | flagship | ship | fake-upstream");
            std::process::exit(2);
        }
    }
}

/// A ledger opener over one file, migrated on first open (the shape serve
/// uses; the pins are plain rows).
fn ledger_opener(path: PathBuf) -> LedgerOpener {
    Arc::new(move || {
        let c = rusqlite::Connection::open(&path)?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
        store::ledger::migrate(&c)?;
        Ok(c)
    })
}

/// One fake request: drain the head (and a Content-Length body), hold,
/// answer with paced SSE chunks or a models list. Returns a log line.
fn serve(mut s: TcpStream, hold_secs: u64, sse_chunks: usize, sse_every_ms: u64) -> String {
    let started = std::time::Instant::now();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body_len) = loop {
        match s.read(&mut chunk) {
            Ok(0) => break (String::new(), 0),
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if let Some(at) = find_head_end(&raw) {
                    let head = String::from_utf8_lossy(&raw[..at]).to_string();
                    let len = head
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break (head, len);
                }
            }
            Err(e) => return format!("read request: {e}"),
        }
    };
    while raw.len() < head.len() + 4 + body_len {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
    }
    let first = head.lines().next().unwrap_or("").to_string();
    if hold_secs > 0 {
        std::thread::sleep(Duration::from_secs(hold_secs));
    }
    let body: Vec<u8> = if sse_chunks > 0 {
        let mut body = Vec::new();
        for i in 1..=sse_chunks {
            body.extend_from_slice(
                format!(
                    "data: {{\"id\":\"sim\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"chunk {i}\"}}}}]}}\n\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(b"data: [DONE]\n\n");
        body
    } else {
        br#"{"object":"list","data":[{"id":"sim-model","object":"model","owned_by":"sim"}]}"#.to_vec()
    };
    let content_type = if sse_chunks > 0 { "text/event-stream" } else { "application/json" };
    let head_out = if sse_chunks > 0 {
        format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Sim-Hold: {hold_secs}\r\n\r\n")
    } else {
        format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nX-Sim-Hold: {hold_secs}\r\n\r\n", body.len())
    };
    if s.write_all(head_out.as_bytes()).is_err() {
        return format!("{first}: client gone before the head");
    }
    if sse_chunks > 0 {
        // Walk the pre-built SSE body by events (blank-line separated) and
        // send one per tick: the pipe must deliver each as it is made.
        let mut events: Vec<&[u8]> = Vec::new();
        let mut start = 0;
        for i in 0..body.len().saturating_sub(1) {
            if body[i] == b'\n' && body[i + 1] == b'\n' {
                events.push(&body[start..=i + 1]);
                start = i + 2;
            }
        }
        if start < body.len() {
            events.push(&body[start..]);
        }
        let mut sent = Vec::new();
        for (n, ev) in events.iter().enumerate() {
            if s.write_all(ev).is_err() {
                return format!("{first}: client gone at chunk {}", n + 1);
            }
            let _ = s.flush();
            sent.extend_from_slice(ev);
            if n + 1 < events.len() {
                std::thread::sleep(Duration::from_millis(sse_every_ms));
            }
        }
        format!("{first}: {} sse chunks ({} bytes) over {} ms", events.len(), sent.len(), started.elapsed().as_millis())
    } else {
        if s.write_all(&body).is_err() {
            return format!("{first}: client gone before the body");
        }
        format!("{first}: {} bytes json after {} ms", body.len(), started.elapsed().as_millis())
    }
}

fn find_head_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}
