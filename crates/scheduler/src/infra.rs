//! Infra watch (FLEETD-SERVE-001): probe the registered machine list once per
//! round and record state changes into the events table.
//!
//! The blind-spot analysis (2026-11-28) showed the fleet had no facility
//! plane: serve never ran, imac's FleetD service sat STOPPED unnoticed. This
//! module is the detector half — the `infra-check` CLI runs one round and is
//! invoked every 5 minutes by the `fleetd-infra-watch` scheduled job.
//!
//! State-change dedup: a state file maps host -> "up" | "down". An event is
//! recorded only on a transition (first-seen down => infra_down, down => up
//! => infra_up), so a host that stays broken does not spam the events chain.

use anyhow::{Context, Result};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// How long a single TCP connect may take before the host counts as down.
const TCP_TIMEOUT: Duration = Duration::from_secs(3);

/// One registered machine and how to probe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfraHost {
    pub name: String,
    pub kind: ProbeKind,
}

/// The probe face for a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    /// This box: flagship TCP port self-check + tmux server process.
    LocalPort,
    /// A remote machine over ssh: plain echo liveness. DASH-TRUTH-001 ①:
    /// the old `pgrep fleetd` semantic lied for worker machines — dev /
    /// istoreos are ssh-exec targets that never run a local fleetd, so
    /// "no process" read as "down" while ssh was alive. What the routes
    /// face and the board need is reachability, not a process list.
    SshEcho,
}

/// The registered machine list: this box (LocalPort) plus every configured
/// fleet.toml host except this one, each probed by plain ssh echo.
/// DASH-TRUTH-001 ①: the list was hard-coded to {local, work-runner, imac},
/// so dev / istoreos / cuihaitao / openclaw had no row at all and the
/// routes face read them as permanently down. The config is the roster.
/// `cfg` = None (no fleet.toml, e.g. a bare ship) degrades to local only.
pub fn registered_hosts_from(cfg: Option<&fleetd_core::config::FleetConfig>) -> Vec<InfraHost> {
    roster_from(cfg, &crate::iroh_face::self_host())
}

/// [`registered_hosts_from`] with the self name explicit — the testable
/// core (which name means "this box" is environment-dependent).
pub fn roster_from(
    cfg: Option<&fleetd_core::config::FleetConfig>,
    self_host: &str,
) -> Vec<InfraHost> {
    let mut hosts = vec![InfraHost {
        name: "local".to_string(),
        kind: ProbeKind::LocalPort,
    }];
    if let Some(cfg) = cfg {
        for h in &cfg.hosts {
            // This box under its own name is already the LocalPort row.
            if h.name == self_host {
                continue;
            }
            hosts.push(InfraHost {
                name: h.name.clone(),
                kind: ProbeKind::SshEcho,
            });
        }
    }
    hosts
}

/// The production roster: the default fleet.toml, or local only when the
/// file is missing or unparsable.
pub fn registered_hosts() -> Vec<InfraHost> {
    registered_hosts_from(fleetd_core::config::FleetConfig::load(None).ok().as_ref())
}

/// Default state-file path: ~/.fleetd/infra-watch.json.
pub fn state_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home)
        .join(".fleetd")
        .join("infra-watch.json")
}

/// Decide whether this round needs an event. `prev` is the stored state word
/// (None = first observation of this host).
pub fn transition(prev: Option<&str>, up: bool) -> Option<&'static str> {
    match (prev, up) {
        // A host first seen down is news too — the orchestrator must know.
        (None, false) => Some("infra_down"),
        // Staying down stays quiet; only the fall and the recovery speak.
        (Some("up"), false) => Some("infra_down"),
        (Some("down"), true) => Some("infra_up"),
        _ => None,
    }
}

/// The port the local face answers on: `[serve] bind`'s port when the
/// config names one, else the default (CONFIG-URL-001). A `--port` on
/// serve's own command line is invisible here — `infra-check` runs as its
/// own process and only the config file is shared.
pub fn local_face_port(bind: Option<&str>) -> u16 {
    bind.and_then(fleetd_core::config::parse_bind)
        .map(|(_, p)| p)
        .unwrap_or(fleetd_core::config::DEFAULT_PORT)
}

/// Run one probe against one host. Bounded: TCP 3 s, ssh connect timeout 8 s.
/// `local_port` is this box's own HTTP face (see [`local_face_port`]).
pub fn probe_host(host: &InfraHost, local_port: u16) -> bool {
    match host.kind {
        ProbeKind::LocalPort => {
            // Flagship HTTP face on loopback (FLEETD-SERVE-001).
            let addr = SocketAddr::from(([127, 0, 0, 1], local_port));
            TcpStream::connect_timeout(&addr, TCP_TIMEOUT).is_ok()
                // Facility plane part 2: the tmux server process alive. The
                // server's comm is "tmux: server" (not "tmux"), so match it
                // exactly — a bare `pgrep -x tmux` never fires on Linux.
                && std::process::Command::new("pgrep")
                    .args(["-x", "tmux: server"])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
        }
        ProbeKind::SshEcho => std::process::Command::new("ssh")
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=8",
                &host.name,
                "echo ok",
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false),
    }
}

