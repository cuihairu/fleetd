//! Gateway forward face (GATEWAY-FORWARD-001): a ship's LLM traffic reaches
//! the flagship's model gateway (Bifrost on loopback) through the fleet mesh.
//!
//! ```text
//! seat -> 127.0.0.1:8081 (ship serve, the ship face here)
//!      -> iroh bidirectional stream, ALPN fleetd/gateway/1
//!      -> flagship accept face -> 127.0.0.1:8081 (Bifrost)
//! ```
//!
//! Design (docs/design/gateway-forward.md):
//! - Raw bytes, no L7. One QUIC stream per TCP connection, pumped both ways
//!   to EOF ([`relay`]); nothing here parses HTTP, buffers a response or
//!   touches SSE framing — a chat stream reaches the seat as it is made.
//! - Flagship side ([`serve_gateway_conn`], wired into the accept loop by
//!   serve): pinned peers only (the exec face's trust rule), a concurrency
//!   gate ([`Gate`], `FLEETD_GATEWAY_MAX_CONNS`, default 16) that resets the
//!   stream at once when full, and an upstream dial that fails fast.
//! - Ship side ([`run_ship`]): the listener follows the flagship. Discovery
//!   and dial are the liveness face's own path (`GET /v1/iroh`, direct
//!   hints, pinned id), probed every few seconds; when the flagship stops
//!   answering, or forwarded dials keep failing, the listener closes within
//!   one probe period (well under 30 s) — a seat then sees a refused
//!   connection, not a hang — and reopens by itself once the flagship is
//!   back. No fake answers, ever: nothing is spoken on the TCP side.
//! - One QUIC connection per local connection, no caching. A flagship that
//!   restarts keeps its id but gets a new UDP port, and iroh keeps sending
//!   to the address of any connection still open to that id — a cached
//!   connection would keep new dials going to the dead port for its whole
//!   idle timeout. Instead the loop tracks the connections in flight and
//!   closes them the moment the flagship is gone ([`close_inflight`]), so
//!   their clients are reset now and the next dial follows the new address.
//!
//! Environment:
//! - `FLEETD_GATEWAY_LISTEN`    ship-side listener, default `127.0.0.1:8081`.
//! - `FLEETD_GATEWAY_UPSTREAM`  flagship-side upstream, default `127.0.0.1:8081`.
//! - `FLEETD_GATEWAY_MAX_CONNS` flagship-side stream cap, default 16.
//! - the ship face also needs the liveness variables (`FLEETD_FLAGSHIP_URL`,
//!   `FLEETD_SELF_HOST`, a pin for the flagship) — no flagship, no listener.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use iroh::{
    endpoint::{Connection, RecvStream, SendStream, VarInt},
    Endpoint, EndpointId, SecretKey,
};
use tokio::{io::AsyncWriteExt, net::{TcpListener, TcpStream}};

use fleetd_core::iroh_proto;

use crate::{
    iroh_face::{self, LedgerOpener},
    iroh_liveness,
};

/// Ship-side listener default: the seat's `base_url` never leaves loopback.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8081";
/// Flagship-side upstream default: Bifrost, already on loopback.
pub const DEFAULT_UPSTREAM: &str = "127.0.0.1:8081";
/// Concurrent streams one flagship forwards, default of
/// `FLEETD_GATEWAY_MAX_CONNS`.
pub const DEFAULT_MAX_CONNS: usize = 16;
/// While the link is up: how often the ship re-checks the flagship.
pub const DEFAULT_PROBE_SECS: u64 = 10;
/// While the link is down: how often the ship asks again.
pub const DEFAULT_RETRY_SECS: u64 = 5;
/// Consecutive forwarded dials that fail before the listener closes.
pub const DEFAULT_FAIL_THRESHOLD: u32 = 3;
/// Bound on one flagship handshake (no relay: an absent peer is silence).
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on opening a stream on a connection the handshake just confirmed
/// (only a peer that stalls after accepting needs it).
pub const OPEN_STREAM_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on the flagship's dial to its upstream.
pub const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Error code on the QUIC reset/stop sent when a pipe ends early (gate full,
/// upstream refused, TCP peer gone) and on the connection close that cuts
/// the pipes of a flagship that is gone: the dialer side sees it at once.
pub const RESET_CODE: u32 = 0;

// ---------------------------------------------------------------- config

/// The three gateway knobs, both sides (serve picks what applies to it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayCfg {
    /// Ship-side listener (`FLEETD_GATEWAY_LISTEN`).
    pub listen: SocketAddr,
    /// Flagship-side upstream (`FLEETD_GATEWAY_UPSTREAM`).
    pub upstream: SocketAddr,
    /// Flagship-side stream cap (`FLEETD_GATEWAY_MAX_CONNS`, floor 1).
    pub max_conns: usize,
}

impl GatewayCfg {
    /// Read the environment; `Err` on a malformed value (the caller logs it
    /// and keeps the face off — a typo must not pick a silent default).
    pub fn from_env() -> Result<Self, String> {
        let var = |k: &str| std::env::var(k).ok();
        Self::from_parts(
            var("FLEETD_GATEWAY_LISTEN").as_deref(),
            var("FLEETD_GATEWAY_UPSTREAM").as_deref(),
            var("FLEETD_GATEWAY_MAX_CONNS").as_deref(),
        )
    }

    /// [`GatewayCfg::from_env`] with the three inputs explicit (tests).
    pub fn from_parts(
        listen: Option<&str>,
        upstream: Option<&str>,
        max_conns: Option<&str>,
    ) -> Result<Self, String> {
        Ok(Self {
            listen: parse_addr(listen, DEFAULT_LISTEN, "FLEETD_GATEWAY_LISTEN")?,
            upstream: parse_addr(upstream, DEFAULT_UPSTREAM, "FLEETD_GATEWAY_UPSTREAM")?,
            max_conns: match max_conns.map(str::trim).filter(|s| !s.is_empty()) {
                None => DEFAULT_MAX_CONNS,
                Some(s) => s
                    .parse::<usize>()
                    .map_err(|_| format!("FLEETD_GATEWAY_MAX_CONNS={s:?} is not a whole number"))?
                    .max(1),
            },
        })
    }
}

fn parse_addr(value: Option<&str>, default: &str, var: &str) -> Result<SocketAddr, String> {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(default.parse().expect("default address parses")),
        Some(s) => s
            .parse()
            .map_err(|_| format!("{var}={s:?} is not an address:port")),
    }
}

/// The ship face in full: the listener plus the liveness variables it
/// needs to find the flagship, and the cadences (env only sets the first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShipCfg {
    pub listen: SocketAddr,
    /// `http://<flagship>:<port>` of the flagship's board face.
    pub flagship_url: String,
    /// The fleet host name this ship claims (log lines).
    pub self_host: String,
    pub probe_secs: u64,
    pub retry_secs: u64,
    pub fail_threshold: u32,
    pub dial_timeout: Duration,
}

impl ShipCfg {
    /// `Ok(None)` = not a ship (no `FLEETD_FLAGSHIP_URL`): the face idles.
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_parts(GatewayCfg::from_env()?, iroh_liveness::LivenessCfg::from_env()?)
    }

    /// [`ShipCfg::from_env`] with the inputs explicit (tests).
    pub fn from_parts(
        gw: GatewayCfg,
        liveness: Option<iroh_liveness::LivenessCfg>,
    ) -> Result<Option<Self>, String> {
        let Some(l) = liveness else {
            return Ok(None);
        };
        Ok(Some(Self {
            listen: gw.listen,
            flagship_url: l.flagship_url,
            self_host: l.self_host,
            probe_secs: DEFAULT_PROBE_SECS,
            retry_secs: DEFAULT_RETRY_SECS,
            fail_threshold: DEFAULT_FAIL_THRESHOLD,
            dial_timeout: DIAL_TIMEOUT,
        }))
    }
}

// ---------------------------------------------------------------- gate

/// Flagship-side concurrency gate: at most `max` streams are forwarded at
/// once; the next one is refused on the spot (reset, never queued — a
/// queued LLM request is a hang to the seat, and a full flagship is exactly
/// when queuing would pile up). A permit lives as long as its pump does.
#[derive(Debug, Clone)]
pub struct Gate(Arc<GateInner>);

#[derive(Debug)]
struct GateInner {
    max: usize,
    live: AtomicUsize,
}

