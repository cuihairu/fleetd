//! Ship-side periodic liveness heartbeat (IROH-HB-PERIODIC).
//!
//! Every ship's `fleetd serve` tells the flagship it is alive. Each beat
//! asks the flagship's HTTP face where to dial (`GET /v1/iroh` — the UDP
//! port is random per flagship restart, so it is discovered every beat,
//! never configured), dials the pinned EndpointId on `fleetd/hb/1` and
//! sends one [`liveness_envelope`]. The flagship refreshes the pinned
//! row's `last_seen_at` and ingests nothing; that stamp is what the route
//! face reads as agent_seen for a host that posts no events of its own.
//!
//! Spoke → hub only. The flagship's HTTP port is fixed and discoverable; a
//! ship's UDP port is neither (random per restart, no TCP face), so the
//! flagship cannot find its ships — it only listens. A flagship that runs
//! the loop finds itself in the discovery answer and goes idle.
//!
//! Configuration is environment only (ships run without a fleet.toml):
//! - `FLEETD_FLAGSHIP_URL`  `http://<flagship>:<port>` — unset: loop idle.
//! - `FLEETD_SELF_HOST`     the name this ship is pinned under; unset with
//!   a non-loopback flagship: loop idle (it would claim `local`).
//! - `FLEETD_IROH_HB_SECS`  beat interval, default 120, floor 15.
//!
//! Cadence: the first beat goes out at once (a restarted ship is visible
//! within seconds), then every interval while the flagship answers and
//! every [`RETRY_SECS`] while it does not — a flagship restart changes its
//! UDP port and the next discovery picks the new one up. Only state changes
//! are logged; a steady beat is silent.

use std::{
    io::{ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs},
    sync::Arc,
    time::{Duration, Instant},
};

use iroh::{EndpointId, SecretKey};

use fleetd_core::iroh_proto;

use crate::iroh_face::{
    self, dial_addr_many, load_or_create_secret, secret_file_path, EchoOutcome, LedgerOpener,
    HB_DIAL_TIMEOUT,
};

/// Beats per ship while the flagship answers: 5 beats inside the route
/// face's 600 s agent_seen window, so one lost beat is never a flap.
pub const DEFAULT_INTERVAL_SECS: u64 = 120;
/// Floor for the interval: a misconfigured `1` must not turn into a dial
/// storm against the flagship.
pub const MIN_INTERVAL_SECS: u64 = 15;
/// Retry cadence while the flagship does not answer: a flagship restart
/// (every update) must not cost a whole interval of `via down`.
pub const RETRY_SECS: u64 = 15;
/// Connect and read bound for the discovery GET (LAN/ZT: milliseconds).
pub const DISCOVER_TIMEOUT: Duration = Duration::from_secs(3);
/// Discovery path on the flagship's HTTP (board) face.
pub const DISCOVERY_PATH: &str = "/v1/iroh";
/// The discovery document is a few hundred bytes; anything bigger is not
/// the flagship answering.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// One ship's liveness loop configuration (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivenessCfg {
    /// `http://<flagship>:<port>` of the flagship's HTTP face, no path.
    pub flagship_url: String,
    /// The fleet host name this ship claims (`FLEETD_SELF_HOST`).
    pub self_host: String,
    /// Seconds between beats while the flagship answers.
    pub interval_secs: u64,
}

/// The flagship's HTTP face as parsed from `FLEETD_FLAGSHIP_URL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagshipTarget {
    /// Host name or address literal; names are resolved per beat.
    pub host: String,
    /// TCP port of the HTTP face.
    pub port: u16,
    /// The URL names this machine (loopback literal or `localhost`).
    pub is_loopback: bool,
}

impl LivenessCfg {
    /// Read the environment. `Ok(None)` = not configured as a ship (no
    /// `FLEETD_FLAGSHIP_URL`): the loop stays idle. `Err` = configured
    /// wrong; the caller logs it once instead of starting the loop.
    pub fn from_env() -> Result<Option<Self>, String> {
        let var = |k: &str| std::env::var(k).ok();
        Self::from_parts(
            var("FLEETD_FLAGSHIP_URL").as_deref(),
            var("FLEETD_SELF_HOST").as_deref(),
            var("FLEETD_IROH_HB_SECS").as_deref(),
        )
    }

