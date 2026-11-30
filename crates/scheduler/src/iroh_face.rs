//! iroh Endpoint IO face (IROH-001).
//!
//! Owns everything with sockets in the iroh transport: secret-key file
//! persistence, endpoint construction, the flagship-side accept loop (hb
//! echo + ledger ingest) and the dial/echo face used by the PoC and the CLI.
//!
//! Design anchors (docs/design/iroh-transport.md):
//! - Node identity = `EndpointId` (the public half of the local secret key).
//! - `presets::Minimal` + `RelayMode::Disabled` for this ticket: outbound
//!   fallback must not ride a third-party relay, and the LAN PoC has no
//!   relay yet (dev relay deployment is a later ticket).
//! - fleetd keeps the routing brain; iroh only carries bytes (end-to-end
//!   encrypted by QUIC/TLS, no home-grown crypto).
//!
//! The sync serve process reaches this async face through
//! [`spawn_accept_thread`]: a dedicated OS thread running its own tokio
//! current-thread runtime, so the HTTP fallback world and the iroh world
//! never share an executor.

use std::{net::SocketAddr, path::Path, sync::Arc};

use anyhow::{Context, Result};
use iroh::{
    endpoint::{presets, Connection},
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, TransportAddr,
};

use fleetd_core::iroh_proto::{self, HbEnvelope};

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
/// ticket (LAN PoC; the dev relay is a later ticket), both ALPNs registered.
pub async fn build_endpoint(secret: &SecretKey) -> Result<Endpoint> {
    build_endpoint_on(secret, None).await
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
        ])
        .relay_mode(RelayMode::Disabled);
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
    let addr = EndpointAddr::new(id);
    match direct_hint {
        Some(sa) => addr.with_addrs([TransportAddr::Ip(sa)]),
        None => addr,
    }
}

/// Outcome of one heartbeat echo roundtrip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoOutcome {
    /// The flagship echoed byte-identical payload back.
    Matched,
    /// Echo arrived but the bytes differ (two sides disagree on the frame).
    Mismatch,
}

/// One heartbeat roundtrip over the hb channel: send the envelope as a
/// single frame on a fresh bidirectional stream, wait for the flagship's
/// echo, compare bytes. Returns the outcome (not an error) on a mismatch so
/// the caller can report the channel as up-but-wrong.
pub async fn hb_roundtrip(conn: &Connection, env: &HbEnvelope) -> Result<EchoOutcome> {
    let payload = serde_json::to_vec(env).context("encode hb envelope")?;
    let frame = iroh_proto::encode_frame(&payload);
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .context("open hb stream")?;
    send.write_all(&frame).await.context("send hb frame")?;
    // Sync finish: signals the accept side "frame complete" without
    // closing the connection (more streams may follow).
    send.finish().context("finish hb send")?;
    let mut echo = vec![0u8; frame.len()];
    recv.read_exact(&mut echo).await.context("read hb echo")?;
    let echoed = iroh_proto::decode_frame(&echo).context("decode hb echo")?;
    Ok(if echoed == payload {
        EchoOutcome::Matched
    } else {
        EchoOutcome::Mismatch
    })
}

/// Flagship accept loop: for every incoming connection, handle hb streams
/// until the peer hangs up. Each stream carries exactly one frame; the echo
/// goes back first (the PoC's roundtrip proof), then the envelope lands in
/// `on_hb` (ledger ingest). Stream-level errors are logged and skipped — a
/// bad frame from one peer must not take the accept loop down.
///
/// Returns when the endpoint closes (`Endpoint::close`), so callers control
/// shutdown; this function never kills the process from a library thread.
pub async fn accept_loop<F>(ep: Endpoint, on_hb: F)
where
    F: Fn(HbEnvelope, EndpointId) + Send + Sync + 'static,
{
    let on_hb = std::sync::Arc::new(on_hb);
    loop {
        let Some(incoming) = ep.accept().await else {
            // Endpoint closed (serve shutting down or test teardown).
            eprintln!("iroh: endpoint closed, accept loop exiting");
            return;
        };
        let Ok(accepting) = incoming.accept() else {
            continue;
        };
        let ep2 = ep.clone();
        let handler = std::sync::Arc::clone(&on_hb);
        // One task per connection keeps a slow peer from stalling others.
        // `on_hb` is shared behind an Arc (F itself is not Clone).
        let _ = tokio::spawn(async move {
            let conn = match accepting.await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("iroh: handshake failed: {e}");
                    return;
                }
            };
            let remote = conn.remote_id();
            handle_conn(&ep2, &conn, remote, handler.as_ref()).await;
        });
    }
}