/// One held slot; dropped when the forwarded stream ends.
#[derive(Debug)]
pub struct Permit(Arc<GateInner>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Gate {
    pub fn new(max: usize) -> Self {
        Gate(Arc::new(GateInner {
            max: max.max(1),
            live: AtomicUsize::new(0),
        }))
    }

    pub fn max(&self) -> usize {
        self.0.max
    }

    /// Streams holding a permit right now.
    pub fn live(&self) -> usize {
        self.0.live.load(Ordering::Acquire)
    }

    /// Take a slot, or `None` when the flagship is at its cap.
    pub fn try_acquire(&self) -> Option<Permit> {
        let mut live = self.0.live.load(Ordering::Acquire);
        loop {
            if live >= self.0.max {
                return None;
            }
            match self.0.live.compare_exchange_weak(
                live,
                live + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Permit(Arc::clone(&self.0))),
                Err(l) => live = l,
            }
        }
    }
}

/// Who may forward through this flagship: the exec face's rule — only an
/// EndpointId pinned for some fleet host. The in-memory set is what serve
/// pinned at start (fleet.toml `iroh_id` ∪ `FLEETD_IROH_TRUST`); the ledger
/// is asked for the rest (`fleetd iroh trust` lands there), best effort —
/// a ledger that will not open must not take the forward face down with it.
/// Answers are cached per peer for a minute so a busy ship costs no db open
/// per request.
pub struct PeerGate {
    pinned: HashSet<EndpointId>,
    open_ledger: Option<LedgerOpener>,
    cache: Mutex<HashMap<EndpointId, (bool, Instant)>>,
}

const PEER_CACHE_SECS: Duration = Duration::from_secs(60);

impl PeerGate {
    pub fn new(
        pinned: impl IntoIterator<Item = EndpointId>,
        open_ledger: Option<LedgerOpener>,
    ) -> Self {
        Self {
            pinned: pinned.into_iter().collect(),
            open_ledger,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn allows(&self, id: EndpointId) -> bool {
        if self.pinned.contains(&id) {
            return true;
        }
        let now = Instant::now();
        if let Some((ok, at)) = self.cache.lock().unwrap().get(&id) {
            if now.duration_since(*at) < PEER_CACHE_SECS {
                return *ok;
            }
        }
        let ok = self
            .open_ledger
            .as_ref()
            .and_then(|open| (open)().ok())
            .map(|c| store::iroh::endpoint_pinned(&c, &id.to_string()).unwrap_or(false))
            .unwrap_or(false);
        self.cache.lock().unwrap().insert(id, (ok, now));
        ok
    }
}

/// The flagship side as the accept loop needs it.
pub struct GatewayAccept {
    pub gate: Gate,
    pub upstream: SocketAddr,
    pub peers: Arc<PeerGate>,
}

// ---------------------------------------------------------------- degrade

/// The ship's view of the flagship link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Up,
    Down,
}

/// Degradation state machine of the ship face. Two inputs turn the link
/// down — the periodic probe failing, or forwarded dials failing
/// `threshold` times in a row (a probe sees the flagship every few seconds
/// only; a seat noticing first must not wait for it) — and only a
/// successful probe turns it up again (the listener rebinds on real
/// evidence, never on a timer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Degrade {
    link: Link,
    failures: u32,
    threshold: u32,
}

impl Degrade {
    pub fn new(threshold: u32) -> Self {
        Self {
            link: Link::Up,
            failures: 0,
            threshold: threshold.max(1),
        }
    }

    pub fn link(&self) -> Link {
        self.link
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// A forwarded dial failed. `true` the moment the link turns down.
    pub fn dial_failed(&mut self) -> bool {
        if self.link == Link::Down {
            return false; // already closed: the streak is not growing
        }
        self.failures = self.failures.saturating_add(1);
        self.down()
    }

    /// A forwarded dial succeeded: the streak starts over. Does not reopen
    /// a closed listener — only the probe does.
    pub fn dial_ok(&mut self) {
        self.failures = 0;
    }

    /// The probe reached the flagship. `true` if this reopens the link.
    pub fn probe_ok(&mut self) -> bool {
        self.failures = 0;
        if self.link == Link::Down {
            self.link = Link::Up;
            return true;
        }
        false
    }

    /// The probe found no flagship. `true` the moment the link turns down.
    pub fn probe_failed(&mut self) -> bool {
        self.failures = self.threshold;
        self.down()
    }

    fn down(&mut self) -> bool {
        if self.failures >= self.threshold && self.link == Link::Up {
            self.link = Link::Down;
            return true;
        }
        false
    }
}

// ---------------------------------------------------------------- pipe

/// Bytes moved by one forwarded connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Flow {
    /// TCP peer -> QUIC peer.
    pub up: u64,
    /// QUIC peer -> TCP peer.
    pub down: u64,
    /// Both directions reached EOF. False when a side died instead: the
    /// caller resets its TCP side, so a client that is waiting on a request
    /// fails now rather than reads a FIN as an empty answer.
    pub clean: bool,
}

/// Pump raw bytes between a TCP socket and a QUIC bidirectional stream
/// until both directions reach EOF. Each direction copies whatever is
/// readable at once — no framing, no buffering of a response — so an SSE
/// chunk is written the moment it arrives. A FIN on one side becomes a
/// finish on the other (half-close: tokio's `copy` does not do it itself,
/// and without it an upstream never learns the seat is gone), the second
/// direction keeps flowing. When either side dies instead, the other side
/// is told with a reset. The TCP socket stays with the caller (it closes
/// it, with or without a reset per `Flow::clean`).
pub async fn relay(tcp: &mut TcpStream, send: &mut SendStream, recv: &mut RecvStream) -> Flow {
    let mut flow = Flow::default();
    // Both copies borrow the socket until they are dropped; the reset
    // afterwards needs the stream back, so the pump lives in its own scope.
    let clean = {
        let (mut tcp_r, mut tcp_w) = tcp.split();
        let to_quic = async {
            let n = tokio::io::copy(&mut tcp_r, send).await?;
            send.finish().map_err(std::io::Error::other)?;
            Ok::<_, std::io::Error>(n)
        };
        let to_tcp = async {
            let n = tokio::io::copy(recv, &mut tcp_w).await?;
            tcp_w.shutdown().await?;
            Ok::<_, std::io::Error>(n)
        };
        tokio::pin!(to_quic, to_tcp);
        let (mut up_done, mut down_done) = (false, false);
        while !(up_done && down_done) {
            tokio::select! {
                r = &mut to_quic, if !up_done => {
                    up_done = true;
                    match r {
                        Ok(n) => flow.up = n,
                        Err(_) => break,
                    }
                }
                r = &mut to_tcp, if !down_done => {
                    down_done = true;
                    match r {
                        Ok(n) => flow.down = n,
                        Err(_) => break,
                    }
                }
            }
        }
        up_done && down_done
    };
    if !clean {
        let _ = send.reset(VarInt::from(RESET_CODE));
        let _ = recv.stop(VarInt::from(RESET_CODE));
    }
    flow.clean = clean;
    flow
}

/// Close a socket whose pipe ended early with a reset instead of a FIN, so
/// the peer's pending read fails now. Zero linger never blocks on drop
/// (tokio's deprecation is about non-zero timeouts).
fn reset_on_close(tcp: &TcpStream) {
    #[allow(deprecated)]
    let _ = tcp.set_linger(Some(Duration::ZERO));
}

/// Reset both directions of a stream that will not be served, so the dialer
/// side reads an error at once instead of waiting for bytes.
pub fn refuse(mut send: SendStream, mut recv: RecvStream) {
    let _ = send.reset(VarInt::from(RESET_CODE));
    let _ = recv.stop(VarInt::from(RESET_CODE));
}

// ---------------------------------------------------------------- flagship