    /// [`LivenessCfg::from_env`] with the three inputs explicit (tests).
    pub fn from_parts(
        flagship_url: Option<&str>,
        self_host: Option<&str>,
        interval: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let url = flagship_url.map(str::trim).filter(|u| !u.is_empty());
        let Some(url) = url else {
            return Ok(None);
        };
        let target = parse_flagship_url(url)?;
        let self_host = match self_host.map(str::trim).filter(|h| !h.is_empty()) {
            Some(h) => h.to_string(),
            // A loopback flagship is this machine: the claim "local" is
            // right, and the beat goes idle on the self check anyway.
            None if target.is_loopback => "local".to_string(),
            None => {
                return Err(
                    "FLEETD_FLAGSHIP_URL is set but FLEETD_SELF_HOST is not: this ship would claim \"local\" and the flagship drops it as a stranger; set both"
                        .into(),
                )
            }
        };
        let interval_secs = match interval.map(str::trim).filter(|s| !s.is_empty()) {
            None => DEFAULT_INTERVAL_SECS,
            Some(s) => {
                let v: u64 = s
                    .parse()
                    .map_err(|_| format!("FLEETD_IROH_HB_SECS={s:?} is not a number of seconds"))?;
                v.max(MIN_INTERVAL_SECS)
            }
        };
        Ok(Some(Self {
            flagship_url: format!("http://{}:{}", target.host, target.port),
            self_host,
            interval_secs,
        }))
    }

    fn target(&self) -> Result<FlagshipTarget, String> {
        parse_flagship_url(&self.flagship_url)
    }
}

/// `http://<host>:<port>` — the board face is plain LAN HTTP and the port
/// is always explicit (3790 in the fleet), so anything else is a typo and
/// refused here rather than dialed: https, a path, a missing port, a
/// userinfo part, a non-numeric port.
pub fn parse_flagship_url(url: &str) -> Result<FlagshipTarget, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("FLEETD_FLAGSHIP_URL must start with http:// (the board face is plain HTTP)")?;
    let split = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split);
    if !tail.is_empty() && tail != "/" {
        return Err("FLEETD_FLAGSHIP_URL: no path or query, want http://<host>:<port>".into());
    }
    if authority.contains('@') {
        return Err("FLEETD_FLAGSHIP_URL: userinfo is not supported".into());
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (h, p) = v6
                .split_once(']')
                .ok_or("FLEETD_FLAGSHIP_URL: unterminated [ipv6] literal")?;
            (
                h,
                p.strip_prefix(':')
                    .ok_or("FLEETD_FLAGSHIP_URL: want a port after the address")?,
            )
        }
        None => authority
            .rsplit_once(':')
            .ok_or("FLEETD_FLAGSHIP_URL: want http://<host>:<port> with an explicit port")?,
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':'))
    {
        return Err(format!("FLEETD_FLAGSHIP_URL: bad host {host:?}"));
    }
    let port: u16 = port
        .parse()
        .map_err(|_| format!("FLEETD_FLAGSHIP_URL: bad port {port:?}"))?;
    if port == 0 {
        return Err("FLEETD_FLAGSHIP_URL: port 0".into());
    }
    let is_loopback = match host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    };
    Ok(FlagshipTarget {
        host: host.to_string(),
        port,
        is_loopback,
    })
}

/// Direct dial hints for the flagship: every address its HTTP host
/// resolves to, paired with the UDP port of the bound socket of the same
/// family. iroh binds v4 and v6 separately and the two ports differ, so
/// the v4 address of a dual-stack flagship must get the v4 port.
pub fn dial_hints(
    target: &FlagshipTarget,
    bound: &[SocketAddr],
) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<IpAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {e}", target.host))?
        .map(|a| a.ip())
        .collect();
    if addrs.is_empty() {
        return Err(format!("resolve {}: no addresses", target.host));
    }
    let fallback = bound.first().map(|a| a.port()).unwrap_or(0);
    Ok(addrs
        .into_iter()
        .map(|ip| {
            let port = bound
                .iter()
                .find(|b| b.is_ipv4() == ip.is_ipv4())
                .map(|b| b.port())
                .unwrap_or(fallback);
            SocketAddr::new(ip, port)
        })
        .collect())
}

/// What `GET /v1/iroh` answers: the live EndpointId, the UDP port behind
/// it, every bound socket (`ip:port`, one per family — the port differs
/// between them), and the flagship's name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiscoveryDoc {
    pub id: String,
    pub port: u16,
    #[serde(default)]
    pub addrs: Vec<String>,
    #[serde(default)]
    pub self_host: String,
}

/// `/v1/iroh` body with every input explicit.
pub fn discovery_doc(id: &EndpointId, addrs: &[SocketAddr], self_host: &str) -> String {
    serde_json::to_string(&DiscoveryDoc {
        id: id.to_string(),
        port: addrs.first().map(|a| a.port()).unwrap_or(0),
        addrs: addrs.iter().map(|a| a.to_string()).collect(),
        self_host: self_host.to_string(),
    })
    .unwrap_or_else(|_| "{\"id\":\"\",\"port\":0}".to_string())
}

