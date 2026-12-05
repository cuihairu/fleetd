//! iroh Endpoint IO face (IROH-001 hb channel, IROH-002 exec channel).
//!
//! Owns everything with sockets in the iroh transport: secret-key file
//! persistence, endpoint construction, the flagship-side accept loop (hb
//! echo + ledger ingest; exec request → local run → result) and the dial
//! face used by the CLI and the PoC.
//!
//! Design anchors (docs/design/iroh-transport.md, remote-exec-route.md §4):
//! - Node identity = `EndpointId` (the public half of the local secret key).
//! - `presets::Minimal` starts direct-only by default. A fleet-configured
//!   HTTPS relay can supply a route without using public relay defaults.
//! - fleetd keeps the routing brain; iroh only carries bytes (end-to-end
//!   encrypted by QUIC/TLS, no home-grown crypto).
//! - Exec runs only for known peers: an EndpointId no heartbeat ever
//!   registered gets a refusal row, never a shell (see
//!   [`default_exec_handler`]).
//!
//! The sync serve process reaches this async face through
//! [`spawn_accept_face_with`]: a dedicated OS thread running its own tokio
//! current-thread runtime, so the HTTP fallback world and the iroh world
//! never share an executor.

use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use iroh::{
    endpoint::{presets, Connection, RecvStream, SendStream},
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use rusqlite::Connection as Db;

use fleetd_core::iroh_proto::{self, ExecRequest, ExecResult, HbEnvelope};

/// A heartbeat seen by the accept side is proof the agent is alive: rows
/// older than this window count as unseen by the route face.
pub const AGENT_SEEN_WINDOW_SECS: i64 = 600;

/// Where the node identity lives. Local file, 0600 on unix — the secret key
/// never goes into the ledger (only public EndpointIds are stored there).
pub fn secret_file_path() -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".fleetd")
        .join("iroh_secret.key")
}

/// Load the node secret key from `path`, creating a fresh identity if the
/// file is absent. The file must hold exactly 32 raw bytes (the ed25519
/// seed); a wrong-size file is refused rather than silently regenerated —
/// an identity change must be an operator decision, not a side effect.
pub fn load_or_create_secret(path: &Path) -> Result<SecretKey> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() == 32 => {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&bytes);
            Ok(SecretKey::from_bytes(&seed))
        }
        Ok(_) => anyhow::bail!(
            "iroh secret file {} has wrong size (want 32 raw bytes); refusing to regenerate",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            std::fs::write(path, key.to_bytes())
                .with_context(|| format!("write {}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Build the fleet endpoint: Minimal preset (ring TLS, no n0 bootstrap —
/// outbound fallback must not touch third-party relays), no relay this
/// ticket (LAN PoC; the dev relay is a later ticket), every ALPN registered.
pub async fn build_endpoint(secret: &SecretKey) -> Result<Endpoint> {
    build_endpoint_on(secret, None).await
}

const RELAY_URL_ENV: &str = "FLEETD_IROH_RELAY_URL";

fn parse_relay_url(value: &str) -> Result<RelayUrl> {
    let url: RelayUrl = value.trim().parse().context("invalid iroh relay URL")?;
    anyhow::ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{RELAY_URL_ENV} must be an HTTPS URL without credentials, query or fragment"
    );
    Ok(url)
}

fn configured_relay() -> Result<Option<RelayUrl>> {
    match std::env::var(RELAY_URL_ENV) {
        Ok(value) if !value.trim().is_empty() => parse_relay_url(&value).map(Some),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).context(RELAY_URL_ENV),
    }
}

fn relay_mode(relay: Option<RelayUrl>) -> RelayMode {
    match relay {
        Some(url) => RelayMode::custom([url]),
        None => RelayMode::Disabled,
    }
}

/// Like [`build_endpoint`], with an optional explicit bind address (e.g.
/// `127.0.0.1:0` for loopback tests). Default bind is the unspecified
/// address on all interfaces, which is what serve and the CLI want.
pub async fn build_endpoint_on(secret: &SecretKey, bind: Option<&str>) -> Result<Endpoint> {
    let mut b = Endpoint::builder(presets::Minimal)
        .secret_key(secret.clone())
        .alpns(vec![
            iroh_proto::ALPN_HB.to_vec(),
            iroh_proto::ALPN_EXEC.to_vec(),
            iroh_proto::ALPN_GATEWAY.to_vec(),
        ])
        .relay_mode(relay_mode(configured_relay()?));
    if let Some(addr) = bind {
        b = b.bind_addr(addr).context("invalid bind address")?;
    }
    let ep = b.bind().await.context("bind iroh endpoint")?;
    Ok(ep)
}

/// Dialing address for a peer: the EndpointId is mandatory (it is the
/// identity), a direct `ip:port` hint is optional. Without a hint and
/// without a relay or lookup service the dialer relies on what iroh can
/// discover — the PoC CLI takes `--addr` so two fresh LAN nodes can find
/// each other deterministically.
pub fn dial_addr(id: EndpointId, direct_hint: Option<SocketAddr>) -> EndpointAddr {
    match direct_hint {
        Some(sa) => dial_addr_many(id, &[sa]),
        None => dial_addr_many(id, &[]),
    }
}

/// [`dial_addr`] with several direct hints (every address a flagship
/// hostname resolved to, in order): iroh tries them until one answers.
pub fn dial_addr_many(id: EndpointId, hints: &[SocketAddr]) -> EndpointAddr {
    // Endpoint construction already validated this configuration. Add the
    // trusted relay as a hint even when there is no direct address.
    dial_addr_with_relay(id, hints, configured_relay().ok().flatten())
}

fn dial_addr_with_relay(
    id: EndpointId,
    hints: &[SocketAddr],
    relay: Option<RelayUrl>,
) -> EndpointAddr {
    let addrs = hints.iter().copied().map(TransportAddr::Ip)
        .chain(relay.into_iter().map(TransportAddr::Relay));
    EndpointAddr::new(id).with_addrs(addrs)
}

/// The endpoint this process bound for the accept face: `(id, bound
/// sockets)`, published by [`spawn_accept_face_full`] right after each bind
/// so the HTTP discovery face (`GET /v1/iroh`) and the real face can never
/// disagree. The UDP port is random per restart — it cannot be configured
/// ahead of time, only discovered. A Mutex, not a OnceLock: the face
/// supervisor (IROH-FACE-HEAL) rebuilds the endpoint after an unexpected
/// accept-loop exit, the rebuilt bind carries a fresh random port, and the
/// discovery data must be re-publishable or ships would dial dead ports.
static BOUND_ENDPOINT: std::sync::Mutex<Option<(EndpointId, Vec<SocketAddr>)>> =
    std::sync::Mutex::new(None);

/// `(id, bound sockets)` of this process's accept face; None when no
/// endpoint was bound (iroh face disabled or the bind failed).
pub fn bound_endpoint() -> Option<(EndpointId, Vec<SocketAddr>)> {
    let slot = BOUND_ENDPOINT.lock().unwrap_or_else(|p| p.into_inner());
    slot.clone()
}

/// Publish the live `(id, bound sockets)` pair; called after every bind,
/// first or supervisor rebuild.
fn set_bound_endpoint(id: EndpointId, sockets: Vec<SocketAddr>) {
    let mut slot = BOUND_ENDPOINT.lock().unwrap_or_else(|p| p.into_inner());
    *slot = Some((id, sockets));
}

/// Outcome of one heartbeat echo roundtrip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoOutcome {
    /// The flagship echoed byte-identical payload back.
    Matched,
    /// Echo arrived but the bytes differ (two sides disagree on the frame).
    Mismatch,
}

/// Read one length-prefixed frame off a stream: 4-byte header, then exactly
/// the announced payload. Oversized or short frames are errors; the caller
/// decides whether that ends the stream or just skips it.
async fn read_frame(recv: &mut RecvStream) -> Result<Vec<u8>> {
    let mut header = [0u8; 4];
    recv.read_exact(&mut header)
        .await
        .context("read frame header")?;
    let declared = u32::from_be_bytes(header);
    if declared > iroh_proto::MAX_FRAME_LEN {
        anyhow::bail!("frame length {declared} exceeds cap");
    }
    let mut payload = vec![0u8; declared as usize];
    recv.read_exact(&mut payload)
        .await
        .context("read frame payload")?;
    Ok(payload)
}