/// Serve one `fleetd/gateway/1` connection: every bidirectional stream the
/// peer opens is one TCP connection to forward. Trust first, then the gate;
/// a refused stream is reset on the spot and logged. An accepted stream
/// dials the upstream under a bound — a refused or silent upstream resets
/// the stream too (fast failure on the ship, no half-open pipes) — and pumps
/// until EOF, holding its permit for exactly that long.
pub async fn serve_gateway_conn(conn: Connection, remote: EndpointId, gw: Arc<GatewayAccept>) {
    loop {
        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            break; // peer closed the connection: done, not an error
        };
        if !gw.peers.allows(remote) {
            eprintln!("fleetd gateway: refused stream from {remote}: endpoint not pinned by any fleet host, nothing forwarded");
            refuse(send, recv);
            continue;
        }
        let Some(permit) = gw.gate.try_acquire() else {
            eprintln!(
                "fleetd gateway: refused stream from {remote}: {} stream(s) already forwarded, cap {}",
                gw.gate.live(),
                gw.gate.max()
            );
            refuse(send, recv);
            continue;
        };
        let gw = Arc::clone(&gw);
        tokio::spawn(async move {
            let _permit = permit;
            let started = Instant::now();
            let mut tcp = match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(gw.upstream)).await {
                Ok(Ok(tcp)) => tcp,
                Ok(Err(e)) => {
                    eprintln!("fleetd gateway: {remote}: upstream {} refused: {e}; stream reset", gw.upstream);
                    refuse(send, recv);
                    return;
                }
                Err(_) => {
                    eprintln!(
                        "fleetd gateway: {remote}: upstream {} did not answer within {} ms; stream reset",
                        gw.upstream,
                        UPSTREAM_CONNECT_TIMEOUT.as_millis()
                    );
                    refuse(send, recv);
                    return;
                }
            };
            let _ = tcp.set_nodelay(true);
            let flow = relay(&mut tcp, &mut send, &mut recv).await;
            if !flow.clean {
                reset_on_close(&tcp);
            }
            drop(tcp);
            eprintln!(
                "fleetd gateway: {remote} forwarded up={} down={} bytes in {} ms{}",
                flow.up,
                flow.down,
                started.elapsed().as_millis(),
                if flow.clean { "" } else { " (cut)" }
            );
        });
    }
}

// ---------------------------------------------------------------- ship

/// Where to dial the flagship, as the last successful probe found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: EndpointId,
    pub hints: Vec<SocketAddr>,
}

impl Target {
    /// Whether every address of `self` is still offered by `next`. The UDP
    /// port is random per bind: a flagship that restarted keeps its id but
    /// not its address, and the connections still open to the old address
    /// are dead from that moment.
    fn keeps_addrs(&self, next: &Target) -> bool {
        self.id == next.id && self.hints.iter().all(|h| next.hints.contains(h))
    }
}

/// Why a probe produced no [`Target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// The discovery document names this very node: a flagship carrying
    /// `FLEETD_FLAGSHIP_URL` pointed at itself has nothing to forward.
    SelfNode,
    Unreachable(String),
}