/// `/v1/iroh` with the production inputs: this process's bound endpoint,
/// or 503 when the iroh face never bound (nothing to dial).
pub fn discovery_response() -> (u16, String) {
    match iroh_face::bound_endpoint() {
        Some((id, addrs)) if !addrs.is_empty() => {
            (200, discovery_doc(&id, &addrs, &iroh_face::self_host()))
        }
        _ => (503, r#"{"error":"iroh face not bound"}"#.to_string()),
    }
}

/// The discovery answer as `(EndpointId, bound UDP sockets)`. A document
/// without `addrs` yields its `port` for both families. Anything else — a
/// 503's error object, a malformed id, port 0 — is refused: a ship must
/// never dial an address it did not get from the flagship it trusts.
pub fn parse_discovery(body: &str) -> Result<(EndpointId, Vec<SocketAddr>), String> {
    let doc: DiscoveryDoc = serde_json::from_str(body)
        .map_err(|e| format!("discovery body is not the iroh document: {e}"))?;
    let id = doc
        .id
        .parse::<EndpointId>()
        .map_err(|_| format!("discovery id {:?} is not an endpoint id", doc.id))?;
    if doc.port == 0 {
        return Err("discovery names no UDP port".into());
    }
    let bound: Vec<SocketAddr> = doc
        .addrs
        .iter()
        .filter_map(|a| a.parse::<SocketAddr>().ok())
        .collect();
    let bound = if bound.is_empty() {
        vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), doc.port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), doc.port),
        ]
    } else {
        bound
    };
    Ok((id, bound))
}

/// HTTP/1.1 GET over a `TcpStream` — no client crate in the tree and the
/// board face is plain LAN HTTP. Connect and each read are bounded by
/// `timeout`; `Connection: close` makes the server end the answer by
/// closing. Returns the body of a 200; any other status is an error
/// carrying the status and the (short) body, so a 503 says why.
pub fn http_get(target: &FlagshipTarget, path: &str, timeout: Duration) -> Result<String, String> {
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
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: fleetd-iroh-liveness\r\nConnection: close\r\n\r\n",
        target.host, target.port
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write request: {e}"))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    return Err(format!("response larger than {MAX_RESPONSE_BYTES} bytes"));
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                // The server closed without FIN or is slow: accept what
                // arrived only if it is a complete response.
                return split_response(&raw).map_err(|_| {
                    format!(
                        "timed out after {}ms with an incomplete response ({} bytes)",
                        timeout.as_millis(),
                        raw.len()
                    )
                });
            }
            Err(e) => return Err(format!("read response: {e}")),
        }
    }
    split_response(&raw)
}

/// Headers off a raw response: the body of a `200`, cut to its
/// Content-Length when the server sent one. Other statuses are errors
/// that quote the body (short), so the caller can say what the flagship
/// answered.
pub fn split_response(raw: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("response has no header end ({} bytes)", raw.len()))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;
    if status != 200 {
        let brief: String = body.chars().take(200).collect();
        return Err(format!("flagship answered {status}: {brief}"));
    }
    let len: Option<usize> = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok());
    match len {
        Some(n) if body.len() >= n => Ok(body[..n].to_string()),
        Some(n) => Err(format!(
            "short body: {n} announced, {} received",
            body.len()
        )),
        None => Ok(body.trim_end_matches('\r').trim().to_string()),
    }
}

/// What one beat came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The flagship echoed the liveness envelope byte-exact, and its
    /// version window is compatible with this build.
    Matched,
    /// An echo came back but differed: the channel is up, the frames are not.
    Mismatch,
    /// The echo worked but the flagship's window says this build is below
    /// its minimum: the channel is up, this binary should be upgraded.
    Behind { ours: u32, peer_min: u32 },
    /// The flagship could not be reached (discovery or dial); says where.
    Unreachable(String),
    /// The discovered flagship id is not pinned here: nothing was sent.
    NotPinned(String),
    /// The flagship is this very node: nothing to send, ever.
    SelfNode,
}

impl Outcome {
    /// The loop's logging class: a steady class is silent, a change logs.
    fn class(&self) -> u8 {
        match self {
            Outcome::Matched | Outcome::Mismatch => 0,
            Outcome::Behind { .. } => 4,
            Outcome::Unreachable(_) => 1,
            Outcome::NotPinned(_) => 2,
            Outcome::SelfNode => 3,
        }
    }
}

/// How long to wait after a beat of this outcome: the interval while the
/// channel works (or the frames disagree — a slow cadence either way), the
/// retry while the flagship is silent, the interval for a trust gap (a pin
/// may land while serve runs; the next beat picks it up).
pub fn cadence(outcome: &Outcome, interval_secs: u64) -> Duration {
    let secs = match outcome {
        Outcome::Unreachable(_) => RETRY_SECS.min(interval_secs),
        _ => interval_secs,
    };
    Duration::from_secs(secs)
}