/// Write one already-encoded frame and finish the send side (sync finish
/// signals "frame complete" without closing the connection).
async fn write_frame_bytes(send: &mut SendStream, frame: &[u8]) -> Result<()> {
    send.write_all(frame).await.context("write frame")?;
    send.finish().context("finish send side")
}

/// Encode `payload` and write it as one frame.
async fn write_frame(send: &mut SendStream, payload: &[u8]) -> Result<()> {
    write_frame_bytes(send, &iroh_proto::encode_frame(payload)).await
}

/// One heartbeat roundtrip over the hb channel: send the envelope as a
/// single frame on a fresh bidirectional stream, wait for the flagship's
/// echo, compare bytes. Returns the outcome (not an error) on a mismatch so
/// the caller can report the channel as up-but-wrong.
pub async fn hb_roundtrip(conn: &Connection, env: &HbEnvelope) -> Result<EchoOutcome> {
    Ok(hb_roundtrip_full(conn, env).await?.echo)
}

/// The version window a flagship sent after its echo (VERSION-NEGOT-001):
/// `None` when the peer sent none (pre-negotiation flagship) or sent one
/// this build could not decode — absence and garbage read the same, the
/// beat falls back to "unversioned peer" either way.
pub struct HbRound {
    pub echo: EchoOutcome,
    pub hello: Option<iroh_proto::HbHello>,
}

/// How long the ship waits for the flagship's version frame after the
/// echo landed: the echo already proved the channel, so this only bounds
/// the gap between the two frames — a flagship that neither sends a hello
/// nor closes the stream gets read as unversioned, never as dead.
pub const HB_HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// [`hb_roundtrip`] that also reads the flagship's version window: one
/// echo frame, then (best effort, bounded) the `HbHello` frame a
/// negotiated flagship appends to the same stream.
pub async fn hb_roundtrip_full(conn: &Connection, env: &HbEnvelope) -> Result<HbRound> {
    let payload = serde_json::to_vec(env).context("encode hb envelope")?;
    let (mut send, mut recv) = conn.open_bi().await.context("open hb stream")?;
    write_frame(&mut send, &payload).await?;
    let echoed = read_frame(&mut recv).await.context("read hb echo")?;
    let echo = if echoed == payload {
        EchoOutcome::Matched
    } else {
        EchoOutcome::Mismatch
    };
    // EOF (old flagship finished its send side) and timeout (stalled peer)
    // are both `None`: the echo already proved the beat works, only the
    // negotiation window is missing.
    let hello = tokio::time::timeout(HB_HELLO_TIMEOUT, read_frame(&mut recv))
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|raw| serde_json::from_slice::<iroh_proto::HbHello>(&raw).ok());
    Ok(HbRound { echo, hello })
}

/// One exec roundtrip on the exec channel: send the request frame, read the
/// result. A peer that answers with garbage is an error (the dialer
/// must not report success); a peer that *refused* is a normal result with
/// `exit=126`/`error` set — the channel worked, the policy said no.
pub async fn exec_roundtrip(conn: &Connection, req: &ExecRequest) -> Result<ExecResult> {
    let payload = serde_json::to_vec(req).context("encode exec request")?;
    let (mut send, mut recv) = conn.open_bi().await.context("open exec stream")?;
    write_frame(&mut send, &payload).await?;
    read_result(&mut recv).await
}

/// Read one exec result off a stream: the header frame, then — when it
/// says the streams follow — exactly the chunk frames it announces
/// (IROH-006). Nothing is returned until they reassemble whole: a stream
/// that stops early, or a payload that is not what the header promised,
/// is an error, never a half result.
async fn read_result(recv: &mut RecvStream) -> Result<ExecResult> {
    let raw = read_frame(recv).await.context("read exec result header")?;
    let header: ExecResult = serde_json::from_slice(&raw).context("decode exec result")?;
    let Some(frag) = header.frag.clone() else {
        return Ok(header);
    };
    // The header is the peer's word until the chunks land: size the
    // buffers from a count the declared sizes can need, and refuse totals
    // past what the host cap lets a target send (2 x 64 MiB).
    let total = frag.stdout_len.saturating_add(frag.stderr_len);
    if total > MAX_RESULT_BYTES {
        anyhow::bail!(
            "result header declares {total} bytes, past the {MAX_RESULT_BYTES} a host will send"
        );
    }
    let plausible = total.div_ceil(iroh_proto::MAX_FRAME_LEN as u64);
    if u64::from(frag.chunks) > plausible {
        anyhow::bail!(
            "result header declares {} chunks for {total} bytes",
            frag.chunks
        );
    }
    let mut chunks = Vec::with_capacity(frag.chunks as usize);
    for i in 0..frag.chunks {
        let chunk = read_frame(recv)
            .await
            .with_context(|| format!("read exec result chunk {} of {}", i + 1, frag.chunks))?;
        chunks.push(chunk);
    }
    header
        .reassemble(&chunks)
        .map_err(|e| anyhow::anyhow!("exec result did not reassemble: {e}"))
}

/// Dialer-side ceiling on a reassembled result: twice the hostexec output
/// cap ([`fleetd_core::hostexec::OUTPUT_CAP_BYTES`]) with room to spare, so
/// a header that lies about its sizes never turns into an allocation.
const MAX_RESULT_BYTES: u64 = 256 << 20;

/// How long the dialer waits for the peer's handshake before reporting
/// `unreachable` (no relay: an absent peer is silence, not a refusal).
pub const EXEC_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// The liveness beat's dial bound (IROH-HB-PERIODIC): a heartbeat frame is
/// tiny and the flagship was just reached over HTTP, so a handshake that
/// takes longer than this is a dead port — retry on the next beat.
pub const HB_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Dialer side in one call: build an endpoint, connect on the exec ALPN
/// within [`EXEC_DIAL_TIMEOUT`], one roundtrip, done. The endpoint is kept
/// alive until the stream finishes — a `Connection` does not outlive the
/// `Endpoint` that opened it, and dropping the endpoint first kills the
/// stream mid-read with "endpoint driver future was dropped" (observed
/// live: dial in one block_on, roundtrip in the next).
pub fn exec_remote(
    secret: &SecretKey,
    id: EndpointId,
    hint: Option<SocketAddr>,
    req: &ExecRequest,
) -> Result<ExecResult> {
    exec_remote_within(secret, id, hint, req, EXEC_DIAL_TIMEOUT)
}

/// [`exec_remote`] with an explicit dial bound (tests use a short one).
pub fn exec_remote_within(
    secret: &SecretKey,
    id: EndpointId,
    hint: Option<SocketAddr>,
    req: &ExecRequest,
    dial_timeout: Duration,
) -> Result<ExecResult> {
    // The target cuts the command at req.timeout(); the result then has
    // to land too. Chunks can stall like any read (IROH-006 made the
    // result many frames long), so the whole roundtrip is bounded.
    exec_remote_bounded(
        secret,
        id,
        hint,
        req,
        dial_timeout,
        req.timeout() + EXEC_TRANSFER_MARGIN,
    )
}

/// Slack on top of the request's own deadline for the result frames to
/// arrive: covers a 128 MiB result on a slow link, not a peer that died.
const EXEC_TRANSFER_MARGIN: Duration = Duration::from_secs(60);

/// [`exec_remote_within`] with an explicit roundtrip bound as well.
pub fn exec_remote_bounded(
    secret: &SecretKey,
    id: EndpointId,
    hint: Option<SocketAddr>,
    req: &ExecRequest,
    dial_timeout: Duration,
    roundtrip_budget: Duration,
) -> Result<ExecResult> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let ep = build_endpoint(secret).await?;
        let conn = tokio::time::timeout(
            dial_timeout,
            ep.connect(dial_addr(id, hint), iroh_proto::ALPN_EXEC),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "dial timed out after {}ms (no --addr hint, relay disabled)",
                dial_timeout.as_millis()
            )
        })?
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        tokio::time::timeout(roundtrip_budget, exec_roundtrip(&conn, req))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "exec timed out: no whole result within {}ms (deadline {}ms)",
                    roundtrip_budget.as_millis(),
                    req.timeout().as_millis()
                )
            })?
    })
}

