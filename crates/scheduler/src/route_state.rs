//! Route hysteresis that outlives a process (IROH-004).
//!
//! `fleetd_core::route::resolve` damps direct↔relay flips for
//! `ROUTE_HYSTERESIS_SECS` after the last flip — but only when the caller
//! hands it the previous decision. Every face that shows `via` is one
//! process per call (`fleetd iroh status`) or restarts (`serve`), so the
//! previous decision lives in `~/.fleetd/route-state.json`: same shape of
//! file as infra-watch.json, no ledger schema bump for a cache.
//!
//! Semantics are `route::resolve`'s, unchanged: only direct↔relay flips are
//! damped, a forced channel lands immediately, Local/Down never write an
//! entry (and never drop one — a host that goes Down and comes back is
//! still damped against its last recorded flip).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_core::config::FleetConfig;
use fleetd_core::route::{Channel, Route, RouteInput};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

/// Where the state lives: `$HOME/.fleetd/route-state.json`.
pub fn state_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    Path::new(&home).join(".fleetd").join("route-state.json")
}

/// Last landed direct/relay decision per host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteEntry {
    /// `"direct"` or `"relay"` (`Route::as_str`).
    pub route: String,
    /// Unix secs when this decision landed (the flip the hysteresis counts from).
    pub since: i64,
}

/// The whole file. Hosts are a sorted map so the file is byte-stable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteState {
    #[serde(default)]
    pub hosts: BTreeMap<String, RouteEntry>,
}

impl RouteState {
    /// Read the file. Missing or unparsable = cold start (empty), never an
    /// error: a cache must not take a status call down.
    pub fn load(path: &Path) -> RouteState {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Write the file atomically (tmp + rename) so a reader never sees a
    /// half-written state.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default())?;
        std::fs::rename(&tmp, path)
    }

    pub fn last_route(&self, host: &str) -> Option<Route> {
        let entry = self.hosts.get(host)?;
        match entry.route.as_str() {
            "direct" => Some(Route::Direct),
            "relay" => Some(Route::Relay),
            _ => None,
        }
    }

    pub fn last_flip(&self, host: &str) -> Option<i64> {
        self.hosts.get(host).map(|e| e.since)
    }
}

/// Resolve `facts` with the state's memory behind it and record the
/// outcome. Returns the decision and whether the state changed (the caller
/// saves only then, so an unchanged decision never rewrites the file).
pub fn tracked(state: &mut RouteState, facts: RouteInput<'_>) -> (Route, bool) {
    let host = facts.dst_host;
    let input = RouteInput {
        last_route: state.last_route(host),
        last_flip: state.last_flip(host),
        ..facts
    };
    let decision = fleetd_core::route::resolve(&input);
    let changed = match decision {
        Route::Direct | Route::Relay => {
            let route = decision.as_str().to_string();
            match state.hosts.get(host) {
                Some(e) if e.route == route => false,
                _ => {
                    state.hosts.insert(
                        host.to_string(),
                        RouteEntry {
                            route,
                            since: input.now,
                        },
                    );
                    true
                }
            }
        }
        Route::Local | Route::Down => false,
    };
    (decision, changed)
}

/// The facts `route::resolve` reads, gathered the way the status face
/// always has: agent heartbeat inside the freshness window (events table,
/// or the pinned endpoint's `last_seen_at` for quiet hosts — their serve's
/// periodic liveness heartbeat stamps that row, IROH-HB-PERIODIC),
/// infra-watch's view of the machine, the configured channel for the
/// worker (Auto when none is configured), and the clock.
pub fn facts<'a>(
    c: &Connection,
    host: &'a str,
    self_host: &'a str,
    cfg: &FleetConfig,
    infra_path: &Path,
    now: i64,
) -> RouteInput<'a> {
    let infra = read_infra(infra_path);
    facts_with(c, host, self_host, cfg, infra.get(host).map(String::as_str) == Some("up"), now)
}