/// One beat: discover, trust-check, dial, echo. Every failure is an
/// [`Outcome`], never a panic and never a process exit — the loop just
/// tries again. The endpoint is built, connected and used inside one
/// `block_on` (a `Connection` does not outlive the endpoint's driver).
pub fn tick(cfg: &LivenessCfg, secret: &SecretKey, open_ledger: &LedgerOpener) -> Outcome {
    tick_within(cfg, secret, open_ledger, HB_DIAL_TIMEOUT)
}

/// [`tick`] with an explicit dial bound (tests use a short one).
pub fn tick_within(
    cfg: &LivenessCfg,
    secret: &SecretKey,
    open_ledger: &LedgerOpener,
    dial_timeout: Duration,
) -> Outcome {
    let target = match cfg.target() {
        Ok(t) => t,
        Err(e) => return Outcome::Unreachable(e),
    };
    let body = match http_get(&target, DISCOVERY_PATH, DISCOVER_TIMEOUT) {
        Ok(b) => b,
        Err(e) => return Outcome::Unreachable(e),
    };
    let (id, bound) = match parse_discovery(&body) {
        Ok(v) => v,
        Err(e) => return Outcome::Unreachable(e),
    };
    if id == secret.public() {
        return Outcome::SelfNode;
    }
    // Trust: talk only to a peer pinned here. The pin is re-read every
    // beat so `fleetd iroh trust` lands without a restart.
    let pinned =
        (open_ledger.as_ref())().and_then(|c| store::iroh::endpoint_pinned(&c, &id.to_string()));
    match pinned {
        Ok(true) => {}
        Ok(false) => return Outcome::NotPinned(id.to_string()),
        Err(e) => return Outcome::Unreachable(format!("ledger: {e:#}")),
    }
    let hints = match dial_hints(&target, &bound) {
        Ok(h) => h,
        Err(e) => return Outcome::Unreachable(e),
    };
    let env = iroh_proto::liveness_envelope(&cfg.self_host);
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Outcome::Unreachable(format!("runtime: {e}")),
    };
    let outcome = rt.block_on(async {
        let ep = iroh_face::build_endpoint(secret)
            .await
            .map_err(|e| format!("bind dialer endpoint: {e:#}"))?;
        let conn = tokio::time::timeout(
            dial_timeout,
            ep.connect(dial_addr_many(id, &hints), iroh_proto::ALPN_HB),
        )
        .await
        .map_err(|_| format!("dial {id} timed out after {}ms", dial_timeout.as_millis()))?
        .map_err(|e| format!("dial {id}: {e:#}"))?;
        iroh_face::hb_roundtrip_full(&conn, &env)
            .await
            .map_err(|e| format!("hb roundtrip: {e:#}"))
    });
    let round = match outcome {
        Ok(r) => r,
        Err(e) => return Outcome::Unreachable(e),
    };
    if round.echo == EchoOutcome::Mismatch {
        return Outcome::Mismatch;
    }
    // Negotiation (VERSION-NEGOT-001): the echo proved the channel, the
    // window decides only whether this build clears the flagship's
    // minimum. No hello = pre-negotiation flagship: protocol 0 by the
    // serde default, and an old flagship never demanded anything of us —
    // that pair cannot say `we behind`, so the beat stays Matched.
    let their_window = round
        .hello
        .map(|h| (h.protocol, h.min_protocol))
        .unwrap_or((0, 0));
    match iroh_proto::negotiate(
        (iroh_proto::PROTOCOL, iroh_proto::MIN_PROTOCOL),
        their_window,
    ) {
        iroh_proto::Negotiation::WeBehind { ours, peer_min } => {
            Outcome::Behind { ours, peer_min }
        }
        iroh_proto::Negotiation::Compatible | iroh_proto::Negotiation::PeerBehind { .. } => {
            Outcome::Matched
        }
    }
}

/// Serve's entry: read the environment, start the loop or say why not.
/// One line either way; the loop itself logs only on state changes.
pub fn start_from_env() {
    match LivenessCfg::from_env() {
        Ok(None) => eprintln!("fleetd iroh liveness: no FLEETD_FLAGSHIP_URL, ship-side loop idle"),
        Err(e) => eprintln!("fleetd iroh liveness: disabled, {e}"),
        Ok(Some(cfg)) => {
            eprintln!(
                "fleetd iroh liveness: {} -> {} every {}s (retry {RETRY_SECS}s)",
                cfg.self_host, cfg.flagship_url, cfg.interval_secs
            );
            let _ = spawn_liveness_loop(cfg, Arc::new(store::ledger::open));
        }
    }
}