/// Read the persisted per-host state ("up"/"down"), tolerating a missing or
/// corrupt file (first run / partial write).
fn load_state(path: &std::path::Path) -> std::collections::HashMap<String, String> {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_default()).unwrap_or_default()
}

/// One watch round: probe every registered host, record transitions into the
/// events table, and persist the new state. Returns the (host, event) pairs
/// written, for the CLI to print.
pub fn check_round(path: &std::path::Path) -> Result<Vec<(String, String)>> {
    let mut state = load_state(path);
    let mut written = Vec::new();
    let bind = fleetd_core::config::FleetConfig::load(None)
        .ok()
        .and_then(|c| c.serve.bind);
    let local_port = local_face_port(bind.as_deref());
    for host in registered_hosts() {
        let up = probe_host(&host, local_port);
        let event = transition(state.get(&host.name).map(String::as_str), up);
        if let Some(kind) = event {
            let note = if up { "up" } else { "down" };
            let c = store::ledger::open()?;
            store::ledger::record_event(&c, &host.name, kind, None, Some(note))
                .with_context(|| format!("record {kind} for {}", host.name))?;
            eprintln!("infra-watch: {} {} ({kind})", host.name, note);
            written.push((host.name.clone(), kind.to_string()));
        }
        state.insert(host.name.clone(), if up { "up" } else { "down" }.into());
    }
    // The flagship binary rides the same round (FLAGSHIP-PATH-001): one
    // pseudo-host, same transition dedup, the note carries what was seen.
    let (exists, deleted) = flagship_drift_facts();
    let drift = flagship_drift(exists, &deleted);
    let event = transition(state.get(FLAGSHIP_PSEUDO_HOST).map(String::as_str), drift.up);
    if let Some(kind) = event {
        let c = store::ledger::open()?;
        store::ledger::record_event(&c, FLAGSHIP_PSEUDO_HOST, kind, None, Some(&drift.note))
            .with_context(|| format!("record {kind} for {FLAGSHIP_PSEUDO_HOST}"))?;
        let word = if drift.up { "up" } else { "down" };
        eprintln!("infra-watch: {FLAGSHIP_PSEUDO_HOST} {word} ({kind}) — {}", drift.note);
        written.push((FLAGSHIP_PSEUDO_HOST.to_string(), kind.to_string()));
    }
    state.insert(
        FLAGSHIP_PSEUDO_HOST.to_string(),
        if drift.up { "up" } else { "down" }.into(),
    );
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

/// FLAGSHIP-PATH-001: the flagship binary itself is infrastructure — the
/// unit's ExecStart and the scheduled jobs' command paths all name it — so
/// the watch round carries it as a pseudo-host. Its state rides the same
/// map and the same transition dedup as the real hosts.
pub const FLAGSHIP_PSEUDO_HOST: &str = "flagship-binary";

/// One drift observation about the flagship binary. `up` feeds the same
/// transition dedup as the hosts; `note` carries the specifics either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagshipDrift {
    pub up: bool,
    pub note: String,
}

/// Pure core of the flagship-binary drift check: from "does the canonical
/// path exist" and "which fleetd processes are running a replaced image",
/// decide the round's verdict. A missing path is the 2026-12-02 incident
/// class (the unit cannot restart and every job naming the path fails); a
/// `(deleted)` image is its warning shot (the process still runs, but its
/// next restart dies). Missing outranks replaced images: one note, the
/// worse fact.
pub fn flagship_drift(canonical_exists: bool, deleted_pids: &[u32]) -> FlagshipDrift {
    if !canonical_exists {
        return FlagshipDrift {
            up: false,
            note: format!(
                "{} missing: the unit cannot restart and jobs naming the path fail",
                crate::selfupdate::FLAGSHIP_BINARY
            ),
        };
    }
    if deleted_pids.is_empty() {
        return FlagshipDrift {
            up: true,
            note: "ok".to_string(),
        };
    }
    let pids = deleted_pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    FlagshipDrift {
        up: false,
        note: format!("running a replaced image: pid {pids}"),
    }
}