/// infra-watch.json as host → state; missing or damaged = empty.
fn read_infra(infra_path: &Path) -> std::collections::HashMap<String, String> {
    std::fs::read_to_string(infra_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// `facts` with infra-watch already read — a whole table shares one read.
fn facts_with<'a>(
    c: &Connection,
    host: &'a str,
    self_host: &'a str,
    cfg: &FleetConfig,
    infra_watch: bool,
    now: i64,
) -> RouteInput<'a> {
    let window_start = now - crate::iroh_face::AGENT_SEEN_WINDOW_SECS;
    // A quiet host posts no events of its own: its serve's periodic
    // liveness heartbeat stamps the pinned endpoint row instead.
    let iroh_seen = store::iroh::endpoint_seen_within(c, host, window_start).unwrap_or(false);
    let agent_seen = c
        .query_row(
            "SELECT 1 FROM events WHERE seat = ?1 AND ts >= ?2 LIMIT 1",
            rusqlite::params![host, window_start],
            |_| Ok(()),
        )
        .is_ok()
        || iroh_seen;
    // DASH-TRUTH-001 ①: a worker machine (dev, istoreos — ssh-exec targets
    // with no agent and no iroh endpoint) used to read Down forever because
    // neither signal can ever fire for it. Its infra-watch row IS its
    // sighting: the roster probes every configured host by plain ssh echo,
    // so "probe up" means the machine answered. Probe down with no agent
    // events still reads Down.
    let agent_seen = agent_seen || infra_watch;
    let channel = cfg
        .workers()
        .into_iter()
        .find(|w| w.name == host)
        .map(|w| Channel::parse(&w.channel))
        .unwrap_or(Channel::Auto);
    RouteInput {
        dst_host: host,
        self_host,
        agent_seen,
        // A fresh liveness stamp is the machine answering a direct QUIC
        // dial (no relay is deployed, IROH-003 pending): the strongest
        // reachability fact there is. Hosts outside the hard-coded
        // infra-watch list would otherwise sit at "relay" while their
        // exec channel is direct (cuihaitao, IROH-HB-CHT).
        infra_watch: infra_watch || iroh_seen,
        channel,
        now,
        last_route: None,
        last_flip: None,
    }
}

/// Persist the state only when a decision landed. Losing the write only
/// costs the memory on the next call.
fn save_if_changed(state: &RouteState, changed: bool, route_state_path: &Path) {
    if changed {
        if let Err(e) = state.save(route_state_path) {
            eprintln!(
                "fleetd route: cannot write {}: {e} (next call starts cold)",
                route_state_path.display()
            );
        }
    }
}

/// `via_for` with every path explicit — the testable core.
pub fn decide(
    c: &Connection,
    host: &str,
    self_host: &str,
    cfg: &FleetConfig,
    infra_path: &Path,
    route_state_path: &Path,
    now: i64,
) -> String {
    let f = facts(c, host, self_host, cfg, infra_path, now);
    let mut state = RouteState::load(route_state_path);
    let (route, changed) = tracked(&mut state, f);
    save_if_changed(&state, changed, route_state_path);
    route.as_str().to_string()
}

/// Every configured host's `via` in one pass (IROH-005, the board's
/// `/v1/routes`): the same facts and the same `tracked` core as `decide`,
/// so the board and `fleetd iroh status` cannot disagree. The state file
/// is read once and written once, only when some host's decision landed.
pub fn table(
    c: &Connection,
    cfg: &FleetConfig,
    self_host: &str,
    infra_path: &Path,
    route_state_path: &Path,
    now: i64,
) -> BTreeMap<String, String> {
    let infra = read_infra(infra_path);
    let mut state = RouteState::load(route_state_path);
    let mut dirty = false;
    let mut out = BTreeMap::new();
    for h in &cfg.hosts {
        let infra_watch = infra.get(&h.name).map(String::as_str) == Some("up");
        let f = facts_with(c, &h.name, self_host, cfg, infra_watch, now);
        let (route, changed) = tracked(&mut state, f);
        dirty |= changed;
        out.insert(h.name.clone(), route.as_str().to_string());
    }
    save_if_changed(&state, dirty, route_state_path);
    out
}