/// The loop on its own thread (`iroh-liveness`), against the default
/// ledger path. The thread lives as long as serve does.
pub fn spawn_liveness_loop(
    cfg: LivenessCfg,
    open_ledger: LedgerOpener,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("iroh-liveness".into())
        .spawn(move || run_loop(cfg, &open_ledger))
        .expect("spawn iroh-liveness thread")
}

/// Beat, log the change if any, sleep the cadence, repeat. Returns only
/// when the flagship turns out to be this node.
pub fn run_loop(cfg: LivenessCfg, open_ledger: &LedgerOpener) {
    let secret = match load_or_create_secret(&secret_file_path()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fleetd iroh liveness: identity load failed, loop idle: {e:#}");
            return;
        }
    };
    // No class yet: the first beat always logs, then only changes.
    let mut last_class: Option<u8> = None;
    loop {
        let started = Instant::now();
        let outcome = tick(&cfg, &secret, open_ledger);
        if last_class != Some(outcome.class()) {
            match &outcome {
                Outcome::Matched => eprintln!(
                    "fleetd iroh liveness: {} -> flagship up ({} ms)",
                    cfg.self_host,
                    started.elapsed().as_millis()
                ),
                Outcome::Mismatch => eprintln!(
                    "fleetd iroh liveness: {} -> flagship echo mismatch (channel up, frames differ)",
                    cfg.self_host
                ),
                Outcome::Behind { ours, peer_min } => eprintln!(
                    "fleetd iroh liveness: {} -> flagship demands protocol >= {peer_min}, this build speaks {ours} (upgrade this ship)",
                    cfg.self_host
                ),
                Outcome::Unreachable(e) => {
                    eprintln!("fleetd iroh liveness: {} -> flagship down: {e}", cfg.self_host)
                }
                Outcome::NotPinned(id) => eprintln!(
                    "fleetd iroh liveness: flagship {id} is not pinned here (FLEETD_IROH_TRUST or `fleetd iroh trust`); not sending"
                ),
                Outcome::SelfNode => {
                    eprintln!("fleetd iroh liveness: the flagship is this node, nothing to send");
                    return;
                }
            }
            last_class = Some(outcome.class());
        }
        let wait = cadence(&outcome, cfg.interval_secs);
        if let Some(left) = wait.checked_sub(started.elapsed()) {
            std::thread::sleep(left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection as Db;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::mpsc;

    /// A private temp ledger per test (shared temp roots delete each
    /// other when tests run in parallel).
    fn tmp_ledger(tag: &str) -> (PathBuf, LedgerOpener) {
        let dir =
            std::env::temp_dir().join(format!("fleetd-iroh-liveness-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let opener: LedgerOpener = Arc::new({
            let path = dir.join("ledger.db");
            move || {
                let c = Db::open(&path)?;
                c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
                store::ledger::migrate(&c)?;
                Ok(c)
            }
        });
        opener().unwrap();
        (dir, opener)
    }

    fn key(tag: &str) -> SecretKey {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-iroh-liveness-key-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let k = load_or_create_secret(&dir.join("iroh_secret.key")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        k
    }

    /// One-shot HTTP server on loopback: takes the request line (asserted
    /// by the caller through `on_request`), answers `raw` in two writes
    /// with a pause between so the client sees a partial arrival.
    fn one_shot_http(
        raw: &'static str,
        on_request: impl FnOnce(String) + Send + 'static,
    ) -> FlagshipTarget {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = FlagshipTarget {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            is_loopback: true,
        };
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            on_request(request);
            let mut s = s;
            let (a, b) = raw.split_once("\r\n\r\n").unwrap();
            s.write_all(a.as_bytes()).unwrap();
            s.write_all(b"\r\n\r\n").unwrap();
            std::thread::sleep(Duration::from_millis(30));
            s.write_all(b.as_bytes()).unwrap();
        });
        target
    }

    #[test]
    fn cfg_reads_the_environment_shapes() {
        assert_eq!(
            LivenessCfg::from_parts(None, Some("work-runner"), None).unwrap(),
            None
        );
        assert_eq!(
            LivenessCfg::from_parts(
                Some(" http://192.0.2.10:3790/ "),
                Some(" work-runner "),
                None
            )
            .unwrap(),
            Some(LivenessCfg {
                flagship_url: "http://192.0.2.10:3790".into(),
                self_host: "work-runner".into(),
                interval_secs: DEFAULT_INTERVAL_SECS,
            })
        );
        // Interval floor and garbage.
        assert_eq!(
            LivenessCfg::from_parts(Some("http://f:3790"), Some("wr"), Some("1"))
                .unwrap()
                .unwrap()
                .interval_secs,
            MIN_INTERVAL_SECS
        );
        assert_eq!(
            LivenessCfg::from_parts(Some("http://f:3790"), Some("wr"), Some("300"))
                .unwrap()
                .unwrap()
                .interval_secs,
            300
        );
        assert!(LivenessCfg::from_parts(Some("http://f:3790"), Some("wr"), Some("soon")).is_err());
        // A non-loopback flagship without a self name would claim "local".
        let err =
            LivenessCfg::from_parts(Some("http://192.0.2.10:3790"), None, None).unwrap_err();
        assert!(err.contains("FLEETD_SELF_HOST"), "{err}");
        // A loopback flagship is this machine: allowed, claims "local".
        assert_eq!(
            LivenessCfg::from_parts(Some("http://127.0.0.1:3790"), None, None)
                .unwrap()
                .unwrap()
                .self_host,
            "local"
        );
        // Bad URLs.
        for bad in [
            "https://192.0.2.10:3790",
            "http://192.0.2.10",
            "http://192.0.2.10:3790/v1",
            "http://192.0.2.10:3790?x=1",
            "http://192.0.2.10:3790#f",
            "http://user:pw@192.0.2.10:3790",
            "http://192.0.2.10:port",
            "http://192.0.2.10:0",
            "192.0.2.10:3790",
            "",
        ] {
            assert!(parse_flagship_url(bad).is_err(), "{bad:?} must be refused");
        }
        // IPv6 literal and hostname forms.
        let v6 = parse_flagship_url("http://[fd00::1]:3790").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("fd00::1", 3790));
        assert!(!v6.is_loopback);
        assert!(
            parse_flagship_url("http://localhost:3790")
                .unwrap()
                .is_loopback
        );
    }

    #[test]
    fn discovery_document_round_trips_and_refuses_junk() {
        let id = SecretKey::generate().public();
        // The live shape on a dual-stack flagship: one port per family.
        let addrs: Vec<SocketAddr> = vec![
            "0.0.0.0:41234".parse().unwrap(),
            "[::]:41235".parse().unwrap(),
        ];
        let doc = discovery_doc(&id, &addrs, "flagship");
        let parsed = parse_discovery(&doc).unwrap();
        assert_eq!(parsed, (id, addrs.clone()));
        let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(v["self_host"], "flagship");
        assert_eq!(v["port"], 41234);
        assert_eq!(v["addrs"].as_array().unwrap().len(), 2);
        // A document without `addrs` names one port for both families.
        let bare = parse_discovery(
            r#"{"id":"__ID__","port":41234}"#.replace("__ID__", &id.to_string()).as_str(),
        )
        .unwrap();
        assert_eq!(
            bare.1,
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 41234),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 41234),
            ]
        );
        // A 503 body, junk, a bad id, a missing port.
        assert!(parse_discovery(r#"{"error":"iroh face not bound"}"#).is_err());
        assert!(parse_discovery("<html>").is_err());
        assert!(parse_discovery(r#"{"id":"nope","port":1}"#).is_err());
        assert!(parse_discovery(r#"{"id":"abc","port":0}"#).is_err());
    }

    #[test]
    fn http_get_reads_a_chunked_answer_and_reports_other_statuses() {
        let target = one_shot_http(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 21\r\n\r\n{\"id\":\"abc\",\"port\":1}   ",
            |req| assert!(req.starts_with("GET /v1/iroh HTTP/1.1\r\n"), "{req}"),
        );
        let body = http_get(&target, "/v1/iroh", Duration::from_secs(3)).unwrap();
        // Cut to Content-Length: the trailing spaces past it are not body.
        assert_eq!(body, "{\"id\":\"abc\",\"port\":1}");

        // 503 carries the server's reason.
        let target = one_shot_http(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 33\r\n\r\n{\"error\":\"iroh face not bound\"}",
            |_| {},
        );
        let err = http_get(&target, "/v1/iroh", Duration::from_secs(3)).unwrap_err();
        assert!(err.contains("503") && err.contains("not bound"), "{err}");

        // Nobody listening: a fast, explicit connect error.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = FlagshipTarget {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            is_loopback: true,
        };
        drop(listener);
        let t0 = Instant::now();
        let err = http_get(&dead, "/v1/iroh", Duration::from_secs(3)).unwrap_err();
        assert!(err.starts_with("connect"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }

    #[test]
    fn split_response_handles_length_and_eof_bodies() {
        let with_len = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello world";
        assert_eq!(split_response(with_len).unwrap(), "hello");
        let eof = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nplain";
        assert_eq!(split_response(eof).unwrap(), "plain");
        assert!(split_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").is_err());
        assert!(
            split_response(b"HTTP/1.1 200 OK\r\n").is_err(),
            "no header end"
        );
        assert!(
            split_response(b"garbage\r\n\r\n").is_err(),
            "bad status line"
        );
    }

    #[test]
    fn cadence_retries_fast_only_while_down() {
        let up = Duration::from_secs(120);
        assert_eq!(cadence(&Outcome::Matched, 120), up);
        assert_eq!(cadence(&Outcome::Mismatch, 120), up);
        assert_eq!(cadence(&Outcome::NotPinned("x".into()), 120), up);
        assert_eq!(
            cadence(&Outcome::Unreachable("x".into()), 120),
            Duration::from_secs(RETRY_SECS)
        );
        assert_eq!(
            cadence(&Outcome::Unreachable("x".into()), 15),
            Duration::from_secs(15)
        );
    }

    /// The whole spoke→hub path on loopback: accept face with a recorder,
    /// a discovery server answering the face's real id and port, a pinned
    /// ledger — the beat dials, the flagship's on_hb sees a liveness
    /// envelope claiming the ship's name, the echo is byte-exact.
    #[test]
    fn tick_reaches_a_pinned_flagship_and_echoes_liveness() {
        let server_key = key("tick-server");
        let client_key = key("tick-client");
        let server_id = server_key.public();
        let (tx, rx) = mpsc::channel::<(bool, String, String)>();
        let on_hb = Arc::new(
            move |env: iroh_proto::HbEnvelope, _remote: iroh::EndpointId| {
                let _ = tx.send((env.liveness, env.host.clone(), env.event.seat.clone()));
            },
        );
        let face = iroh_face::spawn_accept_face(server_key.clone(), on_hb);
        let server_ep = face
            .endpoint
            .recv_timeout(Duration::from_secs(10))
            .expect("face thread alive")
            .expect("server endpoint binds");
        let bound = server_ep.bound_sockets();
        let body = discovery_doc(&server_id, &bound, "flagship");

        // Discovery server (one answer per beat: four beats below).
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = http.local_addr().unwrap().port();
        let body = body.clone();
        std::thread::spawn(move || {
            for s in http.incoming().take(4) {
                let mut s = s.unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let (_dir, opener) = tmp_ledger("tick");
        let cfg = LivenessCfg {
            flagship_url: format!("http://127.0.0.1:{port}"),
            self_host: "work-runner".into(),
            interval_secs: 120,
        };
        let short = Duration::from_millis(800);

        // Unpinned flagship: refused before any dial.
        assert_eq!(
            tick_within(&cfg, &client_key, &opener, short),
            Outcome::NotPinned(server_id.to_string())
        );

        // Pinned: the beat lands and the echo matches.
        store::iroh::endpoint_pin(&opener().unwrap(), "flagship", &server_id.to_string(), 1)
            .unwrap();
        assert_eq!(
            tick_within(&cfg, &client_key, &opener, short),
            Outcome::Matched
        );
        let (liveness, host, seat) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("flagship saw the beat");
        assert!(liveness);
        assert_eq!(
            (host.as_str(), seat.as_str()),
            ("work-runner", "work-runner")
        );

        // The flagship's own key asking about itself: idle, nothing sent.
        assert_eq!(
            tick_within(&cfg, &server_key, &opener, short),
            Outcome::SelfNode
        );
        assert!(rx.try_recv().is_err(), "no beat for the self case");

        // A second beat from the ship lands too (the loop's steady state).
        let t0 = Instant::now();
        let outcome = tick_within(&cfg, &client_key, &opener, short);
        assert_eq!(outcome, Outcome::Matched, "second beat");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());

        // Discovery port closed: unreachable, says connect.
        let dead = LivenessCfg {
            flagship_url: "http://127.0.0.1:9".into(),
            self_host: "work-runner".into(),
            interval_secs: 120,
        };
        let outcome = tick_within(&dead, &client_key, &opener, short);
        assert!(
            matches!(outcome, Outcome::Unreachable(ref e) if e.starts_with("connect")),
            "{outcome:?}"
        );

        let closer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        face.request_close();
        closer.block_on(async move { server_ep.close().await });
        let _ = face.join.join();
        let _ = std::fs::remove_dir_all(_dir);
    }

    /// VERSION-NEGOT-001, ship side: a flagship whose hello demands a
    /// higher minimum leaves the echo matched but the beat reporting
    /// `Behind` — channel up, this binary should upgrade. The fake
    /// flagship is a hand-rolled accept loop (echo + `HbHello {2, 2}` in
    /// one write), not the real accept face: the real one always speaks
    /// this build's own window.
    #[test]
    fn a_flagship_that_demands_more_reports_behind() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server_key = key("behind-server");
        let client_key = key("behind-client");
        let server_id = server_key.public();

        // Bind and accept on one runtime, one thread: an Endpoint's driver
        // dies with the runtime that built it (observed live: an endpoint
        // built in one block_on never answers on another).
        let (tx_bound, rx_bound) = mpsc::channel::<Vec<SocketAddr>>();
        let accept_key = server_key.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let ep = iroh_face::build_endpoint(&accept_key).await.unwrap();
                let _ = tx_bound.send(ep.bound_sockets());
                while let Some(incoming) = ep.accept().await {
                    let Ok(accepting) = incoming.accept() else {
                        continue;
                    };
                    // One task per connection, and the conn handle moves
                    // into it: dropping the handle before the stream
                    // exchange ends closes the connection under the ship
                    // (observed live: "closed by peer: 0" mid-roundtrip).
                    tokio::spawn(async move {
                        let Ok(conn) = accepting.await else {
                            return;
                        };
                        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                            return;
                        };
                        // One echo frame, then a window that leaves
                        // protocol 1 behind (its min is 2).
                        let mut header = [0u8; 4];
                        if recv.read_exact(&mut header).await.is_err() {
                            return;
                        }
                        let declared = u32::from_be_bytes(header) as usize;
                        let mut payload = vec![0u8; declared];
                        if recv.read_exact(&mut payload).await.is_err() {
                            return;
                        }
                        let hello = iroh_proto::HbHello {
                            protocol: 2,
                            min_protocol: 2,
                        };
                        let mut out = iroh_proto::encode_frame(&payload);
                        out.extend_from_slice(&iroh_proto::encode_frame(
                            &serde_json::to_vec(&hello).unwrap(),
                        ));
                        let _ = send.write_all(&out).await;
                        let _ = send.finish();
                        // Hold the connection until the ship ends it:
                        // dropping the last handle implicitly closes with
                        // code 0 and races the echo off the wire.
                        while conn.accept_bi().await.is_ok() {}
                    });
                }
            });
        });
        let bound = rx_bound
            .recv_timeout(Duration::from_secs(10))
            .expect("fake flagship bound");
        let body = discovery_doc(&server_id, &bound, "flagship");

        // Discovery HTTP: one answer (one tick below).
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = http.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in http.incoming().take(1) {
                let mut s = s.unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let (_dir, opener) = tmp_ledger("behind");
        store::iroh::endpoint_pin(&opener().unwrap(), "flagship", &server_id.to_string(), 1)
            .unwrap();
        let cfg = LivenessCfg {
            flagship_url: format!("http://127.0.0.1:{port}"),
            self_host: "work-runner".into(),
            interval_secs: 120,
        };
        let outcome = tick_within(&cfg, &client_key, &opener, Duration::from_millis(800));
        assert_eq!(
            outcome,
            Outcome::Behind {
                ours: iroh_proto::PROTOCOL,
                peer_min: 2
            }
        );
        let _ = std::fs::remove_dir_all(_dir);
    }

    #[test]
    fn dial_hints_pair_each_family_with_its_own_reported_port() {
        let bound: Vec<SocketAddr> = vec![
            "0.0.0.0:41234".parse().unwrap(),
            "[::]:41235".parse().unwrap(),
        ];
        // localhost resolves to loopback: every family gets its own port.
        let t = parse_flagship_url("http://localhost:3790").unwrap();
        let hints = dial_hints(&t, &bound).unwrap();
        assert!(!hints.is_empty());
        assert!(hints.iter().all(|h| h.ip().is_loopback()));
        assert!(hints
            .iter()
            .all(|h| h.port() == if h.is_ipv4() { 41234 } else { 41235 }));
        // The live case: a v4 flagship name gets the v4 port even when the
        // v6 socket was bound first.
        let v4 = parse_flagship_url("http://127.0.0.1:3790").unwrap();
        let reversed = vec![
            "[::]:41235".parse().unwrap(),
            "0.0.0.0:41234".parse().unwrap(),
        ];
        assert_eq!(
            dial_hints(&v4, &reversed).unwrap(),
            vec!["127.0.0.1:41234".parse::<SocketAddr>().unwrap()]
        );
        // A bound list of the other family only: fall back to its first port.
        let v6_only = vec!["[::]:41235".parse().unwrap()];
        assert_eq!(
            dial_hints(&v4, &v6_only).unwrap(),
            vec!["127.0.0.1:41235".parse::<SocketAddr>().unwrap()]
        );
        assert!(dial_hints(
            &FlagshipTarget {
                host: "no.such.host.invalid".into(),
                port: 3790,
                is_loopback: false
            },
            &bound
        )
        .is_err());
    }
}