/// Executes one exec request on this machine. Synchronous and blocking (up
/// to the request's deadline); the accept face runs it on a blocking thread
/// so other streams on the same runtime keep moving.
pub type ExecHandler = dyn Fn(EndpointId, ExecRequest) -> ExecResult + Send + Sync;

/// Opens the ledger for the exec policy (gate lookup, audit row). Shared so
/// the handler and the local path can be handed the same opener.
pub type LedgerOpener = Arc<dyn Fn() -> Result<Db> + Send + Sync>;

/// Op name used for the audit row: events `kind = "op.host.iroh_exec"`.
pub const EXEC_OP: &str = "iroh_exec";

/// The name this ship answers to: `FLEETD_SELF_HOST`, else the configured
/// self host (SEAT-HOST-SPLIT-001: a configured ship claims its fleet.toml
/// name, never the raw "local" sentinel), else the placeholder `local` for
/// a ship with no config at all.
pub fn self_host() -> String {
    crate::loadwatch::configured_self_name().unwrap_or_else(|| "local".into())
}

/// `(host, EndpointId)` pins declared by `FLEETD_IROH_TRUST`, the trust
/// source for ships without a fleet.toml (work-runner runs the pair in its
/// unit's `Environment=`). Shape: `host=<id>,host2=<id2>`; whitespace is
/// ignored, entries without a parsable id are skipped with a note (a typo
/// must not take the serve down, and must not be silent either).
pub fn pins_from_env() -> Vec<(String, EndpointId)> {
    parse_pins(&std::env::var("FLEETD_IROH_TRUST").unwrap_or_default())
}

/// `(host, EndpointId)` pins from fleet.toml: `[[hosts]]` entries carrying
/// an optional `iroh_id`. Configured hosts without one pin nothing.
pub fn config_pins(cfg: &fleetd_core::config::FleetConfig) -> Vec<(String, EndpointId)> {
    cfg.hosts
        .iter()
        .filter_map(|h| {
            let id = h.iroh_id.as_deref()?.trim();
            if id.is_empty() {
                return None;
            }
            match id.parse::<EndpointId>() {
                Ok(id) => Some((h.name.clone(), id)),
                Err(_) => {
                    eprintln!("fleetd iroh: host {} has a malformed iroh_id, skipped", h.name);
                    None
                }
            }
        })
        .collect()
}

/// Parse the `host=<id>,…` pin list (the env shape; shared by tests).
fn parse_pins(spec: &str) -> Vec<(String, EndpointId)> {
    spec.split(',')
        .filter_map(|entry| {
            let (host, id) = entry.split_once('=')?;
            let host = host.trim();
            let id = id.trim();
            if host.is_empty() || id.is_empty() {
                return None;
            }
            match id.parse::<EndpointId>() {
                Ok(id) => Some((host.to_string(), id)),
                Err(_) => {
                    eprintln!("fleetd iroh: FLEETD_IROH_TRUST entry {entry:?} has a malformed id, skipped");
                    None
                }
            }
        })
        .collect()
}

/// Write pins into the ledger (idempotent; a re-pin under a name replaces
/// the id). Called at serve start from config + env, and by
/// `fleetd iroh trust`. Returns the number of names pinned.
pub fn apply_pins(c: &Db, pins: &[(String, EndpointId)]) -> Result<usize> {
    let now = store::loadsample::now_secs();
    for (host, id) in pins {
        store::iroh::endpoint_pin(c, host, &id.to_string(), now)?;
    }
    Ok(pins.len())
}

/// The accept side's exec policy:
///
/// 1. Known-peer gate — the EndpointId must be *pinned* for some fleet
///    host (`iroh_endpoints.pinned`, IROH-007). A heartbeat admits nobody;
///    only an operator act (config `iroh_id`, `FLEETD_IROH_TRUST`,
///    `fleetd iroh trust`) does. Strangers get [`EXEC_EXIT_REFUSED`],
///    nothing runs. Identity here is TLS-verified by the handshake, not
///    claimed.
/// 2. Run locally through the HOSTRUN local face (`sh -c`, own process
///    group, deadline kill), honoring `workdir`.
/// 3. Audit: events row + oplog file with the source peer in the output
///    header. Refusals are audited too — "who asked and was told no" is
///    exactly what an operator wants to see after an incident.
///
/// `open_ledger` is called per request (gate lookup, then audit) so no
/// connection is held across the run; tests pass a temp-ledger opener.
pub fn default_exec_handler_with(open_ledger: LedgerOpener) -> Arc<ExecHandler> {
    Arc::new(move |remote: EndpointId, req: ExecRequest| {
        let peer = remote.to_string();
        let c = match (open_ledger.as_ref())() {
            Ok(c) => c,
            Err(e) => return ExecResult::refused(format!("ledger unavailable: {e:#}")),
        };
        let pinned = store::iroh::endpoint_pinned(&c, &peer).unwrap_or(false);
        if !pinned {
            let msg = "unknown peer: endpoint id not pinned by any fleet host";
            audit(
                &c,
                &peer,
                &req.cmd,
                msg,
                iroh_proto::EXEC_EXIT_REFUSED as i64,
                0,
            );
            return ExecResult::refused(msg);
        }
        exec_local_with(&req, &peer, &open_ledger)
    })
}

/// [`default_exec_handler_with`] against the default ledger path.
pub fn default_exec_handler() -> Arc<ExecHandler> {
    default_exec_handler_with(std::sync::Arc::new(store::ledger::open))
}

/// The local path of `fleetd iroh exec --local` (route::resolve → Local):
/// run on this machine through the same run + audit faces, without the
/// peer gate — the caller is the operator at the keyboard, not a remote
/// endpoint. `peer` names the audit subject ("local", or the EndpointId
/// the remote handler already vetted).
pub fn exec_local_with(req: &ExecRequest, peer: &str, open_ledger: &LedgerOpener) -> ExecResult {
    let c = match (open_ledger.as_ref())() {
        Ok(c) => c,
        Err(e) => return ExecResult::refused(format!("ledger unavailable: {e:#}")),
    };
    let res = match fleetd_core::hostexec::run_dur_in(
        &fleetd_core::hostexec::local_host(),
        &req.cmd,
        req.timeout(),
        req.workdir.as_deref(),
    ) {
        Ok(out) => ExecResult::from_outcome(&out),
        Err(e) => {
            let mut r = ExecResult::refused(format!("spawn failed: {e:#}"));
            r.exit = 1;
            r
        }
    };
    audit(
        &c,
        peer,
        &req.cmd,
        &describe(&res),
        res.exit as i64,
        res.elapsed_ms as i64,
    );
    res
}

/// [`exec_local_with`] against the default ledger path, audited as `local`.
pub fn exec_local(req: &ExecRequest) -> ExecResult {
    let opener: LedgerOpener = std::sync::Arc::new(store::ledger::open);
    exec_local_with(req, "local", &opener)
}

/// Audit text keeps at most this much of each stream (IROH-006): the oplog
/// is for reading an incident, and a 10 MB log line helps nobody — the
/// caller holds the whole output, the audit holds the head and the sizes.
const AUDIT_TEXT_CAP: usize = 1024 * 1024;

/// Text the audit file keeps for one exec: the result fields, the stream
/// sizes, and both streams cut at [`AUDIT_TEXT_CAP`] with a marker.
fn describe(res: &ExecResult) -> String {
    format!(
        "exit={} elapsed_ms={} truncated={} error={:?} stdout_bytes={} stderr_bytes={}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        res.exit,
        res.elapsed_ms,
        res.truncated,
        res.error,
        res.stdout_bytes().len(),
        res.stderr_bytes().len(),
        audit_text(&res.stdout()),
        audit_text(&res.stderr())
    )
}

fn audit_text(s: &str) -> String {
    if s.len() <= AUDIT_TEXT_CAP {
        return s.to_string();
    }
    let mut end = AUDIT_TEXT_CAP;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}…\n[fleetd: audit text cut at {end} bytes; {} more bytes not recorded]",
        &s[..end],
        s.len() - end
    )
}

