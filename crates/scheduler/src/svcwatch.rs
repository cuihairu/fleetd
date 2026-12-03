//! svcwatch: LLM gateway stack service health (VAULT-004). The same watch
//! pattern as [`crate::infra`] (hosts), pointed at the gateway services the
//! flagship consumes: probe every registered service, record
//! gateway_down/gateway_up transitions into the events table, persist the
//! state file. `fleetd status` renders the live face; the `fleetd-infra-watch`
//! job carries the transition watch.

use anyhow::{Context, Result};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const TCP_TIMEOUT: Duration = Duration::from_secs(3);

/// One watched gateway service and how to probe it.
pub struct GatewaySvc {
    pub name: &'static str,
    pub kind: SvcKind,
}

pub enum SvcKind {
    /// TCP face answers on loopback (bifrost: the docker-published 8081).
    /// A connected socket is enough — the SPA/HTTP semantics add nothing
    /// to "is this service up".
    Tcp(u16),
    /// `systemctl --user is-active <unit>` exits 0 (litellm: a systemd
    /// user unit, its env rendered by gateway-fleet's fleet-apply).
    SystemdUser(&'static str),
}

/// The gateway stack on the flagship (vault-design.md step 4: bring the
/// litellm / gateway-fleet class of tools under fleet management).
pub const REGISTERED_SERVICES: &[GatewaySvc] = &[
    GatewaySvc {
        name: "bifrost",
        kind: SvcKind::Tcp(8081),
    },
    GatewaySvc {
        name: "litellm",
        kind: SvcKind::SystemdUser("litellm"),
    },
];

/// Default state-file path: ~/.fleetd/svc-watch.json.
pub fn state_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home)
        .join(".fleetd")
        .join("svc-watch.json")
}

/// Decide whether this round needs an event (same rules as
/// [`crate::infra::transition`], gateway kinds). First seen down is news —
/// the orchestrator must know a gateway it depends on was never up.
pub fn transition(prev: Option<&str>, up: bool) -> Option<&'static str> {
    match (prev, up) {
        (None, false) => Some("gateway_down"),
        (Some("up"), false) => Some("gateway_down"),
        (Some("down"), true) => Some("gateway_up"),
        _ => None,
    }
}

/// Run one probe against one service. Bounded: TCP 3 s; systemctl exits on
/// its own (a missing unit answers inactive, it does not hang).
pub fn probe_service(svc: &GatewaySvc) -> bool {
    match &svc.kind {
        SvcKind::Tcp(port) => {
            let addr = SocketAddr::from(([127, 0, 0, 1], *port));
            TcpStream::connect_timeout(&addr, TCP_TIMEOUT).is_ok()
        }
        SvcKind::SystemdUser(unit) => std::process::Command::new("systemctl")
            .args(["--user", "is-active", unit])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false),
    }
}

/// Read the persisted per-service state ("up"/"down"), tolerating a missing
/// or corrupt file (first run / partial write).
fn load_state(path: &std::path::Path) -> std::collections::HashMap<String, String> {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_default()).unwrap_or_default()
}

/// One watch round: probe every registered service, record transitions into
/// the events table, persist the new state. Returns the (service, event)
/// pairs written, for the CLI to print.
pub fn check_round(path: &std::path::Path) -> Result<Vec<(String, String)>> {
    let mut state = load_state(path);
    let mut written = Vec::new();
    for svc in REGISTERED_SERVICES {
        let up = probe_service(svc);
        let event = transition(state.get(svc.name).map(String::as_str), up);
        if let Some(kind) = event {
            let note = if up { "up" } else { "down" };
            let c = store::ledger::open()?;
            store::ledger::record_event(&c, svc.name, kind, None, Some(note))
                .with_context(|| format!("record {kind} for {}", svc.name))?;
            eprintln!("svc-watch: {} {} ({kind})", svc.name, note);
            written.push((svc.name.to_string(), kind.to_string()));
        }
        state.insert(svc.name.to_string(), if up { "up" } else { "down" }.into());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| "create state dir")?;
    }
    std::fs::write(
        path,
        serde_json::to_string(&state).context("serialize state")?,
    )
    .with_context(|| "write state file")?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_words_match_the_infra_rules() {
        // First observation of a down gateway is news.
        assert_eq!(transition(None, false), Some("gateway_down"));
        // First observation up is not.
        assert_eq!(transition(None, true), None);
        // The fall and the recovery speak; staying put stays quiet.
        assert_eq!(transition(Some("up"), false), Some("gateway_down"));
        assert_eq!(transition(Some("down"), true), Some("gateway_up"));
        assert_eq!(transition(Some("up"), true), None);
        assert_eq!(transition(Some("down"), false), None);
    }

    #[test]
    fn registered_services_cover_the_gateway_stack() {
        // VAULT-004 acceptance: the status face renders one row per
        // registered service — the litellm/gateway pair by name.
        let names: Vec<&str> = REGISTERED_SERVICES.iter().map(|s| s.name).collect();
        assert_eq!(names, ["bifrost", "litellm"]);
    }

    #[test]
    fn state_file_round_trips_and_tolerates_garbage() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-svcwatch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("svc-watch.json");
        assert!(load_state(&path).is_empty());
        std::fs::write(&path, "not json at all {{{").unwrap();
        assert!(load_state(&path).is_empty());
        std::fs::write(&path, r#"{"bifrost":"up"}"#).unwrap();
        assert_eq!(load_state(&path).get("bifrost").map(String::as_str), Some("up"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