/// The drift facts off this box: does the canonical path exist, and which
/// fleetd processes hold a `(deleted)` image — the exe the file system no
/// longer has. Unreadable /proc entries (foreign users, races) are skipped,
/// not failures.
pub fn flagship_drift_facts() -> (bool, Vec<u32>) {
    let exists = std::path::Path::new(crate::selfupdate::FLAGSHIP_BINARY).exists();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return (exists, pids);
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_str().unwrap_or("").parse::<u32>() else {
            continue;
        };
        let Ok(exe) = std::fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        let Some(s) = exe.to_str() else { continue };
        // fleetd processes only: an image named fleetd whose file is gone.
        // The marker rides inside the basename ("/bin/fleetd (deleted)"), so
        // strip it before comparing the name.
        if let Some(live) = s.strip_suffix(" (deleted)") {
            if live.rsplit('/').next() == Some("fleetd") {
                pids.push(pid);
            }
        }
    }
    (exists, pids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_only_fire_on_change() {
        // First observation down is an event; first observation up is not.
        assert_eq!(transition(None, false), Some("infra_down"));
        assert_eq!(transition(None, true), None);
        // Up -> down fires; staying down does not spam.
        assert_eq!(transition(Some("up"), false), Some("infra_down"));
        assert_eq!(transition(Some("down"), false), None);
        // Recovery fires exactly once.
        assert_eq!(transition(Some("down"), true), Some("infra_up"));
        assert_eq!(transition(Some("up"), true), None);
    }

    /// A synthetic fleet config: this box by name plus three ships.
    fn roster_cfg() -> fleetd_core::config::FleetConfig {
        toml::from_str(
            "[[hosts]]\nname=\"coding\"\nssh=\"coding\"\n\
             [[hosts]]\nname=\"dev\"\nssh=\"dev\"\n\
             [[hosts]]\nname=\"istoreos\"\nssh=\"istoreos\"\n\
             [[hosts]]\nname=\"imac\"\nssh=\"imac\"\n",
        )
        .unwrap()
    }

    #[test]
    fn roster_covers_local_plus_every_configured_host_but_self() {
        let cfg = roster_cfg();
        let hosts = roster_from(Some(&cfg), "coding");
        let names: Vec<_> = hosts.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["local", "dev", "istoreos", "imac"],
            "this box is the LocalPort row under 'local'; its named row is dropped; \
             every other configured host rides once, in config order"
        );
        assert_eq!(hosts[0].kind, ProbeKind::LocalPort);
        assert!(
            hosts[1..].iter().all(|h| h.kind == ProbeKind::SshEcho),
            "remote machines are reachability probes, not process probes"
        );
    }

    #[test]
    fn roster_without_config_degrades_to_local_only() {
        let hosts = registered_hosts_from(None);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "local");
        assert_eq!(hosts[0].kind, ProbeKind::LocalPort);
    }

    #[test]
    fn local_face_port_follows_the_config_and_falls_back_to_the_default() {
        use fleetd_core::config::DEFAULT_PORT;
        assert_eq!(local_face_port(Some("0.0.0.0:3790")), DEFAULT_PORT);
        assert_eq!(local_face_port(Some("127.0.0.1:4000")), 4000);
        // No config (a ship), or one that does not parse: the default.
        assert_eq!(local_face_port(None), DEFAULT_PORT);
        assert_eq!(local_face_port(Some("0.0.0.0")), DEFAULT_PORT);
        assert_eq!(local_face_port(Some("junk")), DEFAULT_PORT);
    }

    #[test]
    fn flagship_drift_is_quiet_when_the_path_lives_and_no_image_is_replaced() {
        let d = flagship_drift(true, &[]);
        assert!(d.up);
        assert_eq!(d.note, "ok");
    }

    #[test]
    fn flagship_drift_names_the_missing_path() {
        let d = flagship_drift(false, &[]);
        assert!(!d.up);
        assert!(d.note.contains(crate::selfupdate::FLAGSHIP_BINARY), "{}", d.note);
        assert!(d.note.contains("missing"), "{}", d.note);
    }

    #[test]
    fn flagship_drift_reports_replaced_images_by_pid() {
        let d = flagship_drift(true, &[123, 4567]);
        assert!(!d.up);
        assert!(d.note.contains("123"), "{}", d.note);
        assert!(d.note.contains("4567"), "{}", d.note);
        assert!(d.note.contains("replaced"), "{}", d.note);
    }

    #[test]
    fn flagship_drift_missing_outranks_replaced_images() {
        let d = flagship_drift(false, &[9]);
        assert!(!d.up);
        assert!(d.note.contains("missing"), "{}", d.note);
    }

    #[test]
    fn flagship_drift_facts_only_match_fleetd_named_replaced_images() {
        // The (deleted) marker rides INSIDE the basename
        // ("/tmp/x/bin/fleetd (deleted)"), so a bare basename compare never
        // matches — this exact shape shipped broken and the live rig caught
        // it (state said up while a serve held a deleted image).
        let f = |s: &str| {
            s.strip_suffix(" (deleted)")
                .map(|live| live.rsplit('/').next() == Some("fleetd"))
                .unwrap_or(false)
        };
        assert!(f("/tmp/fp001/bin/fleetd (deleted)"));
        assert!(!f("/tmp/fp001/bin/someother (deleted)"));
        assert!(!f("/tmp/fp001/bin/fleetd"));
    }

    #[test]
    fn flagship_drift_facts_see_the_live_flagship_path() {
        // This box is the flagship's: the canonical path must exist and the
        // /proc walk must not crash. Which processes (if any) hold replaced
        // images is live state — the decision core above owns that logic.
        let (exists, _pids) = flagship_drift_facts();
        assert!(exists, "{} should exist on the flagship", crate::selfupdate::FLAGSHIP_BINARY);
    }
}