/// One audit row: events `kind=op.host.iroh_exec` + full text in the oplog
/// dir (store::oplog). Capture failure is a warning on stderr, never a
/// reason to fail or undo the exec.
fn audit(c: &Db, peer: &str, cmd: &str, output: &str, exit: i64, ms: i64) {
    let cmd = format!("[peer {peer}] {cmd}");
    if let Err(e) = store::oplog::record(c, "local", EXEC_OP, &cmd, output, exit, ms) {
        eprintln!("iroh exec: audit row failed: {e:#}");
    }
}

/// Flagship accept loop: for every incoming connection, dispatch by ALPN —
/// `fleetd/hb/1` echoes and ingests heartbeats, `fleetd/exec/1` runs
/// requests through `on_exec` — until the peer hangs up. Stream-level
/// errors are logged and skipped; a bad frame from one peer must not take
/// the accept loop down.
///
/// Returns when the endpoint closes (`Endpoint::close`), so callers control
/// shutdown; this function never kills the process from a library thread.
pub async fn accept_loop_with(
    ep: Endpoint,
    on_hb: Arc<dyn Fn(HbEnvelope, EndpointId) + Send + Sync>,
    on_exec: Arc<ExecHandler>,
) {
    accept_loop_full(ep, on_hb, on_exec, None).await
}

/// [`accept_loop_with`] plus the gateway forward face (GATEWAY-FORWARD-001):
/// with `gateway` set, `fleetd/gateway/1` connections are handed to
/// [`crate::gateway::serve_gateway_conn`] (one bidirectional stream per
/// forwarded TCP connection, raw bytes, concurrency-gated); without it
/// every gateway connection is closed at once — nothing is forwarded.
pub async fn accept_loop_full(
    ep: Endpoint,
    on_hb: Arc<dyn Fn(HbEnvelope, EndpointId) + Send + Sync>,
    on_exec: Arc<ExecHandler>,
    gateway: Option<Arc<crate::gateway::GatewayAccept>>,
) {
    loop {
        let Some(incoming) = ep.accept().await else {
            // Endpoint closed (serve shutting down or test teardown).
            eprintln!("iroh: endpoint closed, accept loop exiting");
            return;
        };
        let Ok(accepting) = incoming.accept() else {
            continue;
        };
        let on_hb = Arc::clone(&on_hb);
        let on_exec = Arc::clone(&on_exec);
        let gateway = gateway.clone();
        // One task per connection keeps a slow peer from stalling others.
        let _ = tokio::spawn(async move {
            let conn = match accepting.await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("iroh: handshake failed: {e}");
                    return;
                }
            };
            let remote = conn.remote_id();
            if conn.alpn() == iroh_proto::ALPN_EXEC {
                handle_exec_conn(&conn, remote, &on_exec).await;
            } else if conn.alpn() == iroh_proto::ALPN_GATEWAY {
                match gateway {
                    Some(gw) => crate::gateway::serve_gateway_conn(conn, remote, gw).await,
                    None => {
                        eprintln!("iroh gateway: {remote} dialed the gateway ALPN, face not enabled; closed");
                        conn.close(0u32.into(), b"gateway face not enabled");
                    }
                }
            } else {
                handle_hb_conn(&conn, remote, on_hb.as_ref()).await;
            }
        });
    }
}

/// Serve one hb connection: echo frames back, answer with this build's
/// version window (`HbHello`, VERSION-NEGOT-001), hand envelopes to
/// `on_hb`, stop at the first unrecoverable stream error.
async fn handle_hb_conn(
    conn: &Connection,
    remote: EndpointId,
    on_hb: &(dyn Fn(HbEnvelope, EndpointId) + Send + Sync),
) {
    loop {
        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            break; // peer closed the connection: done, not an error
        };
        let payload = match read_frame(&mut recv).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("iroh: {remote} bad hb frame: {e:#}, dropping stream");
                continue;
            }
        };
        // Echo first (byte-exact), then this build's version window in the
        // same write (VERSION-NEGOT-001): one send, one finish — the wire
        // the PoC proved stays identical, the hello is one extra frame
        // after it. A pre-negotiation dialer never reads that far and is
        // untouched; an old flagship sends no hello and the new dialer's
        // bounded read turns absence into `None`.
        let mut out = iroh_proto::encode_frame(&payload);
        if let Ok(hello) = serde_json::to_vec(&iroh_proto::HbHello {
            protocol: iroh_proto::PROTOCOL,
            min_protocol: iroh_proto::MIN_PROTOCOL,
        }) {
            out.extend_from_slice(&iroh_proto::encode_frame(&hello));
        }
        if write_frame_bytes(&mut send, &out).await.is_err() {
            continue;
        }
        // Then ingest: same ledger path as the HTTP fallback body.
        match serde_json::from_slice::<HbEnvelope>(&payload) {
            Ok(env) => on_hb(env, remote),
            Err(e) => eprintln!("iroh: hb envelope from {remote} not parseable: {e}"),
        }
    }
}

/// Serve one exec connection: one request frame per stream, each answered
/// with a result frame. A request that does not parse still gets a refusal
/// frame so the dialer sees an explicit answer instead of a dead stream.
async fn handle_exec_conn(conn: &Connection, remote: EndpointId, on_exec: &Arc<ExecHandler>) {
    loop {
        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            break; // peer closed the connection: done, not an error
        };
        let req: std::result::Result<ExecRequest, String> = match read_frame(&mut recv).await {
            Ok(payload) => {
                serde_json::from_slice::<ExecRequest>(&payload).map_err(|e| e.to_string())
            }
            Err(e) => Err(format!("{e:#}")),
        };
        let frames = match req {
            Ok(req) => {
                let h = Arc::clone(on_exec);
                // The handler blocks for up to the deadline and the frame
                // build may gzip megabytes: keep both off the runtime
                // thread the accept loop lives on.
                tokio::task::spawn_blocking(move || h(remote, req).to_frames())
                    .await
                    .unwrap_or_else(|e| {
                        ExecResult::refused(format!("exec worker failed: {e}")).to_frames()
                    })
            }
            Err(e) => {
                eprintln!("iroh exec: {remote} sent an unusable request: {e:#}");
                ExecResult::refused(format!("bad request: {e}")).to_frames()
            }
        };
        // Header first, then the chunk frames of a large result (IROH-006):
        // a dialer that reassembles gets every byte, one too old to reads
        // the header and sees a flagged cut — never a frame to drop.
        let mut landed = true;
        for frame in &frames {
            // No finish between frames: the stream ends once, after the
            // last chunk (write_frame_bytes would finish after the header).
            if send.write_all(frame).await.is_err() {
                landed = false;
                break;
            }
        }
        if landed {
            landed = send.finish().is_ok();
        }
        if !landed {
            eprintln!("iroh exec: {remote} went away before the result landed");
            break;
        }
    }
}