/// The transport `host` is reached through, remembered across processes.
pub fn via_for(c: &Connection, host: &str, self_host: &str, cfg: &FleetConfig) -> String {
    decide(
        c,
        host,
        self_host,
        cfg,
        &crate::infra::state_path(),
        &state_path(),
        store::loadsample::now_secs(),
    )
}

/// `table` with the production paths — what the board's `/v1/routes` serves.
pub fn table_for(c: &Connection, cfg: &FleetConfig, self_host: &str) -> BTreeMap<String, String> {
    table(
        c,
        cfg,
        self_host,
        &crate::infra::state_path(),
        &state_path(),
        store::loadsample::now_secs(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ROOTS: AtomicUsize = AtomicUsize::new(0);

    /// A private root per test: tests that share one temp dir delete each
    /// other's files when they run in parallel.
    fn root(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!(
            "fleetd-route-state-{tag}-{}-{}",
            std::process::id(),
            ROOTS.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&r);
        std::fs::create_dir_all(&r).unwrap();
        r
    }

    fn facts_for<'a>(host: &'a str, agent_seen: bool, infra_watch: bool, now: i64) -> RouteInput<'a> {
        RouteInput {
            dst_host: host,
            self_host: "flagship",
            agent_seen,
            infra_watch,
            channel: Channel::Auto,
            now,
            last_route: None,
            last_flip: None,
        }
    }

    fn entry(state: &RouteState, host: &str) -> Option<(String, i64)> {
        state
            .hosts
            .get(host)
            .map(|e| (e.route.clone(), e.since))
    }

    #[test]
    fn cold_start_records_the_fact_choice() {
        let mut state = RouteState::default();
        let (route, changed) = tracked(&mut state, facts_for("wr", true, true, 1000));
        assert_eq!(route, Route::Direct);
        assert!(changed);
        assert_eq!(entry(&state, "wr"), Some(("direct".into(), 1000)));
    }

    #[test]
    fn a_flip_inside_the_window_is_held() {
        let mut state = RouteState::default();
        tracked(&mut state, facts_for("wr", true, true, 1000));
        // infra-watch says down 100 s later: facts say relay, hysteresis holds.
        let (route, changed) = tracked(&mut state, facts_for("wr", true, false, 1100));
        assert_eq!(route, Route::Direct);
        assert!(!changed, "a held decision does not touch the state");
        assert_eq!(entry(&state, "wr"), Some(("direct".into(), 1000)));
    }

    #[test]
    fn a_flip_lands_after_the_window() {
        let mut state = RouteState::default();
        tracked(&mut state, facts_for("wr", true, true, 1000));
        let (route, changed) = tracked(&mut state, facts_for("wr", true, false, 1000 + fleetd_core::route::ROUTE_HYSTERESIS_SECS));
        assert_eq!(route, Route::Relay);
        assert!(changed);
        assert_eq!(entry(&state, "wr"), Some(("relay".into(), 1300)));
    }

    #[test]
    fn local_and_down_never_write_or_drop() {
        let mut state = RouteState::default();
        tracked(&mut state, facts_for("wr", true, true, 1000));
        // Down: agent unseen. Entry stays so the comeback is still damped.
        let (route, changed) = tracked(&mut state, facts_for("wr", false, true, 1050));
        assert_eq!(route, Route::Down);
        assert!(!changed);
        assert_eq!(entry(&state, "wr"), Some(("direct".into(), 1000)));
        // Back inside the window with facts saying relay: still held.
        let (route, _) = tracked(&mut state, facts_for("wr", true, false, 1200));
        assert_eq!(route, Route::Direct);
        // Local: this machine by name. Nothing recorded under it.
        let (route, changed) = tracked(&mut state, facts_for("flagship", true, true, 1200));
        assert_eq!(route, Route::Local);
        assert!(!changed);
        assert!(state.hosts.contains_key("wr") && !state.hosts.contains_key("flagship"));
    }

    #[test]
    fn a_forced_channel_lands_immediately() {
        let mut state = RouteState::default();
        tracked(&mut state, facts_for("wr", true, true, 1000));
        // Operator forces relay 50 s into the window: no damping.
        let mut f = facts_for("wr", true, true, 1050);
        f.channel = Channel::Relay;
        let (route, changed) = tracked(&mut state, f);
        assert_eq!(route, Route::Relay);
        assert!(changed);
        assert_eq!(entry(&state, "wr"), Some(("relay".into(), 1050)));
    }

    #[test]
    fn missing_or_damaged_file_is_a_cold_start() {
        let r = root("load");
        let path = r.join("route-state.json");
        assert_eq!(RouteState::load(&path), RouteState::default());
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(RouteState::load(&path), RouteState::default());
        std::fs::write(&path, "{\"hosts\":{\"wr\":{\"route\":\"relay\",\"since\":7}}}").unwrap();
        assert_eq!(RouteState::load(&path).last_route("wr"), Some(Route::Relay));
        assert_eq!(RouteState::load(&path).last_flip("wr"), Some(7));
    }

    #[test]
    fn save_round_trips_and_leaves_no_tmp_behind() {
        let r = root("save");
        let path = r.join("nested").join("route-state.json");
        let mut state = RouteState::default();
        tracked(&mut state, facts_for("wr", true, false, 5));
        state.save(&path).unwrap();
        assert_eq!(RouteState::load(&path), state);
        let (_, changed) = tracked(&mut state, facts_for("wr", true, true, 100));
        assert!(!changed, "still inside the window");
        tracked(&mut state, facts_for("wr", true, true, 1000));
        state.save(&path).unwrap();
        assert_eq!(entry(&RouteState::load(&path), "wr"), Some(("direct".into(), 1000)));
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "route-state.json")
            .collect();
        assert!(left.is_empty(), "tmp files left: {left:?}");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn decide_remembers_across_calls_like_across_restarts() {
        let r = root("decide");
        let infra = r.join("infra-watch.json");
        let state_path = r.join("route-state.json");
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        // agent heartbeat for "wr" 10 s ago
        c.execute(
            "INSERT INTO events(seat, ts, head, open_count, dirty_count, kind) VALUES('wr', ?1, 'x', 0, 0, 'heartbeat')",
            rusqlite::params![990],
        )
        .unwrap();
        let cfg: FleetConfig = toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();
        std::fs::write(&infra, "{\"wr\":\"up\"}").unwrap();
        assert_eq!(decide(&c, "wr", "flagship", &cfg, &infra, &state_path, 1000), "direct");
        let first = std::fs::metadata(&state_path).unwrap().modified().unwrap();
        std::fs::write(&infra, "{\"wr\":\"down\"}").unwrap();
        // "another process" (the next status call / after a serve restart):
        let again = decide(&c, "wr", "flagship", &cfg, &infra, &state_path, 1100);
        assert_eq!(again, "direct", "flip held inside the window");
        assert_eq!(
            std::fs::metadata(&state_path).unwrap().modified().unwrap(),
            first,
            "a held decision does not rewrite the file"
        );
        // past the window the flip lands and the file says so
        assert_eq!(decide(&c, "wr", "flagship", &cfg, &infra, &state_path, 1300), "relay");
        let st = RouteState::load(&state_path);
        assert_eq!(entry(&st, "wr"), Some(("relay".into(), 1300)));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_quiet_host_is_seen_through_its_pinned_endpoint_stamp() {
        // IROH-HB-PERIODIC: no events row for "wr" at all — only its serve's
        // liveness heartbeat stamping iroh_endpoints. infra-watch reads
        // down on purpose: with the DASH-TRUTH-001 change the probe alone
        // would count as a sighting, so down isolates the iroh signal.
        let r = root("decide-endpoint-seen");
        let infra = r.join("infra-watch.json");
        let state_path = r.join("route-state.json");
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        let cfg: FleetConfig = toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();
        std::fs::write(&infra, "{\"wr\":\"down\"}").unwrap();
        // Pinned but never heard from: still down (a pin is not a sighting).
        store::iroh::endpoint_pin(&c, "wr", "abc123", 900).unwrap();
        assert_eq!(decide(&c, "wr", "flagship", &cfg, &infra, &state_path, 1000), "down");
        // The liveness heartbeat landed 50 s ago: direct.
        store::iroh::endpoint_note_seen(&c, "wr", "abc123", 950).unwrap();
        assert_eq!(decide(&c, "wr", "flagship", &cfg, &infra, &state_path, 1000), "direct");
        // Outside the window the stamp is stale: down again.
        let late = 950 + crate::iroh_face::AGENT_SEEN_WINDOW_SECS + 1;
        assert_eq!(decide(&c, "wr", "flagship", &cfg, &infra, &state_path, late), "down");
        // An unpinned row's stamp is history, not a sighting.
        store::iroh::endpoint_unpin(&c, "wr").unwrap();
        assert!(!store::iroh::endpoint_note_seen(&c, "wr", "abc123", 1000).unwrap());
        assert_eq!(decide(&c, "wr", "flagship", &cfg, &infra, &state_path, 1010), "down");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_worker_host_is_seen_through_its_ssh_probe() {
        // DASH-TRUTH-001 ①: dev / istoreos are worker machines — no agent
        // events, no iroh endpoint, just ssh. The probe up IS the sighting
        // (direct); probe down with no other signal reads down, not relay.
        let r = root("decide-worker-probe");
        let infra = r.join("infra-watch.json");
        let state_path = r.join("route-state.json");
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        let cfg: FleetConfig = toml::from_str("[[hosts]]\nname=\"dev\"\nssh=\"dev\"\n").unwrap();
        std::fs::write(&infra, "{\"dev\":\"up\"}").unwrap();
        assert_eq!(
            decide(&c, "dev", "flagship", &cfg, &infra, &state_path, 1000),
            "direct",
            "probe up, no agent, no iroh: the machine answered ssh"
        );
        std::fs::write(&infra, "{\"dev\":\"down\"}").unwrap();
        assert_eq!(
            decide(&c, "dev", "flagship", &cfg, &infra, &state_path, 1000),
            "down",
            "probe down and no signal anywhere: genuinely unreachable"
        );
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Two remote hosts with agent heartbeats (infra-watch: wr1 up, wr2
    /// down) and this machine by name in the config: `(ledger, cfg,
    /// infra-watch.json, route-state.json)` under one private root.
    fn table_fixture(tag: &str) -> (Connection, FleetConfig, PathBuf, PathBuf) {
        let r = root(tag);
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        for seat in ["wr1", "wr2"] {
            c.execute(
                "INSERT INTO events(seat, ts, head, open_count, dirty_count, kind) VALUES(?1, 990, 'x', 0, 0, 'heartbeat')",
                rusqlite::params![seat],
            )
            .unwrap();
        }
        let cfg: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"wr1\"\nssh=\"wr1\"\n[[hosts]]\nname=\"flagship\"\nssh=\"self\"\n[[hosts]]\nname=\"wr2\"\nssh=\"wr2\"\n",
        )
        .unwrap();
        let infra = r.join("infra-watch.json");
        std::fs::write(&infra, "{\"wr1\":\"up\",\"wr2\":\"down\"}").unwrap();
        let state = r.join("route-state.json");
        (c, cfg, infra, state)
    }

    #[test]
    fn table_answers_per_host_like_decide() {
        let (c, cfg, infra, state) = table_fixture("table-parity");
        let t = table(&c, &cfg, "flagship", &infra, &state, 1000);
        assert_eq!(t["wr1"], "direct");
        assert_eq!(t["wr2"], "relay");
        assert_eq!(t["flagship"], "local");
        // Both remote decisions landed in one write; local recorded nothing.
        let st = RouteState::load(&state);
        assert_eq!(entry(&st, "wr1"), Some(("direct".into(), 1000)));
        assert_eq!(entry(&st, "wr2"), Some(("relay".into(), 1000)));
        assert!(!st.hosts.contains_key("flagship"));
        // Infra flips for both hosts: held inside the window, lands after it —
        // and the per-host face says the same at every step.
        std::fs::write(&infra, "{\"wr1\":\"down\",\"wr2\":\"up\"}").unwrap();
        for (now, e1, e2) in [(1100, "direct", "relay"), (1300, "relay", "direct")] {
            let t = table(&c, &cfg, "flagship", &infra, &state, now);
            assert_eq!(
                (t["wr1"].as_str(), t["wr2"].as_str()),
                (e1, e2),
                "at {now}"
            );
            for h in ["wr1", "wr2", "flagship"] {
                assert_eq!(
                    decide(&c, h, "flagship", &cfg, &infra, &state, now),
                    t[h],
                    "{h} at {now}"
                );
            }
        }
        let st = RouteState::load(&state);
        assert_eq!(entry(&st, "wr1"), Some(("relay".into(), 1300)));
        assert_eq!(entry(&st, "wr2"), Some(("direct".into(), 1300)));
        let _ = std::fs::remove_dir_all(state.parent().unwrap());
    }

    #[test]
    fn a_fresh_iroh_stamp_counts_as_reachable() {
        let (c, cfg, infra, state) = table_fixture("iroh-stamp");
        // Not in infra-watch.json, no events of its own: only the
        // liveness stamp speaks for this host (cuihaitao, IROH-HB-CHT).
        let id = "f482ca246bc22ad828f8cd106a9008615919a9673a7fc564384169281bfe0ccd";
        store::iroh::endpoint_pin(&c, "wr3", id, 1000).unwrap();
        assert_eq!(
            decide(&c, "wr3", "flagship", &cfg, &infra, &state, 1000),
            "down",
            "pinned but never heard from"
        );
        store::iroh::endpoint_mark_seen(&c, "wr3", id, 990).unwrap();
        assert_eq!(decide(&c, "wr3", "flagship", &cfg, &infra, &state, 1000), "direct");
        let t = table(&c, &cfg, "flagship", &infra, &state, 1000);
        assert_eq!(t["wr1"], "direct", "the infra-watch path is unchanged");
        assert_eq!(t["wr2"], "relay");
        // The stamp ages out of the window: down again, held by nothing.
        let late = 990 + crate::iroh_face::AGENT_SEEN_WINDOW_SECS + 1;
        assert_eq!(
            decide(&c, "wr3", "flagship", &cfg, &infra, &state, late),
            "down"
        );
        let _ = std::fs::remove_dir_all(state.parent().unwrap());
    }

    #[test]
    fn table_rewrites_the_state_only_when_a_decision_lands() {
        let (c, cfg, infra, state) = table_fixture("table-write");
        table(&c, &cfg, "flagship", &infra, &state, 1000);
        let mtime = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        let first = mtime(&state);
        // Same facts 10 s later: nothing landed, file untouched.
        table(&c, &cfg, "flagship", &infra, &state, 1010);
        assert_eq!(mtime(&state), first);
        // One host flips inside the window: held, still untouched.
        std::fs::write(&infra, "{\"wr1\":\"down\",\"wr2\":\"down\"}").unwrap();
        table(&c, &cfg, "flagship", &infra, &state, 1100);
        assert_eq!(mtime(&state), first);
        // Past the window the flip lands: one rewrite carrying every host.
        table(&c, &cfg, "flagship", &infra, &state, 1300);
        assert!(mtime(&state) > first);
        let st = RouteState::load(&state);
        assert_eq!(entry(&st, "wr1"), Some(("relay".into(), 1300)));
        assert_eq!(entry(&st, "wr2"), Some(("relay".into(), 1000)), "an unchanged host keeps its since");
        let _ = std::fs::remove_dir_all(state.parent().unwrap());
    }
}