/// The discovery half of a probe: `GET /v1/iroh` on the flagship, parse,
/// trust check. Yields where to dial — which proves nothing yet.
pub async fn discover(
    cfg: &ShipCfg,
    secret: &SecretKey,
    open_ledger: &LedgerOpener,
) -> Result<Target, ProbeError> {
    let target = tokio::task::spawn_blocking({
        let url = cfg.flagship_url.clone();
        move || iroh_liveness::parse_flagship_url(&url)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
    .map_err(ProbeError::Unreachable)?;
    let body = tokio::task::spawn_blocking({
        let target = target.clone();
        move || {
            iroh_liveness::http_get(&target, iroh_liveness::DISCOVERY_PATH, iroh_liveness::DISCOVER_TIMEOUT)
        }
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
    .map_err(ProbeError::Unreachable)?;
    let (id, bound) = iroh_liveness::parse_discovery(&body).map_err(ProbeError::Unreachable)?;
    if id == secret.public() {
        return Err(ProbeError::SelfNode);
    }
    // Trust: forward only to a peer pinned here, re-read every probe so
    // `fleetd iroh trust` lands without a restart.
    let pinned = tokio::task::spawn_blocking({
        let open = Arc::clone(open_ledger);
        move || {
            let c = open().map_err(|e| format!("ledger: {e:#}"))?;
            store::iroh::endpoint_pinned(&c, &id.to_string()).map_err(|e| format!("ledger: {e:#}"))
        }
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
    .map_err(ProbeError::Unreachable)?;
    if !pinned {
        return Err(ProbeError::Unreachable(format!(
            "flagship {id} is not pinned here (FLEETD_IROH_TRUST or `fleetd iroh trust`)"
        )));
    }
    let hints = iroh_liveness::dial_hints(&target, &bound).map_err(ProbeError::Unreachable)?;
    Ok(Target { id, hints })
}

/// The reachability half of a probe: dial the gateway ALPN at `target`.
/// The handshake is the proof — an HTTP face that is up while the UDP port
/// is dead or changed must count as down. The connection is dropped right
/// away; it costs the flagship one accept.
pub async fn dial_check(ep: &Endpoint, cfg: &ShipCfg, target: &Target) -> Result<(), String> {
    tokio::time::timeout(
        cfg.dial_timeout,
        ep.connect(
            iroh_face::dial_addr_many(target.id, &target.hints),
            iroh_proto::ALPN_GATEWAY,
        ),
    )
    .await
    .map_err(|_| {
        format!(
            "dial {} timed out after {} ms",
            target.id,
            cfg.dial_timeout.as_millis()
        )
    })?
    .map_err(|e| format!("dial {}: {e:#}", target.id))?;
    Ok(())
}

/// One probe against the link as it stands: [`discover`], then — before
/// dialing — cut the connections still open to an address the flagship no
/// longer offers ([`Target::keeps_addrs`]; they are dead, and while they
/// live iroh keeps sending to that address), then [`dial_check`].
async fn probe_link(
    shared: &Shared,
    cfg: &ShipCfg,
    secret: &SecretKey,
    open_ledger: &LedgerOpener,
) -> Result<Target, ProbeError> {
    let target = discover(cfg, secret, open_ledger).await?;
    let moved = {
        let link = shared.link.lock().unwrap();
        link.as_ref()
            .map(|old| (!old.keeps_addrs(&target), old.hints.clone()))
            .unwrap_or((false, Vec::new()))
    };
    if moved.0 {
        let cut = close_inflight(shared);
        eprintln!(
            "fleetd gateway: {}: flagship {} moved from {:?} to {:?}, {cut} in-flight connection(s) cut",
            cfg.self_host, target.id, moved.1, target.hints
        );
    }
    dial_check(&shared.ep, cfg, &target).await.map_err(ProbeError::Unreachable)?;
    Ok(target)
}

/// What a connection handler needs: the dialer endpoint, the config, the
/// link state and the degrade state machine. The probe inputs (identity,
/// ledger opener) stay with the loop — handlers never probe.
struct Shared {
    ep: Endpoint,
    cfg: ShipCfg,
    /// The last probed target; None while the listener is closed.
    link: Mutex<Option<Target>>,
    /// The flagship connections carrying a local client right now, by
    /// serial. The loop closes all of them when the flagship is gone
    /// ([`close_inflight`]).
    inflight: Mutex<HashMap<u64, Connection>>,
    degrade: Mutex<Degrade>,
    /// Raised by a handler the moment forwarded dials close the link.
    down: tokio::sync::Notify,
    /// The dial error that did it (log line).
    down_reason: Mutex<Option<String>>,
    /// Raised by a handler whose dial failed: the loop probes again at once
    /// (a restart changed the UDP port under the cadence).
    reprobe: tokio::sync::Notify,
    serial: AtomicU64,
}

/// Close every connection still carrying a local client, and say how many.
/// Explicitly: dropping the handles is not enough while the handlers hold
/// their streams, and the handlers are the ones waiting on these
/// connections. The close wakes them with an error, so each resets its TCP
/// side now instead of at the idle timeout, and iroh's path selection for
/// the flagship — which favours the address of any connection still open —
/// is free to follow the next dial's address.
fn close_inflight(shared: &Shared) -> usize {
    let conns: Vec<Connection> = shared.inflight.lock().unwrap().drain().map(|(_, c)| c).collect();
    for conn in &conns {
        conn.close(VarInt::from(RESET_CODE), b"flagship unreachable");
    }
    conns.len()
}

/// The ship face loop (own thread + runtime via [`spawn_ship`]). Starts
/// with no listener: the first probe decides. While up, it accepts local
/// connections and re-probes on a fixed cadence; while down, it retries
/// every `retry_secs` and rebinds the moment the flagship answers again.
/// Returns only when the flagship turns out to be this very node, or on an
/// endpoint bind failure (one line, logged by the caller).
pub async fn run_ship(
    cfg: &ShipCfg,
    secret: &SecretKey,
    open_ledger: &LedgerOpener,
) -> anyhow::Result<()> {
    let ep = iroh_face::build_endpoint(secret)
        .await
        .context("bind gateway dialer endpoint")?;
    let shared = Arc::new(Shared {
        ep,
        cfg: cfg.clone(),
        link: Mutex::new(None),
        inflight: Mutex::new(HashMap::new()),
        degrade: Mutex::new(Degrade::new(cfg.fail_threshold)),
        down: tokio::sync::Notify::new(),
        down_reason: Mutex::new(None),
        reprobe: tokio::sync::Notify::new(),
        serial: AtomicU64::new(0),
    });
    // Down from the first frame: only a probe may open the listener.
    shared.degrade.lock().unwrap().probe_failed();
    let mut listener: Option<Arc<TcpListener>> = None;
    // Only state changes are logged; a steady reason repeats silently.
    let mut last_reason: Option<String> = None;
    let mut probe_at = Instant::now();

    macro_rules! close_listener {
        ($reason:expr) => {{
            listener = None;
            shared.link.lock().unwrap().take();
            // The flagship is gone: whatever is still in flight is waiting
            // on a dead connection. Cut it, so no seat waits out the idle
            // timeout on a request that will never be answered.
            let cut = close_inflight(&shared);
            let fresh = shared.degrade.lock().unwrap().probe_failed();
            let reason: String = $reason;
            if fresh || last_reason.as_deref() != Some(reason.as_str()) {
                eprintln!(
                    "fleetd gateway: {}: flagship unreachable ({}); listener {} closed, new connections are refused until it is back",
                    cfg.self_host, reason, cfg.listen
                );
            }
            if cut > 0 {
                eprintln!(
                    "fleetd gateway: {}: {cut} in-flight connection(s) cut, their clients are reset",
                    cfg.self_host
                );
            }
            last_reason = Some(reason);
            probe_at = Instant::now() + Duration::from_secs(cfg.retry_secs);
        }};
    }

    loop {
        if listener.is_none() {
            tokio::time::sleep_until(tokio::time::Instant::from_std(probe_at)).await;
            match probe_link(&shared, cfg, secret, open_ledger).await {
                Err(ProbeError::SelfNode) => {
                    eprintln!(
                        "fleetd gateway: {}: the flagship is this node, ship face idle",
                        cfg.self_host
                    );
                    return Ok(());
                }
                Err(ProbeError::Unreachable(reason)) => {
                    close_listener!(reason);
                    continue;
                }
                Ok(target) => match TcpListener::bind(cfg.listen).await {
                    Ok(bound) => {
                        let id = target.id;
                        *shared.link.lock().unwrap() = Some(target);
                        shared.degrade.lock().unwrap().probe_ok();
                        last_reason = None;
                        eprintln!(
                            "fleetd gateway: {}: flagship {id} up, listening on {}",
                            cfg.self_host, cfg.listen
                        );
                        listener = Some(Arc::new(bound));
                        probe_at = Instant::now() + Duration::from_secs(cfg.probe_secs);
                    }
                    Err(e) => {
                        close_listener!(format!("bind {}: {e}", cfg.listen));
                        continue;
                    }
                },
            }
        }
        // An owned clone per round: the accept future borrows it across the
        // select, while a probe or a dial failure may drop the listener.
        let l = Arc::clone(listener.as_ref().expect("listener bound above"));
        tokio::select! {
            accepted = l.accept() => match accepted {
                Ok((tcp, peer)) => {
                    let serial = shared.serial.fetch_add(1, Ordering::Relaxed) + 1;
                    let shared = Arc::clone(&shared);
                    tokio::spawn(handle_conn(serial, tcp, peer, shared));
                }
                Err(e) => {
                    eprintln!("fleetd gateway: {}: accept on {} failed: {e}", cfg.self_host, cfg.listen);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            },
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(probe_at)) => {
                probe_at = Instant::now() + Duration::from_secs(cfg.probe_secs);
                match probe_link(&shared, cfg, secret, open_ledger).await {
                    Ok(target) => {
                        // A restarted flagship keeps its id but not its port.
                        *shared.link.lock().unwrap() = Some(target);
                        last_reason = None;
                    }
                    Err(ProbeError::SelfNode) => {
                        eprintln!("fleetd gateway: {}: the flagship is this node, ship face idle", cfg.self_host);
                        return Ok(());
                    }
                    Err(ProbeError::Unreachable(reason)) => close_listener!(reason),
                }
            }
            _ = shared.reprobe.notified() => {
                // A handler's dial failed (a flagship restart changes the
                // UDP port under the cadence): look again right now.
                probe_at = Instant::now();
            }
            _ = shared.down.notified() => {
                if shared.degrade.lock().unwrap().link() == Link::Down {
                    let reason = shared
                        .down_reason
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| "forwarded dials failed".into());
                    close_listener!(format!(
                        "{reason} ({} consecutive dial failures)",
                        cfg.fail_threshold
                    ));
                }
            }
        }
    }
}

/// Serve's entry for a ship: read the environment, load the identity, start
/// the loop on its own thread (`iroh-gateway`). One line either way.
pub fn start_from_env() {
    let cfg = match ShipCfg::from_env() {
        Ok(None) => {
            let pins = iroh_face::pins_from_env().len();
            if pins > 0 {
                eprintln!("fleetd gateway: {pins} pinned peer(s) but no FLEETD_FLAGSHIP_URL: ship face idle (no discovery face to follow)");
            } else {
                eprintln!("fleetd gateway: no FLEETD_FLAGSHIP_URL, ship face idle");
            }
            return;
        }
        Err(e) => {
            eprintln!("fleetd gateway: ship face disabled, {e}");
            return;
        }
        Ok(Some(cfg)) => cfg,
    };
    let secret = match iroh_face::load_or_create_secret(&iroh_face::secret_file_path()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fleetd gateway: ship face disabled (secret load failed): {e:#}");
            return;
        }
    };
    eprintln!(
        "fleetd gateway: {} ship face {} -> flagship {} (probe {}s, retry {}s, closes after {} dial failures)",
        cfg.self_host,
        cfg.listen,
        cfg.flagship_url,
        cfg.probe_secs,
        cfg.retry_secs,
        cfg.fail_threshold
    );
    let _ = spawn_ship(cfg, secret, Arc::new(store::ledger::open));
}

/// The loop on its own thread (`iroh-gateway`), against the given ledger
/// opener. The thread lives as long as serve does.
pub fn spawn_ship(
    cfg: ShipCfg,
    secret: SecretKey,
    open_ledger: LedgerOpener,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("iroh-gateway".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("fleetd gateway: {}: runtime build failed, ship face idle: {e}", cfg.self_host);
                    return;
                }
            };
            let cfg = &cfg;
            let secret = &secret;
            let open_ledger = &open_ledger;
            if let Err(e) = rt.block_on(run_ship(cfg, secret, open_ledger)) {
                eprintln!("fleetd gateway: {}: ship face stopped: {e:#}", cfg.self_host);
            }
        })
        .expect("spawn iroh-gateway thread")
}

/// Dial the flagship for one local connection and open its stream: a fresh
/// connection every time (see the module notes), registered in flight so
/// the loop can cut it. Every failure is an error to the caller (which
/// counts it and refuses the TCP side) — never a wait without a bound —
/// and asks the loop to probe now: a dial that fails is the first sign of
/// a flagship that moved or went away.
async fn open_stream(
    shared: &Shared,
    serial: u64,
) -> anyhow::Result<(Connection, SendStream, RecvStream)> {
    let target = shared
        .link
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| anyhow::anyhow!("flagship link is down"))?;
    let dial = tokio::time::timeout(
        shared.cfg.dial_timeout,
        shared.ep.connect(
            iroh_face::dial_addr_many(target.id, &target.hints),
            iroh_proto::ALPN_GATEWAY,
        ),
    )
    .await;
    let conn = match dial {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            shared.reprobe.notify_one();
            return Err(anyhow::anyhow!("dial {}: {e:#}", target.id));
        }
        Err(_) => {
            shared.reprobe.notify_one();
            return Err(anyhow::anyhow!(
                "dial {} timed out after {} ms",
                target.id,
                shared.cfg.dial_timeout.as_millis()
            ));
        }
    };
    let streams = tokio::time::timeout(OPEN_STREAM_TIMEOUT, conn.open_bi())
        .await
        .map_err(|_| anyhow::anyhow!("open stream on a fresh connection timed out"))?
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    shared.inflight.lock().unwrap().insert(serial, conn.clone());
    Ok((conn, streams.0, streams.1))
}