/// Handle to a running [`spawn_accept_face`]: the endpoint once bound (for
/// `id()`/`bound_sockets()`/`close()`), and the thread to join at shutdown.
pub struct AcceptFaceHandle {
    /// Delivered after the endpoint bound. Failed bind delivers an error.
    /// The supervisor re-publishes here after every rebuild, so a second
    /// `recv` can return a fresh endpoint with a new UDP port.
    pub endpoint: std::sync::mpsc::Receiver<Result<Endpoint>>,
    /// The accept thread; finishes after `request_close` + `Endpoint::close`
    /// on the endpoint. A bare close WITHOUT `request_close` does not end it:
    /// the supervisor treats that as face death and rebuilds.
    pub join: std::thread::JoinHandle<()>,
    /// Set by [`AcceptFaceHandle::request_close`]; the only way the
    /// supervisor lets the thread finish.
    ordered_close: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl AcceptFaceHandle {
    /// Mark the face as intentionally shutting down so the supervisor does
    /// not rebuild: call this BEFORE `Endpoint::close` (the close itself is
    /// what makes the accept loop return). Serve never calls it — it drops
    /// the handle and lets the thread live with the process, so in serve any
    /// loop return is face death and must heal. Tests use it to tear the
    /// face down without triggering a rebuild.
    pub fn request_close(&self) {
        self.ordered_close
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Backoff between supervisor rebuild attempts: 2s, 4s, 6s ... capped at
/// 30s — a one-off death recovers within seconds, a persistently failing
/// bind cannot spin.
fn rebuild_backoff(rebuilds: u32) -> std::time::Duration {
    std::time::Duration::from_secs(2 * rebuilds.min(15) as u64)
}

/// Bridge the async accept face into the sync serve process: a dedicated OS
/// thread with its own current-thread tokio runtime that BUILDS the endpoint
/// and then drives the accept loop — both inside the same `block_on`, so the
/// endpoint's internal actor tasks are actually polled. (An endpoint built
/// on a runtime nobody is driving is a corpse: the socket stays bound but
/// no actor ever reads it — learned the hard way, see the loopback test.)
///
/// Serve keeps its sync HTTP world; the two faces share nothing but the
/// ledger. `on_exec` is the exec policy for `fleetd/exec/1` connections —
/// serve passes [`default_exec_handler`]; callers that only want the hb
/// channel keep [`spawn_accept_face`], which refuses every exec.
pub fn spawn_accept_face_with(
    secret: SecretKey,
    on_hb: Arc<dyn Fn(HbEnvelope, EndpointId) + Send + Sync>,
    on_exec: Arc<ExecHandler>,
) -> AcceptFaceHandle {
    spawn_accept_face_full(secret, on_hb, on_exec, None)
}

/// [`spawn_accept_face_with`] plus the gateway forward face
/// (GATEWAY-FORWARD-001): `gateway` carries the upstream address, the
/// concurrency gate and the peer policy for `fleetd/gateway/1` connections.
/// Serve is the only caller that passes it.
pub fn spawn_accept_face_full(
    secret: SecretKey,
    on_hb: Arc<dyn Fn(HbEnvelope, EndpointId) + Send + Sync>,
    on_exec: Arc<ExecHandler>,
    gateway: Option<Arc<crate::gateway::GatewayAccept>>,
) -> AcceptFaceHandle {
    let (tx, rx) = std::sync::mpsc::channel();
    let ordered_close = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ordered = std::sync::Arc::clone(&ordered_close);
    let join = std::thread::Builder::new()
        .name("iroh-accept".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(anyhow::anyhow!("runtime build failed: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                // Face supervisor (IROH-FACE-HEAL, 2026-12-05): the accept
                // loop returns whenever `ep.accept()` yields None, and the
                // 16:59:15 incident proved that can happen with nobody
                // having called `close` — the face died and stayed dead,
                // every ship's heartbeat froze for 25 minutes until a manual
                // restart. So the loop below REBUILDS the endpoint from the
                // same secret (same EndpointId, pins intact; the UDP port is
                // random and is re-published for the discovery face) instead
                // of letting the thread die. Only `request_close` makes an
                // exit final — that is the ordered-shutdown/test path.
                let mut rebuilds: u32 = 0;
                loop {
                    let ep = match build_endpoint(&secret).await {
                        Ok(ep) => ep,
                        Err(e) if rebuilds == 0 => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                        Err(e) => {
                            eprintln!("iroh: face rebuild failed ({e}); retrying");
                            tokio::time::sleep(rebuild_backoff(rebuilds)).await;
                            continue;
                        }
                    };
                    // Published for the discovery face before the first
                    // accept: a ship asking /v1/iroh must get the live id
                    // and port — after every rebuild too, since the port
                    // changes with the new bind.
                    set_bound_endpoint(ep.id(), ep.bound_sockets());
                    let _ = tx.send(Ok(ep.clone()));
                    accept_loop_full(ep, on_hb.clone(), on_exec.clone(), gateway.clone()).await;
                    if ordered.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    rebuilds += 1;
                    eprintln!(
                        "iroh: accept loop exited with nobody closing the endpoint; \
                         rebuilding the face (rebuild #{rebuilds})"
                    );
                    tokio::time::sleep(rebuild_backoff(rebuilds)).await;
                }
            });
            // Reached only through `request_close` + `Endpoint::close`.
        })
        .expect("spawn iroh-accept thread");
    AcceptFaceHandle {
        endpoint: rx,
        join,
        ordered_close,
    }
}

/// [`spawn_accept_face_with`] with exec disabled: every `fleetd/exec/1`
/// connection is answered with a refusal, nothing runs.
pub fn spawn_accept_face(
    secret: SecretKey,
    on_hb: Arc<dyn Fn(HbEnvelope, EndpointId) + Send + Sync>,
) -> AcceptFaceHandle {
    spawn_accept_face_with(
        secret,
        on_hb,
        Arc::new(|_, _| ExecResult::refused("exec face not enabled")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp_key(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-iroh-face-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("iroh_secret.key")
    }

    #[test]
    fn secret_creates_then_reloads_stable_identity() {
        let path = tmp_key("stable");
        let first = load_or_create_secret(&path).unwrap();
        let second = load_or_create_secret(&path).unwrap();
        // Same file = same identity: the EndpointId must not drift.
        assert_eq!(first.public().to_string(), second.public().to_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "secret file must be owner-only");
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn wrong_size_secret_is_refused_not_regenerated() {
        let dir = std::env::temp_dir().join("fleetd-iroh-face-test-badsize");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("iroh_secret.key");
        std::fs::write(&path, vec![0u8; 16]).unwrap();
        let err = load_or_create_secret(&path).unwrap_err().to_string();
        assert!(err.contains("wrong size"), "got: {err}");
        // The bad file is left in place (no silent identity swap).
        assert_eq!(std::fs::read(&path).unwrap().len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dial_addr_carries_the_hint() {
        let id = SecretKey::generate().public();
        let bare = dial_addr_with_relay(id, &[], None);
        assert!(bare.addrs.is_empty());
        let hint: SocketAddr = "10.0.0.5:4242".parse().unwrap();
        let with = dial_addr_with_relay(id, &[hint], None);
        assert_eq!(with.addrs.len(), 1);
        assert_eq!(with.id, id);
        // Several hints (a hostname with several addresses) all ride along.
        let second: SocketAddr = "[fd00::5]:4242".parse().unwrap();
        let many = dial_addr_with_relay(id, &[hint, second], None);
        assert_eq!(many.id, id);
        assert_eq!(many.addrs.len(), 2);
    }

    #[test]
    fn configured_relay_uses_only_the_fleet_url_and_supplies_a_relay_only_hint() {
        let relay = parse_relay_url("https://relay.example.invalid").unwrap();
        let RelayMode::Custom(map) = relay_mode(Some(relay.clone())) else {
            panic!("expected a custom relay map");
        };
        assert_eq!(map.len(), 1);
        assert!(map.contains(&relay));
        assert_eq!(relay_mode(None), RelayMode::Disabled);

        let id = SecretKey::generate().public();
        let target = dial_addr_with_relay(id, &[], Some(relay.clone()));
        assert_eq!(target.id, id);
        assert_eq!(target.addrs.into_iter().collect::<Vec<_>>(), [TransportAddr::Relay(relay)]);
        for invalid in ["http://relay.example.invalid", "https://name:password@relay.example.invalid", "https://relay.example.invalid/?token=secret"] {
            assert!(parse_relay_url(invalid).is_err());
        }
    }

    /// The full echo roundtrip over loopback, through the same
    /// [`spawn_accept_face`] shape serve uses: server endpoint built and
    /// driven on its own thread, client dialed from another. Dial by
    /// EndpointId + direct hint, hb frame out, echo back, byte-exact. This
    /// is the machine-local half of the flagship<->runner acceptance (the
    /// cross-machine half is evidenced live).
    #[test]
    fn hb_echo_roundtrip_over_loopback() {
        let server_key = load_or_create_secret(&tmp_key("echo-server")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("echo-client")).unwrap();
        let server_id = server_key.public();
        let client_id = client_key.public();

        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        let on_hb = Arc::new(move |env: HbEnvelope, remote: EndpointId| {
            let _ = tx.send((env.host, remote.to_string()));
        });

        let face = spawn_accept_face(server_key, on_hb);
        let server_ep = face
            .endpoint
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("face thread alive")
            .expect("server endpoint binds");
        // The hint must be the actual bound socket, not a net-report
        // discovery guess — discovery needs external probes and is
        // empty/nondeterministic with no relay.
        let hint = server_ep
            .bound_sockets()
            .iter()
            .find(|sa| sa.is_ipv4())
            .copied()
            .expect("ipv4 bound socket");

        let client_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = client_rt.block_on(async {
            let ep = build_endpoint(&client_key).await.unwrap();
            let conn = ep
                .connect(dial_addr(server_id, Some(hint)), iroh_proto::ALPN_HB)
                .await
                .unwrap();
            let env = HbEnvelope {
                host: "work-runner".into(),
                event: fleetd_core::verdict::SeatEvent {
                    seat: "fleetd".into(),
                    head: None,
                    open: Some(2),
                    blocked: None,
                    dirty: None,
                    kind: "heartbeat".into(),
                    attempt: None,
                },
                liveness: false,
                protocol: 0,
                min_protocol: 0,
            };
            hb_roundtrip_full(&conn, &env).await.unwrap()
        });

        // Echo byte-exact, and the flagship's version window arrived in the
        // same stream (VERSION-NEGOT-001): this build's own protocol pair.
        assert_eq!(outcome.echo, EchoOutcome::Matched);
        assert_eq!(
            outcome.hello,
            Some(iroh_proto::HbHello {
                protocol: iroh_proto::PROTOCOL,
                min_protocol: iroh_proto::MIN_PROTOCOL,
            })
        );
        // The accept side saw the envelope and the true (TLS-verified) id.
        let (host, remote) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("accept side observed the heartbeat");
        assert_eq!(host, "work-runner");
        assert_eq!(remote, client_id.to_string());

        client_rt.shutdown_background();
        // Graceful stop: request_close first (or the supervisor would treat
        // the close as face death and rebuild), then close() makes accept()
        // yield None, the loop returns, and the thread join completes.
        face.request_close();
        let closer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        closer.block_on(async move { server_ep.close().await });
        let _ = face.join.join();
        let _ = std::fs::remove_dir_all(tmp_key("echo-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("echo-client").parent().unwrap());
    }

    #[test]
    fn accept_face_supervisor_rebuilds_after_unexpected_exit() {
        // IROH-FACE-HEAL (2026-12-05): the 16:59:15 incident — the accept
        // loop returned with nobody having called close, the thread died,
        // and every ship's heartbeat froze until a manual restart. The
        // supervisor must rebuild from the same secret (same EndpointId,
        // pins intact), re-publish the new random port for the discovery
        // face, and still honor a later ordered teardown.
        let server_key = load_or_create_secret(&tmp_key("heal-server")).unwrap();
        let face = spawn_accept_face(server_key, Arc::new(|_, _| {}));
        let first = face
            .endpoint
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("face thread alive")
            .expect("first endpoint binds");
        let first_id = first.id();
        let first_sockets = first.bound_sockets();

        // Un-ordered close: accept() yields None, the loop returns — the
        // supervisor must rebuild, NOT let the thread finish.
        let closer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        closer.block_on(async move { first.close().await });

        let second = face
            .endpoint
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("supervisor thread alive after unexpected exit")
            .expect("supervisor publishes the rebuilt endpoint");
        assert_eq!(
            second.id(),
            first_id,
            "same secret = same EndpointId, pins stay valid"
        );
        let (published_id, published_sockets) =
            bound_endpoint().expect("discovery data published after rebuild");
        assert_eq!(published_id, first_id);
        assert_eq!(
            published_sockets, second.bound_sockets(),
            "discovery carries the rebuilt bind, not a stale port (first was {first_sockets:?})"
        );

        // Ordered teardown still ends the thread.
        face.request_close();
        closer.block_on(async move { second.close().await });
        let _ = face.join.join();
        let _ = std::fs::remove_dir_all(tmp_key("heal-server").parent().unwrap());
    }

    // --- exec channel (IROH-002) ---

    /// A temp ledger for the exec policy tests. `FLEETD_OPLOG_DIR` is
    /// pointed at a temp dir as store::oplog demands: the audit rows get
    /// ids from a fresh db (1, 2, ...) and would otherwise overwrite the
    /// real oplog files of the same name.
    fn tmp_ledger(tag: &str) -> (PathBuf, LedgerOpener) {
        let dir = std::env::temp_dir().join(format!("fleetd-iroh-exec-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FLEETD_OPLOG_DIR", dir.join("oplog"));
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

    fn register(opener: &LedgerOpener, id: EndpointId) {
        let c = opener().unwrap();
        store::iroh::endpoint_pin(&c, "work-runner", &id.to_string(), 1).unwrap();
    }

    /// (exit, audit subject) per exec audit row, oldest first.
    fn audit_rows(opener: &LedgerOpener) -> Vec<(i64, String)> {
        let c = opener().unwrap();
        let mut st = c
            .prepare(
                "SELECT json_extract(note, '$.exit'), json_extract(note, '$.host')
                 FROM events WHERE kind = 'op.host.iroh_exec' ORDER BY id",
            )
            .unwrap();
        st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    fn exec_count(opener: &LedgerOpener) -> i64 {
        let c = opener().unwrap();
        c.query_row(
            "SELECT count(*) FROM events WHERE kind = 'op.host.iroh_exec'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Server face + client dial through the same shapes the CLI uses:
    /// endpoint built and driven on its own thread, client connects on the
    /// exec ALPN with the bound-socket hint, one request in, one result out.
    async fn server_hint(face: &AcceptFaceHandle) -> (Endpoint, std::net::SocketAddr) {
        let ep = face
            .endpoint
            .recv_timeout(Duration::from_secs(10))
            .expect("face thread alive")
            .expect("server endpoint binds");
        let hint = ep
            .bound_sockets()
            .iter()
            .find(|sa| sa.is_ipv4())
            .copied()
            .expect("ipv4 bound socket");
        (ep, hint)
    }

    fn shutdown(face: AcceptFaceHandle, server_ep: Endpoint) {
        face.request_close();
        let closer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        closer.block_on(async move { server_ep.close().await });
        let _ = face.join.join();
    }

    #[test]
    fn exec_roundtrip_over_loopback() {
        let (dir, opener) = tmp_ledger("roundtrip");
        let server_key = load_or_create_secret(&tmp_key("exec-server")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("exec-client")).unwrap();
        let client_id = client_key.public();
        register(&opener, client_id);

        let face = spawn_accept_face_with(
            server_key,
            Arc::new(|_, _| {}),
            default_exec_handler_with(opener.clone()),
        );
        let client_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (res, server_ep) = client_rt.block_on(async {
            let (server_ep, hint) = server_hint(&face).await;
            let ep = build_endpoint(&client_key).await.unwrap();
            let conn = ep
                .connect(dial_addr(server_ep.id(), Some(hint)), iroh_proto::ALPN_EXEC)
                .await
                .unwrap();
            let req = ExecRequest {
                cmd: "echo hello-iroh".into(),
                timeout_ms: None,
                workdir: None,
            };
            (exec_roundtrip(&conn, &req).await.unwrap(), server_ep)
        });
        shutdown(face, server_ep);
        client_rt.shutdown_background();

        assert_eq!(res.exit, 0, "{:?}", res.error);
        // hostexec's clean_text trims the trailing newline, as for `host run`.
        assert_eq!(res.stdout(), "hello-iroh");
        assert!(!res.truncated);
        // Audit: one row, the vetted peer as the subject.
        let rows = audit_rows(&opener);
        assert_eq!(rows, vec![(0, "local".to_string())]);
        let c = opener().unwrap();
        let cmd: String = c
            .query_row(
                "SELECT json_extract(note, '$.cmd') FROM events WHERE kind = 'op.host.iroh_exec'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            cmd.starts_with(&format!("[peer {client_id}] echo hello-iroh")),
            "{cmd}"
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(tmp_key("exec-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("exec-client").parent().unwrap());
    }

    /// Bytes that do not compress: the high bits of an LCG step.
    fn incompressible(len: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (x >> 33) as u8
            })
            .collect()
    }

    /// Past the frame cap in both encodings: 3 MiB that gzip cannot shrink
    /// (identity chunks) and 300 KiB of text (gzip chunks), through the
    /// dialer's [`exec_roundtrip`] exactly as the CLI reads it. The old
    /// single-frame path cut this at 256 KiB of JSON.
    #[test]
    fn exec_roundtrip_carries_streams_past_the_frame_cap_whole() {
        let (dir, opener) = tmp_ledger("megabytes");
        let server_key = load_or_create_secret(&tmp_key("exec-server-mb")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("exec-client-mb")).unwrap();
        register(&opener, client_key.public());

        let big = incompressible(3 * 1024 * 1024);
        let text: Vec<u8> = "log line that compresses nicely\n"
            .repeat(10_000)
            .into_bytes();
        let (so, se) = (big.clone(), text.clone());
        let handler: Arc<ExecHandler> = Arc::new(move |_, _| {
            let mut out =
                fleetd_core::hostexec::RunOutcome::from_raw(Some(0), so.clone(), se.clone());
            out.duration_ms = 1;
            ExecResult::from_outcome(&out)
        });
        let face = spawn_accept_face_with(server_key, Arc::new(|_, _| {}), handler);
        let client_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (res, server_ep) = client_rt.block_on(async {
            let (server_ep, hint) = server_hint(&face).await;
            let ep = build_endpoint(&client_key).await.unwrap();
            let conn = ep
                .connect(dial_addr(server_ep.id(), Some(hint)), iroh_proto::ALPN_EXEC)
                .await
                .unwrap();
            let req = ExecRequest {
                cmd: "cat big.log".into(),
                timeout_ms: None,
                workdir: None,
            };
            (exec_roundtrip(&conn, &req).await.unwrap(), server_ep)
        });
        shutdown(face, server_ep);
        client_rt.shutdown_background();

        assert_eq!(res.exit, 0, "{:?}", res.error);
        assert!(!res.truncated, "a whole result must not be flagged cut");
        assert!(res.frag.is_none(), "the dialer must fold the chunks back");
        assert_eq!(res.stdout_bytes(), big);
        assert_eq!(res.stderr_bytes(), text);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(tmp_key("exec-server-mb").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("exec-client-mb").parent().unwrap());
    }

    /// The real run face, no mocks: 405 KB of base64 (one clean_text trim,
    /// nothing dropped) and bytes that are not UTF-8, kept as bytes beside
    /// the text (IROH-006).
    #[test]
    fn exec_local_keeps_big_and_non_utf8_output_whole() {
        let (dir, opener) = tmp_ledger("local-big");
        let req = ExecRequest {
            cmd: "head -c 300000 /dev/urandom | base64".into(),
            timeout_ms: Some(60_000),
            workdir: None,
        };
        let res = exec_local_with(&req, "local", &opener);
        assert_eq!(res.exit, 0, "{:?}", res.error);
        assert!(!res.truncated);
        let raw = res.stdout_bytes();
        // Base64 of exactly 300000 bytes: 400000 chars in 76-column lines.
        assert_eq!(raw.len(), 405_264, "{} bytes", raw.len());
        let text = res.stdout();
        assert_eq!(text.len() + 1, raw.len(), "only the trailing newline goes");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5264);
        assert!(lines[..5263].iter().all(|l| l.len() == 76));
        assert_eq!(lines[5263].len(), 12);
        assert!(
            text.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'\n')
        );

        let req = ExecRequest {
            cmd: "printf 'a\\377\\376\\000b'".into(),
            timeout_ms: Some(10_000),
            workdir: None,
        };
        let res = exec_local_with(&req, "local", &opener);
        assert_eq!(res.exit, 0, "{:?}", res.error);
        assert_eq!(res.stdout_bytes(), b"a\xff\xfe\x00b");
        // The text keeps the replacement char and the NUL; the bytes are exact.
        assert_eq!(res.stdout(), "a\u{fffd}\u{fffd}\u{0}b");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The dialer exactly as the CLI/MCP tool call it ([`exec_remote`]):
    /// endpoint built, dialed, roundtrip, dropped — in that order. A split
    /// "dial in one block_on, read in the next" dropped the endpoint first
    /// and the stream died mid-read (caught live on work-runner, not by
    /// the loopback test that kept the endpoint in scope).
    #[test]
    fn exec_remote_keeps_the_endpoint_alive_through_the_stream() {
        let (dir, opener) = tmp_ledger("dialer");
        let server_key = load_or_create_secret(&tmp_key("dial-server")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("dial-client")).unwrap();
        register(&opener, client_key.public());
        let face = spawn_accept_face_with(
            server_key,
            Arc::new(|_, _| {}),
            default_exec_handler_with(opener.clone()),
        );
        let server_ep = face
            .endpoint
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let hint = server_ep
            .bound_sockets()
            .iter()
            .find(|sa| sa.is_ipv4())
            .copied()
            .unwrap();
        let req = ExecRequest {
            cmd: "echo via-exec-remote".into(),
            timeout_ms: None,
            workdir: None,
        };
        let res = exec_remote(&client_key, server_ep.id(), Some(hint), &req).unwrap();
        assert_eq!(res.exit, 0);
        assert_eq!(res.stdout(), "via-exec-remote");

        // Nothing listening there: an explicit error, never a result.
        let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let err = exec_remote_within(
            &client_key,
            server_ep.id(),
            Some(dead),
            &req,
            Duration::from_millis(1500),
        )
        .err()
        .expect("unreachable peer must be an error");
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        shutdown(face, server_ep);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(tmp_key("dial-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("dial-client").parent().unwrap());
    }

    /// A peer that sends the header and then goes quiet: the dialer comes
    /// back with an error inside its roundtrip budget instead of waiting
    /// for the chunk frames forever (the dial bound alone did not cover
    /// the read).
    #[test]
    fn exec_remote_gives_up_on_a_peer_that_stalls_mid_result() {
        use fleetd_core::iroh_proto::{PayloadEnc, StreamFrag};
        let server_key = load_or_create_secret(&tmp_key("stall-server")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("stall-client")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<(iroh::EndpointId, SocketAddr)>();
        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let ep = build_endpoint(&server_key).await.unwrap();
                let hint = ep
                    .bound_sockets()
                    .iter()
                    .find(|sa| sa.is_ipv4())
                    .copied()
                    .unwrap();
                tx.send((ep.id(), hint)).unwrap();
                tokio::spawn(async move {
                    let conn = ep.accept().await.unwrap().await.unwrap();
                    let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                    let _ = read_frame(&mut recv).await;
                    let header = ExecResult {
                        exit: 0,
                        stdout_b64: String::new(),
                        stderr_b64: String::new(),
                        elapsed_ms: 1,
                        truncated: true,
                        error: None,
                        frag: Some(StreamFrag {
                            enc: PayloadEnc::Identity,
                            stdout_len: 10,
                            stderr_len: 0,
                            chunks: 1,
                        }),
                    };
                    // Header only, send side left open: one chunk promised,
                    // none ever comes.
                    let _ = send
                        .write_all(&iroh_proto::encode_frame(
                            &serde_json::to_vec(&header).unwrap(),
                        ))
                        .await;
                    tokio::time::sleep(Duration::from_secs(3)).await;
                });
                tokio::time::sleep(Duration::from_secs(3)).await;
            });
        });
        let (id, hint) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let req = ExecRequest {
            cmd: "echo never-lands".into(),
            timeout_ms: Some(100),
            workdir: None,
        };
        let started = std::time::Instant::now();
        let err = exec_remote_bounded(
            &client_key,
            id,
            Some(hint),
            &req,
            Duration::from_secs(2),
            Duration::from_millis(600),
        )
        .err()
        .expect("a stalling peer must be an error");
        assert!(format!("{err:#}").contains("no whole result"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(tmp_key("stall-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("stall-client").parent().unwrap());
    }

    #[test]
    fn unknown_peer_is_refused_without_running() {
        let (dir, opener) = tmp_ledger("unknown");
        let marker = dir.join("must-not-exist");
        let server_key = load_or_create_secret(&tmp_key("refuse-server")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("refuse-client")).unwrap();
        // Deliberately NOT registered: the client is a stranger.

        let face = spawn_accept_face_with(
            server_key,
            Arc::new(|_, _| {}),
            default_exec_handler_with(opener.clone()),
        );
        let client_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (res, server_ep) = client_rt.block_on(async {
            let (server_ep, hint) = server_hint(&face).await;
            let ep = build_endpoint(&client_key).await.unwrap();
            let conn = ep
                .connect(dial_addr(server_ep.id(), Some(hint)), iroh_proto::ALPN_EXEC)
                .await
                .unwrap();
            let req = ExecRequest {
                cmd: format!("touch {}", marker.display()),
                timeout_ms: None,
                workdir: None,
            };
            (exec_roundtrip(&conn, &req).await.unwrap(), server_ep)
        });
        shutdown(face, server_ep);
        client_rt.shutdown_background();

        assert_eq!(res.exit, iroh_proto::EXEC_EXIT_REFUSED);
        assert!(res.error.as_deref().unwrap().contains("unknown peer"));
        assert!(!marker.exists(), "a stranger's command must never run");
        // The refusal itself is audited with the stranger's id as subject.
        let rows = audit_rows(&opener);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, iroh_proto::EXEC_EXIT_REFUSED as i64);
        let c = opener().unwrap();
        let cmd: String = c
            .query_row("SELECT json_extract(note, '$.cmd') FROM events", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            cmd.starts_with(&format!("[peer {}] touch", client_key.public())),
            "{cmd}"
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(tmp_key("refuse-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("refuse-client").parent().unwrap());
    }

    #[test]
    fn exec_deadline_kills_the_child() {
        let (dir, opener) = tmp_ledger("timeout");
        let server_key = load_or_create_secret(&tmp_key("kill-server")).unwrap();
        let client_key = load_or_create_secret(&tmp_key("kill-client")).unwrap();
        register(&opener, client_key.public());

        let face = spawn_accept_face_with(
            server_key,
            Arc::new(|_, _| {}),
            default_exec_handler_with(opener.clone()),
        );
        let client_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (res, server_ep) = client_rt.block_on(async {
            let (server_ep, hint) = server_hint(&face).await;
            let ep = build_endpoint(&client_key).await.unwrap();
            let conn = ep
                .connect(dial_addr(server_ep.id(), Some(hint)), iroh_proto::ALPN_EXEC)
                .await
                .unwrap();
            let req = ExecRequest {
                cmd: "sleep 5".into(),
                timeout_ms: Some(300),
                workdir: None,
            };
            (exec_roundtrip(&conn, &req).await.unwrap(), server_ep)
        });
        shutdown(face, server_ep);
        client_rt.shutdown_background();

        assert_eq!(res.exit, iroh_proto::EXEC_EXIT_TIMEOUT);
        assert_eq!(res.error.as_deref(), Some("timeout"));
        assert!(
            res.elapsed_ms >= 300 && res.elapsed_ms < 2_000,
            "elapsed {}",
            res.elapsed_ms
        );
        assert!(res.stderr().contains("TIMEOUT after 300ms"), "{}", res.stderr());
        // The elapsed bound above is the kill proof (a survivor would hold
        // the stream open for the full 5 s); the row carries the 124.
        let rows = audit_rows(&opener);
        assert_eq!(rows[0].0, iroh_proto::EXEC_EXIT_TIMEOUT as i64);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(tmp_key("kill-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("kill-client").parent().unwrap());
    }

    /// route::resolve → Local: no connection is built, the run + audit
    /// faces are the same as for a remote exec, the gate is skipped.
    #[test]
    fn local_path_runs_and_audits_without_a_connection() {
        let (dir, opener) = tmp_ledger("local-path");
        let res = exec_local_with(
            &ExecRequest {
                cmd: "hostname".into(),
                timeout_ms: None,
                workdir: None,
            },
            "local",
            &opener,
        );
        assert_eq!(res.exit, 0, "{:?}", res.error);
        let expected = fleetd_core::hostexec::run_dur(
            &fleetd_core::hostexec::local_host(),
            "hostname",
            Duration::from_secs(10),
        )
        .unwrap()
        .stdout;
        assert_eq!(res.stdout(), expected);
        let rows = audit_rows(&opener);
        assert_eq!(rows, vec![(0, "local".to_string())]);
        let c = opener().unwrap();
        let cmd: String = c
            .query_row("SELECT json_extract(note, '$.cmd') FROM events", [], |r| {
                r.get(0)
            })
            .unwrap();
        // Same row shape as a remote exec: the source names the subject.
        assert_eq!(cmd, "[peer local] hostname");

        // workdir is honored; a missing one fails the spawn explicitly.
        let tmp = std::env::temp_dir();
        let res = exec_local_with(
            &ExecRequest {
                cmd: "pwd".into(),
                timeout_ms: None,
                workdir: Some(tmp.display().to_string()),
            },
            "local",
            &opener,
        );
        assert_eq!(res.exit, 0);
        assert_eq!(res.stdout().trim(), tmp.display().to_string());
        let res = exec_local_with(
            &ExecRequest {
                cmd: "pwd".into(),
                timeout_ms: None,
                workdir: Some(dir.join("no-such-dir").display().to_string()),
            },
            "local",
            &opener,
        );
        assert_eq!(res.exit, 1);
        assert!(
            res.error.as_deref().unwrap().starts_with("spawn failed"),
            "{:?}",
            res.error
        );
        assert_eq!(exec_count(&opener), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trust_list_parses_pairs_and_skips_garbage() {
        // FLEETD_IROH_TRUST shape: host=<id>,…; whitespace is tolerated,
        // a malformed entry is skipped (never a silent trust, never a
        // crash of the serve start).
        let a: EndpointId = SecretKey::generate().public().into();
        let b: EndpointId = SecretKey::generate().public().into();
        let pins = parse_pins(&format!(" flagship = {a} , work-runner={b},bad,=x,y=not-an-id"));
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0], ("flagship".to_string(), a));
        assert_eq!(pins[1], ("work-runner".to_string(), b));
        assert!(parse_pins("").is_empty());
    }

    #[test]
    fn config_pins_come_from_hosts_iroh_id_only() {
        use fleetd_core::config::{FleetConfig, Host};
        let a: EndpointId = SecretKey::generate().public().into();
        let mut cfg: FleetConfig = toml::from_str(
            r#"
            [[hosts]]
            name = "flagship"
            ssh = "local"
            [[hosts]]
            name = "work-runner"
            ssh = "work-runner"
            iroh_id = "not-an-id"
            [[hosts]]
            name = "imac"
            ssh = "imac"
            "#,
        )
        .unwrap();
        assert!(config_pins(&cfg).is_empty());
        cfg.hosts[0].iroh_id = Some(a.to_string());
        assert_eq!(config_pins(&cfg), vec![("flagship".to_string(), a)]);
    }

    #[test]
    fn heartbeat_written_row_does_not_open_the_gate_anymore() {
        // Regression (IROH-007): a pre-pin row — any heartbeat used to
        // write one — admits nobody; the pin does.
        let (_dir, opener) = tmp_ledger("unpinned-peer");
        let stranger: EndpointId = SecretKey::generate().public().into();
        {
            let c = opener().unwrap();
            c.execute(
                "INSERT INTO iroh_endpoints (host, endpoint_id, added_at, last_seen_at, pinned)
                 VALUES ('old-peer', ?1, 1, 1, 0)",
                [&stranger.to_string()],
            )
            .unwrap();
        }
        let handler = default_exec_handler_with(opener.clone());
        let res = handler(
            stranger,
            ExecRequest {
                cmd: "echo should-not-run".into(),
                timeout_ms: None,
                workdir: None,
            },
        );
        assert_eq!(res.exit, iroh_proto::EXEC_EXIT_REFUSED);
        assert!(res.error.as_deref().unwrap().contains("not pinned"));
        assert_eq!(res.stdout(), "");
        register(&opener, stranger);
        let res = handler(
            stranger,
            ExecRequest {
                cmd: "echo now-pinned".into(),
                timeout_ms: None,
                workdir: None,
            },
        );
        assert_eq!(res.exit, 0, "{:?}", res.error);
        assert_eq!(res.stdout(), "now-pinned");
    }
}