/// Serve one connection: echo hb frames back, hand envelopes to `on_hb`,
/// stop at the first unrecoverable stream error.
async fn handle_conn<F>(
    _ep: &Endpoint,
    conn: &Connection,
    remote: EndpointId,
    on_hb: &F,
) where
    F: Fn(HbEnvelope, EndpointId) + Send + Sync + 'static,
{
    loop {
        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            break; // peer closed the connection: done, not an error
        };
        // Frame arrives as: 4-byte header, then payload. Read exactly that.
        let mut header = [0u8; 4];
        if recv.read_exact(&mut header).await.is_err() {
            break;
        }
        let declared = u32::from_be_bytes(header);
        if declared as usize > iroh_proto::MAX_FRAME_LEN as usize {
            eprintln!("iroh: {remote} sent oversized frame ({declared} B), dropping stream");
            continue;
        }
        let mut payload = vec![0u8; declared as usize];
        if recv.read_exact(&mut payload).await.is_err() {
            break;
        }
        // Echo first: the PoC's roundtrip proof is byte-exact.
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&header);
        frame.extend_from_slice(&payload);
        if send.write_all(&frame).await.is_err() {
            continue;
        }
        let _ = send.finish();
        // Then ingest: same ledger path as the HTTP fallback body.
        match serde_json::from_slice::<HbEnvelope>(&payload) {
            Ok(env) => on_hb(env, remote),
            Err(e) => eprintln!("iroh: hb envelope from {remote} not parseable: {e}"),
        }
    }
}

/// Handle to a running [`spawn_accept_face`]: the endpoint once bound (for
/// `id()`/`bound_sockets()`/`close()`), and the thread to join at shutdown.
pub struct AcceptFaceHandle {
    /// Delivered after the endpoint bound. Failed bind delivers an error.
    pub endpoint: std::sync::mpsc::Receiver<Result<Endpoint>>,
    /// The accept thread; finishes after `Endpoint::close` on the endpoint.
    pub join: std::thread::JoinHandle<()>,
}

/// Bridge the async accept face into the sync serve process: a dedicated OS
/// thread with its own current-thread tokio runtime that BUILDS the endpoint
/// and then drives the accept loop — both inside the same `block_on`, so the
/// endpoint's internal actor tasks are actually polled. (An endpoint built
/// on a runtime nobody is driving is a corpse: the socket stays bound but
/// no actor ever reads it — learned the hard way, see the loopback test.)
///
/// Serve keeps its sync HTTP world; the two faces share nothing but the
/// ledger.
pub fn spawn_accept_face(
    secret: SecretKey,
    on_hb: Arc<dyn Fn(HbEnvelope, EndpointId) + Send + Sync>,
) -> AcceptFaceHandle {
    let (tx, rx) = std::sync::mpsc::channel();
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
                let ep = match build_endpoint(&secret).await {
                    Ok(ep) => ep,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let _ = tx.send(Ok(ep.clone()));
                accept_loop(ep, move |env, id| on_hb(env, id)).await;
            });
            // Reached when the endpoint was closed by the owning process.
        })
        .expect("spawn iroh-accept thread");
    AcceptFaceHandle { endpoint: rx, join }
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
        let bare = dial_addr(id, None);
        assert!(bare.addrs.is_empty());
        let hint: SocketAddr = "10.0.0.5:4242".parse().unwrap();
        let with = dial_addr(id, Some(hint));
        assert_eq!(with.addrs.len(), 1);
        assert_eq!(with.id, id);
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
                },
            };
            hb_roundtrip(&conn, &env).await.unwrap()
        });

        assert_eq!(outcome, EchoOutcome::Matched);
        // The accept side saw the envelope and the true (TLS-verified) id.
        let (host, remote) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("accept side observed the heartbeat");
        assert_eq!(host, "work-runner");
        assert_eq!(remote, client_id.to_string());

        client_rt.shutdown_background();
        // Graceful stop: close() makes accept() yield None, the loop
        // returns, and the thread join completes.
        let closer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        closer.block_on(async move { server_ep.close().await });
        let _ = face.join.join();
        let _ = std::fs::remove_dir_all(tmp_key("echo-server").parent().unwrap());
        let _ = std::fs::remove_dir_all(tmp_key("echo-client").parent().unwrap());
    }
}