/// One local connection: dial the flagship (counting the failure when that
/// does not work — three in a row close the listener) and pipe both ways
/// until EOF. A connection that cannot be forwarded is reset, not left
/// half-open: the seat's client fails now.
async fn handle_conn(serial: u64, mut tcp: TcpStream, peer: SocketAddr, shared: Arc<Shared>) {
    let started = Instant::now();
    let _ = tcp.set_nodelay(true);
    let (conn, mut send, mut recv) = match open_stream(&shared, serial).await {
        Ok(opened) => opened,
        Err(e) => {
            let became_down = shared.degrade.lock().unwrap().dial_failed();
            let failures = shared.degrade.lock().unwrap().failures();
            if became_down {
                *shared.down_reason.lock().unwrap() = Some(format!("{e:#}"));
                shared.down.notify_one();
            }
            eprintln!(
                "fleetd gateway: #{} {peer}: not forwarded: {e:#} ({} consecutive dial failure(s){})",
                serial,
                failures,
                if became_down { ", closing the listener" } else { "" }
            );
            reset_on_close(&tcp);
            return;
        }
    };
    shared.degrade.lock().unwrap().dial_ok();
    let flow = relay(&mut tcp, &mut send, &mut recv).await;
    // Done, or cut by the loop (which drained the registry before the
    // stream could fail on its own): leave the registry either way, and
    // close rather than rely on the last handle dropping.
    let cut = shared.inflight.lock().unwrap().remove(&serial).is_none();
    conn.close(VarInt::from(RESET_CODE), b"");
    if !flow.clean || cut {
        reset_on_close(&tcp);
    }
    drop(tcp);
    eprintln!(
        "fleetd gateway: #{} {peer} <-> flagship {} up={} down={} bytes in {} ms{}",
        serial,
        conn.remote_id(),
        flow.up,
        flow.down,
        started.elapsed().as_millis(),
        if flow.clean && !cut { "" } else { " (cut)" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iroh_face::{spawn_accept_face_full, AcceptFaceHandle};
    use crate::iroh_liveness::LivenessCfg;
    use rusqlite::Connection as Db;
    use std::{
        io::{Read, Write},
        path::PathBuf,
        sync::atomic::AtomicBool,
    };
    // --- config

    /// Size cap for `read_to_end` in tests (the echo payload is 70 KB).
    const READ_LIMIT: usize = 1 << 20;


    #[test]
    fn cfg_reads_defaults_overrides_and_refuses_garbage() {
        assert_eq!(
            GatewayCfg::from_parts(None, None, None).unwrap(),
            GatewayCfg {
                listen: "127.0.0.1:8081".parse().unwrap(),
                upstream: "127.0.0.1:8081".parse().unwrap(),
                max_conns: 16,
            }
        );
        assert_eq!(
            GatewayCfg::from_parts(Some(" [::1]:9000 "), Some("127.0.0.1:9090"), Some(" 32 "))
                .unwrap(),
            GatewayCfg {
                listen: "[::1]:9000".parse().unwrap(),
                upstream: "127.0.0.1:9090".parse().unwrap(),
                max_conns: 32,
            }
        );
        // A cap of zero would refuse everything: floor at one.
        assert_eq!(GatewayCfg::from_parts(None, None, Some("0")).unwrap().max_conns, 1);
        let bad: [(Option<&str>, Option<&str>, Option<&str>); 5] = [
            (Some("8081"), Some("127.0.0.1:8081"), None),
            (Some("127.0.0.1"), Some("127.0.0.1:8081"), None),
            (None, Some("bifrost"), None),
            (None, None, Some("sixteen")),
            (None, None, Some("-1")),
        ];
        for (listen, upstream, max) in bad {
            let err = GatewayCfg::from_parts(listen, upstream, max).unwrap_err();
            assert!(!err.is_empty(), "{err}");
        }
        assert!(err_names_var(GatewayCfg::from_parts(Some("x"), None, None).unwrap_err(), "FLEETD_GATEWAY_LISTEN"));

        // No flagship URL: not a ship, the face idles.
        let gw = GatewayCfg::from_parts(None, None, None).unwrap();
        assert_eq!(ShipCfg::from_parts(gw, None).unwrap(), None);
        let ship = ShipCfg::from_parts(
            gw,
            LivenessCfg::from_parts(Some("http://192.0.2.10:3790"), Some("work-runner"), None)
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ship.listen, gw.listen);
        assert_eq!(ship.flagship_url, "http://192.0.2.10:3790");
        assert_eq!(ship.self_host, "work-runner");
        assert_eq!(
            (ship.probe_secs, ship.retry_secs, ship.fail_threshold, ship.dial_timeout),
            (10, 5, 3, DIAL_TIMEOUT)
        );
    }

    fn err_names_var(err: String, var: &str) -> bool {
        err.contains(var)
    }

    // --- gate

    /// The cap admits exactly `max` streams, refuses the next on the spot,
    /// and a finished stream hands its slot back.
    #[test]
    fn gate_admits_max_then_refuses_and_frees_on_drop() {
        let gate = Gate::new(16);
        assert_eq!((gate.max(), gate.live()), (16, 0));
        let mut held = Vec::new();
        for i in 1..=16 {
            held.push(gate.try_acquire().expect("within the cap"));
            assert_eq!(gate.live(), i);
        }
        assert!(gate.try_acquire().is_none(), "the 17th must be refused");
        assert_eq!(gate.live(), 16, "a refusal takes no slot");
        drop(held.pop());
        assert_eq!(gate.live(), 15);
        let again = gate.try_acquire().expect("a freed slot is reusable");
        assert_eq!(gate.live(), 16);
        drop(again);
        drop(held);
        assert_eq!(gate.live(), 0);
        assert!(gate.try_acquire().is_some());
    }

    /// Racing acquirers never overshoot the cap (compare-exchange loop).
    #[test]
    fn gate_holds_the_cap_under_contention() {
        let gate = Arc::new(Gate::new(16));
        let got = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (gate, got) = (Arc::clone(&gate), &got);
                s.spawn(move || {
                    for _ in 0..200 {
                        if let Some(p) = gate.try_acquire() {
                            got.fetch_add(1, Ordering::Relaxed);
                            assert!(gate.live() <= 16);
                            std::thread::sleep(Duration::from_micros(200));
                            drop(p);
                        } else {
                            std::thread::yield_now();
                        }
                    }
                });
            }
        });
        assert_eq!(gate.live(), 0, "every permit comes back");
        assert!(got.load(Ordering::Relaxed) >= 200, "admissions happened");
    }

    // --- degrade

    /// Dial failures count up to the threshold and then close; only a
    /// successful probe reopens; a failed probe closes at once.
    #[test]
    fn degrade_follows_dials_and_probes() {
        let mut d = Degrade::new(3);
        assert_eq!(d.link(), Link::Up);
        assert!(!d.dial_failed());
        assert!(!d.dial_failed());
        assert_eq!((d.link(), d.failures()), (Link::Up, 2));
        d.dial_ok();
        assert_eq!(d.failures(), 0, "a good dial starts the streak over");
        assert!(!d.dial_failed());
        assert!(!d.dial_failed());
        assert!(d.dial_failed(), "the third in a row closes");
        assert_eq!(d.link(), Link::Down);
        // While down, dials change nothing; only the probe reopens.
        assert!(!d.dial_failed());
        d.dial_ok();
        assert_eq!(d.link(), Link::Down);
        assert!(d.probe_ok(), "a reached flagship reopens");
        assert_eq!(d.link(), Link::Up);
        assert!(!d.probe_ok(), "already up: no transition");
        assert!(d.probe_failed(), "a lost flagship closes at once");
        assert_eq!(d.link(), Link::Down);
        assert!(!d.probe_failed(), "already down: no transition");
        assert!(d.probe_ok());
        // Threshold floor: one failure is enough when configured so.
        let mut one = Degrade::new(0);
        assert!(one.dial_failed());
        assert_eq!(one.link(), Link::Down);
    }

    // --- fixtures

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gateway-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tmp_ledger(dir: &std::path::Path) -> LedgerOpener {
        let path = dir.join("ledger.db");
        let opener: LedgerOpener = Arc::new(move || {
            let c = Db::open(&path)?;
            c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
            store::ledger::migrate(&c)?;
            Ok(c)
        });
        opener().unwrap();
        opener
    }

    fn key(dir: &std::path::Path, tag: &str) -> SecretKey {
        iroh_face::load_or_create_secret(&dir.join(format!("{tag}.key"))).unwrap()
    }

    fn hint(ep: &Endpoint) -> SocketAddr {
        ep.bound_sockets()
            .iter()
            .find(|sa| sa.is_ipv4())
            .copied()
            .expect("ipv4 bound socket")
    }

    /// Stop the accept face: request_close first (or the face supervisor
    /// treats the bare close as face death and rebuilds, and the join never
    /// completes), close the endpoint on the test's runtime, then wait for
    /// its thread.
    async fn shutdown(face: AcceptFaceHandle, ep: Endpoint) {
        face.request_close();
        ep.close().await;
        let _ = face.join.join();
    }

    /// A std thread answering every TCP connection with the discovery
    /// document until stopped: the HTTP face of a loopback "flagship".
    /// Binds where told, so a "restart" can come back on the same port —
    /// the ship's `FLEETD_FLAGSHIP_URL` does not change.
    struct Discovery {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Discovery {
        fn start(bind: SocketAddr, doc: String) -> Self {
            let listener = std::net::TcpListener::bind(bind).unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let join = std::thread::spawn(move || {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    doc.len(),
                    doc
                );
                while !flag.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut s, _)) => {
                            // Drain the request head, then answer.
                            let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut buf = [0u8; 1024];
                            let _ = s.read(&mut buf);
                            let _ = s.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                stop,
                join: Some(join),
            }
        }

        /// Serve stops: the port is gone once this returns.
        fn stop(mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(j) = self.join.take() {
                j.join().unwrap();
            }
        }
    }

    /// Echo upstream: every TCP connection gets its bytes back once it
    /// half-closes (the HTTP request shape), or after `pause` of silence.
    fn echo_upstream(pause: Duration) -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(s) = s else { continue };
                std::thread::spawn(move || {
                    let mut s = s;
                    let _ = s.set_read_timeout(Some(pause));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let _ = s.write_all(&buf);
                });
            }
        });
        addr
    }

    fn gateway_face(
        dir: &std::path::Path,
        upstream: SocketAddr,
        max: usize,
        peers: Vec<EndpointId>,
        opener: LedgerOpener,
    ) -> (AcceptFaceHandle, Endpoint) {
        let face = spawn_accept_face_full(
            key(dir, "flagship"),
            Arc::new(|_, _| {}),
            Arc::new(|_, _| fleetd_core::iroh_proto::ExecResult::refused("no exec here")),
            Some(Arc::new(GatewayAccept {
                gate: Gate::new(max),
                upstream,
                peers: Arc::new(PeerGate::new(peers, Some(opener))),
            })),
        );
        let ep = face
            .endpoint
            .recv_timeout(Duration::from_secs(10))
            .expect("face thread alive")
            .expect("server endpoint binds");
        (face, ep)
    }

    // --- loopback: the pipe

    /// A client half-closes after its request; the echo upstream answers;
    /// the answer comes back whole through the flagship's pump. Also the
    /// bytes-not-frames property: binary data crosses unchanged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_pumps_both_ways_over_loopback() {
        let dir = tmp_dir("relay");
        let opener = tmp_ledger(&dir);
        let ship_key = key(&dir, "ship");
        let (face, ep) = gateway_face(&dir, echo_upstream(Duration::from_secs(5)), 16, vec![ship_key.public()], opener);
        let client = iroh_face::build_endpoint(&ship_key).await.unwrap();
        let conn = client
            .connect(iroh_face::dial_addr(ep.id(), Some(hint(&ep))), iroh_proto::ALPN_GATEWAY)
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let payload: Vec<u8> = (0..70_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        send.write_all(&payload).await.unwrap();
        send.finish().unwrap();
        let got = recv.read_to_end(READ_LIMIT).await.unwrap();
        assert_eq!(got, payload, "echo through the forward face");
        shutdown(face, ep).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- loopback: the gate

    /// With a cap of two: two idle streams hold both slots, the third is
    /// reset on the spot (an error, not a hang, and nothing reaches the
    /// upstream), and finishing one hands its slot to the next stream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_resets_the_stream_past_the_cap_and_recycles_slots() {
        use std::sync::mpsc;
        let dir = tmp_dir("gate");
        let opener = tmp_ledger(&dir);
        let ship_key = key(&dir, "ship");
        // An upstream that reports every connection it sees, then holds it
        // until a second byte arrives, then closes: a "busy model" the test
        // releases by hand. (A QUIC stream only reaches the peer with its
        // first byte, so every opened stream here starts with one.)
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        let tx = Arc::new(tx);
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { continue };
                let tx = Arc::clone(&tx);
                std::thread::spawn(move || {
                    let mut b = [0u8; 1];
                    let _ = s.read(&mut b);
                    let _ = tx.send(());
                    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                    let _ = s.read(&mut b);
                    let _ = s.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        let (face, ep) = gateway_face(&dir, upstream, 2, vec![ship_key.public()], opener);
        let client = iroh_face::build_endpoint(&ship_key).await.unwrap();
        let conn = client
            .connect(iroh_face::dial_addr(ep.id(), Some(hint(&ep))), iroh_proto::ALPN_GATEWAY)
            .await
            .unwrap();

        let held = tokio::time::Duration::from_secs(10);
        let (mut s1, mut r1) = conn.open_bi().await.unwrap();
        s1.write_all(b"o").await.unwrap();
        let (mut s2, mut r2) = conn.open_bi().await.unwrap();
        s2.write_all(b"o").await.unwrap();
        rx.recv_timeout(held).expect("upstream saw stream 1");
        rx.recv_timeout(held).expect("upstream saw stream 2");

        // The third: the flagship has no slot, so it resets both
        // directions immediately. (Its write may land or be stopped — the
        // read is what must not hang.)
        let (mut s3, mut r3) = conn.open_bi().await.unwrap();
        let _ = s3.write_all(b"third").await;
        let t0 = Instant::now();
        let third = tokio::time::timeout(held, r3.read_to_end(READ_LIMIT)).await;
        assert!(third.is_ok(), "the refusal must not hang");
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        let third = third.unwrap();
        assert!(
            match &third {
                Err(_) => true,
                Ok(v) => v.is_empty(),
            },
            "nothing may come back: {third:?}"
        );
        assert!(rx.try_recv().is_err(), "the refused stream never reached the upstream");

        // Release stream 1: the upstream reads its second byte and closes,
        // the pump ends, its permit frees — and a fourth stream lands.
        s1.write_all(b"r").await.unwrap();
        s1.finish().unwrap();
        let t1 = Instant::now();
        let buf1 = tokio::time::timeout(held, r1.read_to_end(READ_LIMIT)).await.unwrap().unwrap();
        assert!(buf1.is_empty(), "the busy upstream sends nothing back");
        assert!(t1.elapsed() < Duration::from_secs(2), "half-close must reach the upstream at once: {:?}", t1.elapsed());
        let (mut s4, mut r4) = conn.open_bi().await.unwrap();
        s4.write_all(b"o").await.unwrap();
        s4.finish().unwrap();
        rx.recv_timeout(held).expect("upstream saw stream 4");
        let buf4 = tokio::time::timeout(held, r4.read_to_end(READ_LIMIT)).await.unwrap().unwrap();
        assert!(buf4.is_empty());

        // Stream 2 was held throughout: still alive, release it too.
        s2.write_all(b"r").await.unwrap();
        s2.finish().unwrap();
        let buf2 = tokio::time::timeout(held, r2.read_to_end(READ_LIMIT)).await.unwrap().unwrap();
        assert!(buf2.is_empty());

        shutdown(face, ep).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- loopback: the ship face

    /// A loopback port for the ship listener, below the kernel's ephemeral
    /// range so parallel tests (and the fixtures' `:0` binds) can never be
    /// handed the same number; `slot` keeps tests apart.
    fn listen_port(slot: u16) -> SocketAddr {
        let base = 21000 + slot * 100;
        for p in base..base + 50 {
            if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", p)) {
                return l.local_addr().unwrap();
            }
        }
        panic!("no free port in {base}..{}", base + 50);
    }

    /// Poll `f` until it returns Some, within `budget`.
    async fn eventually<T>(budget: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
        let t0 = Instant::now();
        loop {
            if let Some(v) = f() {
                return Some(v);
            }
            if t0.elapsed() > budget {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn echo_once(addr: SocketAddr, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(payload).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).map_err(|e| e.to_string())?;
        Ok(got)
    }

    /// The whole ship face against a loopback flagship: the listener opens
    /// after the first probe, a connection round-trips through the forward
    /// face, the flagship's discovery going away closes the listener within
    /// one probe period (new connections refused, not hung), and discovery
    /// coming back rebinds it — the ship's serve never restarts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ship_face_follows_the_flagship_down_and_back() {
        let dir = tmp_dir("ship-face");
        let opener = tmp_ledger(&dir);
        let ship_key = key(&dir, "ship");
        let upstream = echo_upstream(Duration::from_secs(5));
        let (face, ep) = gateway_face(&dir, upstream, 16, vec![ship_key.public()], opener.clone());
        let flagship_id = ep.id();
        store::iroh::endpoint_pin(&opener().unwrap(), "flagship", &flagship_id.to_string(), 1).unwrap();
        let doc = iroh_liveness::discovery_doc(&flagship_id, &ep.bound_sockets(), "flagship");
        let discovery = Discovery::start("127.0.0.1:0".parse().unwrap(), doc);
        let http = discovery.addr;

        let listen = listen_port(0);
        let cfg = ship_cfg(listen, http, 1);
        let ship = spawn_ship(&cfg, &ship_key, &opener);
        let open = |addr: &SocketAddr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(500))
                .ok()
                .map(drop)
        };
        let refused = |addr: &SocketAddr| {
            match std::net::TcpStream::connect_timeout(addr, Duration::from_millis(500)) {
                Ok(s) => {
                    drop(s);
                    None
                }
                Err(e) => Some(e.kind()),
            }
        };

        // Up: the listener binds after the first probe, and a connection
        // round-trips through the forward face.
        let bound = eventually(Duration::from_secs(15), || open(&listen)).await;
        assert!(bound.is_some(), "listener never opened");
        assert_eq!(echo_once(listen, b"ping").unwrap(), b"ping");

        // Flagship serve stops: HTTP face and iroh face both gone. Within
        // one probe period new connections are refused outright.
        let t0 = Instant::now();
        discovery.stop();
        shutdown(face, ep).await;
        let kind = eventually(Duration::from_secs(15), || refused(&listen)).await;
        assert_eq!(
            kind,
            Some(std::io::ErrorKind::ConnectionRefused),
            "refused, not hung or reset"
        );
        // 1 s probe cadence + 100 ms poll: far under the 30 s the design allows.
        assert!(t0.elapsed() < Duration::from_secs(10), "closed after {:?}", t0.elapsed());

        // Flagship serve restarts: same key (same id, still pinned), a new
        // UDP port, HTTP back on the same port. The ship's next retry finds
        // it and rebinds by itself — its serve never restarted.
        let (face, ep) = gateway_face(&dir, upstream, 16, vec![ship_key.public()], opener.clone());
        assert_eq!(ep.id(), flagship_id, "a restart keeps the identity");
        let doc = iroh_liveness::discovery_doc(&ep.id(), &ep.bound_sockets(), "flagship");
        let again = Discovery::start(http, doc);
        let rebound = eventually(Duration::from_secs(15), || open(&listen)).await;
        assert!(rebound.is_some(), "listener never came back");
        assert_eq!(echo_once(listen, b"again").unwrap(), b"again");

        ship.abort();
        again.stop();
        shutdown(face, ep).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The flagship's iroh face restarts while its HTTP face stays up (a
    /// new UDP port, the same id) and the probe cadence is a minute: the
    /// first connection's dial hits the old port and fails, the loop looks
    /// again at once, and the next connection lands — not a minute later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ship_face_reprobes_at_once_when_the_flagship_changed_port() {
        let dir = tmp_dir("ship-reprobe");
        let opener = tmp_ledger(&dir);
        let ship_key = key(&dir, "ship");
        let upstream = echo_upstream(Duration::from_secs(5));
        let (face, ep) = gateway_face(&dir, upstream, 16, vec![ship_key.public()], opener.clone());
        store::iroh::endpoint_pin(&opener().unwrap(), "flagship", &ep.id().to_string(), 1).unwrap();
        let doc = iroh_liveness::discovery_doc(&ep.id(), &ep.bound_sockets(), "flagship");
        let discovery = Discovery::start("127.0.0.1:0".parse().unwrap(), doc);
        let http = discovery.addr;

        let listen = listen_port(1);
        let cfg = ship_cfg(listen, http, 60);
        let ship = spawn_ship(&cfg, &ship_key, &opener);
        let ok = |payload: &'static [u8]| echo_once(listen, payload).ok().filter(|g| g == payload);
        let first = eventually(Duration::from_secs(15), || ok(b"one")).await;
        assert!(first.is_some(), "listener never opened");

        // Only the iroh face goes away and comes back (same key: same id,
        // new port); discovery now publishes the new port.
        shutdown(face, ep).await;
        discovery.stop();
        let (face, ep) = gateway_face(&dir, upstream, 16, vec![ship_key.public()], opener.clone());
        let doc = iroh_liveness::discovery_doc(&ep.id(), &ep.bound_sockets(), "flagship");
        let again = Discovery::start(http, doc);

        // The old port is dead: the first connection fails (within the dial
        // bound), which makes the loop probe again at once.
        let t0 = Instant::now();
        let mut first_failed = false;
        let landed = eventually(Duration::from_secs(15), || {
            if echo_once(listen, b"two").is_err() {
                first_failed = true;
                return None;
            }
            ok(b"two")
        })
        .await;
        assert!(landed.is_some(), "never landed on the new port");
        assert!(first_failed, "the stale connection must have failed first");
        assert!(t0.elapsed() < Duration::from_secs(10), "recovered after {:?}", t0.elapsed());

        ship.abort();
        again.stop();
        shutdown(face, ep).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Upstream that holds every connection open until the other end goes
    /// away (a model still generating), and reports the first bytes each
    /// one sent: the proof that a given request is in flight on the
    /// flagship side.
    fn hold_upstream() -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(s) = s else { continue };
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut s = s;
                    let mut chunk = [0u8; 4096];
                    while let Ok(n) = s.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        let _ = tx.send(chunk[..n].to_vec());
                    }
                });
            }
        });
        (addr, rx)
    }

    /// Wait for the upstream to see a request with exactly these bytes.
    fn reached(
        rx: &std::sync::mpsc::Receiver<Vec<u8>>,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match rx.recv_timeout(left) {
                Ok(got) if got == payload => return Some(got),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    /// A client that sends a request and then waits without half-closing:
    /// the shape of a request in flight. Reports how its read ended — `Ok(0)`
    /// is a FIN, an error kind a reset, no report a hang.
    fn hold(
        addr: SocketAddr,
        payload: &'static [u8],
    ) -> std::sync::mpsc::Receiver<Result<usize, std::io::ErrorKind>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
            s.write_all(payload).unwrap();
            let mut buf = [0u8; 64];
            let _ = tx.send(s.read(&mut buf).map_err(|e| e.kind()));
        });
        rx
    }

    fn ended(rx: &std::sync::mpsc::Receiver<Result<usize, std::io::ErrorKind>>) -> Option<Result<usize, std::io::ErrorKind>> {
        rx.recv_timeout(Duration::from_millis(200)).ok()
    }

    fn ship_cfg(listen: SocketAddr, http: SocketAddr, probe_secs: u64) -> ShipCfg {
        ShipCfg {
            listen,
            flagship_url: format!("http://127.0.0.1:{}", http.port()),
            self_host: "work-runner".into(),
            probe_secs,
            retry_secs: 1,
            fail_threshold: 3,
            dial_timeout: Duration::from_millis(800),
        }
    }

    fn spawn_ship(cfg: &ShipCfg, secret: &SecretKey, opener: &LedgerOpener) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let cfg = cfg.clone();
        let secret = secret.clone();
        let opener = opener.clone();
        tokio::spawn(async move { run_ship(&cfg, &secret, &opener).await })
    }

    fn open(addr: &SocketAddr) -> bool {
        std::net::TcpStream::connect_timeout(addr, Duration::from_millis(500)).is_ok()
    }

    fn refused(addr: &SocketAddr) -> Option<std::io::ErrorKind> {
        std::net::TcpStream::connect_timeout(addr, Duration::from_millis(500))
            .err()
            .map(|e| e.kind())
    }

    /// A flagship gateway face on this runtime, its accept loop holding the
    /// only endpoint handle: `kill` drops that handle without `close()`, and
    /// iroh aborts the endpoint — the ship sees silence, exactly a killed
    /// serve. (`close()` would send CONNECTION_CLOSE and cut every pipe at
    /// once, which a kill does not.)
    struct LiveFlagship {
        id: EndpointId,
        bound: Vec<SocketAddr>,
        accept: tokio::task::JoinHandle<()>,
    }

    impl LiveFlagship {
        async fn start(dir: &std::path::Path, upstream: SocketAddr, peers: Vec<EndpointId>, opener: LedgerOpener) -> Self {
            let ep = iroh_face::build_endpoint(&key(dir, "flagship")).await.unwrap();
            let (id, bound) = (ep.id(), ep.bound_sockets());
            let gw = Arc::new(GatewayAccept {
                gate: Gate::new(16),
                upstream,
                peers: Arc::new(PeerGate::new(peers, Some(opener))),
            });
            let accept = tokio::spawn(async move {
                while let Some(incoming) = ep.accept().await {
                    let Ok(accepting) = incoming.accept() else { continue };
                    let Ok(conn) = accepting.await else { continue };
                    let remote = conn.remote_id();
                    let gw = Arc::clone(&gw);
                    tokio::spawn(async move { serve_gateway_conn(conn, remote, gw).await });
                }
            });
            Self { id, bound, accept }
        }

        /// A killed serve: the endpoint is aborted, nobody is told.
        async fn kill(self) {
            self.accept.abort();
            let _ = self.accept.await;
        }
    }

    /// A request in flight when the flagship is killed is cut by the next
    /// probe: its client gets a reset within one probe period, not a 30 s
    /// hang at the QUIC idle timeout; new connections are refused outright;
    /// and the restarted flagship (same id, new port) is picked up with the
    /// dead connection out of iroh's way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ship_face_cuts_inflight_connections_when_the_flagship_is_killed() {
        let dir = tmp_dir("ship-kill");
        let opener = tmp_ledger(&dir);
        let ship_key = key(&dir, "ship");
        let (upstream, seen) = hold_upstream();
        let flagship = LiveFlagship::start(&dir, upstream, vec![ship_key.public()], opener.clone()).await;
        let id = flagship.id;
        store::iroh::endpoint_pin(&opener().unwrap(), "flagship", &id.to_string(), 1).unwrap();
        let doc = iroh_liveness::discovery_doc(&id, &flagship.bound, "flagship");
        let discovery = Discovery::start("127.0.0.1:0".parse().unwrap(), doc);
        let http = discovery.addr;

        let listen = listen_port(2);
        let cfg = ship_cfg(listen, http, 1);
        let ship = spawn_ship(&cfg, &ship_key, &opener);
        assert!(eventually(Duration::from_secs(15), || open(&listen).then_some(())).await.is_some(), "listener never opened");

        // One request in flight: the flagship's upstream has its bytes.
        let held = hold(listen, b"held");
        reached(&seen, b"held").expect("request never reached the upstream");

        // Killed. The held client is reset within one probe period (1 s
        // here), far from the 30 s the idle timeout would take, and new
        // connections are refused, not accepted.
        let t0 = Instant::now();
        discovery.stop();
        flagship.kill().await;
        let how = eventually(Duration::from_secs(15), || ended(&held)).await;
        assert_eq!(
            how,
            Some(Err(std::io::ErrorKind::ConnectionReset)),
            "the in-flight client must be reset, not FIN'd or left hanging"
        );
        assert!(t0.elapsed() < Duration::from_secs(10), "cut after {:?}", t0.elapsed());
        let kind = eventually(Duration::from_secs(15), || refused(&listen)).await;
        assert_eq!(kind, Some(std::io::ErrorKind::ConnectionRefused), "refused, not hung or reset");

        // Flagship serve restarts: same key (same id, still pinned), a new
        // UDP port, HTTP back on the same port. The dead connection is gone
        // from the ship's endpoint, so its next retry follows the new
        // address and a fresh request is in flight again.
        let flagship = LiveFlagship::start(&dir, upstream, vec![ship_key.public()], opener.clone()).await;
        assert_eq!(flagship.id, id, "a restart keeps the identity");
        let doc = iroh_liveness::discovery_doc(&flagship.id, &flagship.bound, "flagship");
        let again = Discovery::start(http, doc);
        let back = eventually(Duration::from_secs(15), || open(&listen).then_some(())).await.is_some();
        assert!(back, "listener never came back");
        assert!(t0.elapsed() < Duration::from_secs(30), "back after {:?}", t0.elapsed());
        let _fresh = hold(listen, b"fresh");
        reached(&seen, b"fresh").expect("fresh request never reached the upstream");

        ship.abort();
        again.stop();
        flagship.kill().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request in flight when the flagship is killed and restarts (new
    /// UDP port, probe cadence a minute away): the next connection's dial
    /// hits the old port — iroh keeps it selected while the dead connection
    /// is open — and fails within the dial bound; that makes the loop look
    /// again at once, cut the dead connection, and the connection after
    /// that lands on the new port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ship_face_cuts_inflight_connections_when_the_flagship_moved() {
        let dir = tmp_dir("ship-moved");
        let opener = tmp_ledger(&dir);
        let ship_key = key(&dir, "ship");
        let (upstream, seen) = hold_upstream();
        let flagship = LiveFlagship::start(&dir, upstream, vec![ship_key.public()], opener.clone()).await;
        store::iroh::endpoint_pin(&opener().unwrap(), "flagship", &flagship.id.to_string(), 1).unwrap();
        let doc = iroh_liveness::discovery_doc(&flagship.id, &flagship.bound, "flagship");
        let discovery = Discovery::start("127.0.0.1:0".parse().unwrap(), doc);
        let http = discovery.addr;

        let listen = listen_port(3);
        let cfg = ship_cfg(listen, http, 60);
        let ship = spawn_ship(&cfg, &ship_key, &opener);
        assert!(eventually(Duration::from_secs(15), || open(&listen).then_some(())).await.is_some(), "listener never opened");
        let held = hold(listen, b"held");
        reached(&seen, b"held").expect("request never reached the upstream");

        // Killed and restarted under the cadence: same key, new port,
        // discovery publishing it. Nothing probes on its own for a minute.
        flagship.kill().await;
        discovery.stop();
        let flagship = LiveFlagship::start(&dir, upstream, vec![ship_key.public()], opener.clone()).await;
        let doc = iroh_liveness::discovery_doc(&flagship.id, &flagship.bound, "flagship");
        let again = Discovery::start(http, doc);

        // The next connection dials the old port and is refused within the
        // dial bound; that makes the loop probe, find the move, and cut the
        // held connection — the only thing that could (nothing was told).
        let t0 = Instant::now();
        let second = hold(listen, b"second");
        let how = eventually(Duration::from_secs(15), || ended(&second)).await;
        assert_eq!(how, Some(Err(std::io::ErrorKind::ConnectionReset)), "the dial to the old port must be refused");
        assert!(t0.elapsed() < Duration::from_secs(5), "refused after {:?}", t0.elapsed());
        let how = eventually(Duration::from_secs(15), || ended(&held)).await;
        assert_eq!(
            how,
            Some(Err(std::io::ErrorKind::ConnectionReset)),
            "the in-flight client must be cut once the move is known"
        );
        assert!(t0.elapsed() < Duration::from_secs(10), "cut after {:?}", t0.elapsed());

        // With the dead connection out of the way the next dial follows the
        // new address; the refused one never reached the flagship.
        let _third = hold(listen, b"third");
        reached(&seen, b"third").expect("never landed on the new port");
        assert!(t0.elapsed() < Duration::from_secs(10), "landed after {:?}", t0.elapsed());
        assert!(
            seen.try_iter().all(|p| p != b"second"),
            "the refused request must not have been forwarded"
        );

        ship.abort();
        again.stop();
        flagship.kill().await;
        let _ = std::fs::remove_dir_all(&dir);
    }


    // --- peer gate

    #[test]
    fn peer_gate_trusts_pins_and_asks_the_ledger_once() {
        let dir = tmp_dir("peers");
        let opener = tmp_ledger(&dir);
        let a = SecretKey::generate().public();
        let b = SecretKey::generate().public();
        store::iroh::endpoint_pin(&opener().unwrap(), "work-runner", &b.to_string(), 1).unwrap();
        let gate = PeerGate::new([a], Some(opener));
        assert!(gate.allows(a), "pinned in memory");
        assert!(gate.allows(b), "pinned in the ledger");
        assert!(!gate.allows(SecretKey::generate().public()));
        // No ledger at all: memory only, never an error.
        let bare = PeerGate::new([a], None);
        assert!(bare.allows(a));
        assert!(!bare.allows(b));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
