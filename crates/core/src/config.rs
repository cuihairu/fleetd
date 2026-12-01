use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

/// A registered machine in the fleet.
#[derive(Debug, Clone, Deserialize)]
pub struct Host {
    pub name: String,
    /// SSH target alias (e.g. "imac", "openclaw") or "local" for this host.
    pub ssh: String,
    /// Maximum concurrent claude tasks this host can run.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// OS family for command selection: "linux" | "windows" | "macos".
    #[serde(default = "default_os")]
    pub os: String,
    /// Working directory where dispatched tasks run (per-repo checkout root).
    #[serde(default)]
    pub workdir: String,
    /// Scratch dir for task files and logs; cleaned periodically.
    #[serde(default)]
    pub scratch: String,
    /// Delete scratch entries older than this many hours (0 = never clean).
    #[serde(default)]
    pub cleanup_hours: u64,
    /// SSH jump host alias (2026-11-29 user order): when direct ZT/LAN paths
    /// flap, route through a stable bastion (e.g. jump="cuihaitao" reaches
    /// work-runner over its LAN at 0ms). Empty = direct connect.
    #[serde(default)]
    pub jump: String,
    /// iroh EndpointId this host is trusted under (IROH-007 pin source;
    /// public key, never a secret). Absent = this host pins nothing — the
    /// exec face admits nobody claiming its name.
    #[serde(default)]
    pub iroh_id: Option<String>,
}

fn default_max_concurrent() -> usize {
    4
}

fn default_os() -> String {
    "linux".into()
}

impl Host {
    /// Effective scratch dir: configured, else a per-host default.
    pub fn scratch_dir(&self) -> String {
        if !self.scratch.is_empty() {
            return self.scratch.clone();
        }
        match self.os.as_str() {
            "windows" => r"C:\Users\cui\fleetd".to_string(),
            _ => "/tmp/fleetd".to_string(),
        }
    }

    /// Effective workdir: configured, else the user's home.
    pub fn workdir_or_home(&self) -> String {
        if !self.workdir.is_empty() {
            return self.workdir.clone();
        }
        match self.os.as_str() {
            "windows" => r"C:\Users\cui".to_string(),
            _ => "~".to_string(),
        }
    }
}

/// The one place the fleet's HTTP port is named (CONFIG-URL-001). Serve
/// listens here unless `--port` / `--bind` / `[serve] bind` say otherwise;
/// the loopback self-probe, the Windows service args and the relaunch
/// script read this instead of spelling the number again.
pub const DEFAULT_PORT: u16 = 3790;

/// `"host:port"` as written in `[serve] bind` and `--bind`, or None when
/// there is no numeric port after the last colon (an IPv6 literal needs
/// brackets, as everywhere else).
pub fn parse_bind(b: &str) -> Option<(String, u16)> {
    b.rsplit_once(':')
        .and_then(|(h, p)| p.parse::<u16>().ok().map(|p| (h.to_string(), p)))
}

/// `[serve]` section — the flagship's listen face (FLEETD-DASHBOARD-001).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ServeCfg {
    /// Listen address "host:port" (e.g. "127.0.0.1:3790"). Absent = the
    /// historical loopback default; "0.0.0.0:3790" reaches the dashboard
    /// from the ZT net / LAN. Remote peers get GET-only route policy
    /// (writes stay loopback/token — the control plane is not web-exposed).
    #[serde(default)]
    pub bind: Option<String>,
}

/// `[loadguard]` section (LOADGUARD-001): system water-level thresholds
/// feeding the dispatch gate. Absent section = the spec defaults, so old
/// fleet.toml files need no edit to get the guard. Default is implemented
/// by hand (not derived) — a derived Default would hand out 0.0 thresholds,
/// i.e. a gate that freezes everything.
#[derive(Debug, Clone, Deserialize)]
pub struct LoadGuardCfg {
    #[serde(default = "lg_cpu_slow")]
    pub cpu_slow_pct: f64,
    #[serde(default = "lg_cpu_pause")]
    pub cpu_pause_pct: f64,
    #[serde(default = "lg_mem_pause")]
    pub mem_pause_pct: f64,
    #[serde(default = "lg_mem_alert")]
    pub mem_alert_pct: f64,
    #[serde(default = "lg_disk_frozen")]
    pub disk_frozen_pct: f64,
    #[serde(default = "lg_disk_alert")]
    pub disk_alert_pct: f64,
    #[serde(default = "lg_recover")]
    pub recover_below_pct: f64,
    #[serde(default = "lg_cpu_sustain")]
    pub cpu_sustain_secs: i64,
    #[serde(default = "lg_recover_sustain")]
    pub recover_sustain_secs: i64,
    #[serde(default = "lg_sample_max_age")]
    pub sample_max_age_secs: i64,
}

fn lg_cpu_slow() -> f64 { 85.0 }
fn lg_cpu_pause() -> f64 { 95.0 }
fn lg_mem_pause() -> f64 { 85.0 }
fn lg_mem_alert() -> f64 { 92.0 }
fn lg_disk_frozen() -> f64 { 90.0 }
fn lg_disk_alert() -> f64 { 95.0 }
fn lg_recover() -> f64 { 75.0 }
fn lg_cpu_sustain() -> i64 { 300 }
fn lg_recover_sustain() -> i64 { 600 }
fn lg_sample_max_age() -> i64 { 300 }

impl Default for LoadGuardCfg {
    fn default() -> Self {
        Self {
            cpu_slow_pct: lg_cpu_slow(),
            cpu_pause_pct: lg_cpu_pause(),
            mem_pause_pct: lg_mem_pause(),
            mem_alert_pct: lg_mem_alert(),
            disk_frozen_pct: lg_disk_frozen(),
            disk_alert_pct: lg_disk_alert(),
            recover_below_pct: lg_recover(),
            cpu_sustain_secs: lg_cpu_sustain(),
            recover_sustain_secs: lg_recover_sustain(),
            sample_max_age_secs: lg_sample_max_age(),
        }
    }
}

impl LoadGuardCfg {
    /// The pure gate face reads the same numbers — one conversion point.
    pub fn gate_config(&self) -> crate::loadgate::LoadGateConfig {
        crate::loadgate::LoadGateConfig {
            cpu_slow_pct: self.cpu_slow_pct,
            cpu_pause_pct: self.cpu_pause_pct,
            mem_pause_pct: self.mem_pause_pct,
            mem_alert_pct: self.mem_alert_pct,
            disk_frozen_pct: self.disk_frozen_pct,
            disk_alert_pct: self.disk_alert_pct,
            recover_below_pct: self.recover_below_pct,
            cpu_sustain_secs: self.cpu_sustain_secs,
            recover_sustain_secs: self.recover_sustain_secs,
            sample_max_age_secs: self.sample_max_age_secs,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct FleetConfig {
    /// Legacy face: one host = one implicit claude executor. Kept for
    /// backward compatibility; `workers` supersedes it (worker-design.md).
    pub hosts: Vec<Host>,
    /// New face: capability-declared workers (2026-11-27 worker-design.md).
    /// Empty = derive from `hosts` (each host becomes one worker with a
    /// single claude executor), so old configs keep working unchanged.
    #[serde(default)]
    pub workers: Vec<Worker>,
    /// Optional `[serve]` section; absent = loopback default bind.
    #[serde(default)]
    pub serve: ServeCfg,
    /// Optional `[loadguard]` section; absent = spec defaults.
    #[serde(default)]
    pub loadguard: LoadGuardCfg,
    /// Optional `[update]` section (SELFUPDATE-001b); absent = the built-in
    /// ship list.
    #[serde(default)]
    pub update: UpdateCfg,
}

/// `[update]` section (SELFUPDATE-001b): the ships `fleetd update --all`
/// walks, in that order — `local` first (rebuild + restart), then the linux
/// ships (scp + swap), then the windows ships (CI artifact). Absent section
/// = the built-in three, so old fleet.toml files need no edit; an empty list
/// is treated the same way by `selfupdate::update_hosts`.
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateCfg {
    /// Host names in update order. Shape routing is by the host's `os` in
    /// `[[hosts]]` (`local` is always this box; the legacy name `imac` is
    /// windows when the config says nothing).
    #[serde(default = "update_hosts_default")]
    pub hosts: Vec<String>,
}

fn update_hosts_default() -> Vec<String> {
    ["local", "work-runner", "imac"].iter().map(|s| s.to_string()).collect()
}

impl Default for UpdateCfg {
    fn default() -> Self {
        Self { hosts: update_hosts_default() }
    }
}

/// One declared executor on a worker: a dispatchable capability with its
/// own concurrency budget.
#[derive(Debug, Clone, Deserialize)]
pub struct ExecutorCfg {
    /// claude | codex | opencode | shell | ahk-ui | …
    pub kind: String,
    #[serde(default = "default_executor_concurrency")]
    pub max_concurrent: usize,
    #[serde(default)]
    pub workdir: String,
}

fn default_executor_concurrency() -> usize {
    1
}

/// A worker node: a machine (or logical execution site) with declared
/// capabilities. `channel` routes dispatches: "local", "ssh:<alias>" or
/// "agent" (relay F2 pull; lands with the heartbeat face).
#[derive(Debug, Clone, Deserialize)]
pub struct Worker {
    pub name: String,
    #[serde(default = "default_channel")]
    pub channel: String,
    pub executors: Vec<ExecutorCfg>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_os")]
    pub os: String,
}

fn default_channel() -> String {
    "local".to_string()
}

impl Worker {
    /// Total concurrent capacity across executors (aggregation view).
    pub fn max_concurrent(&self) -> usize {
        self.executors.iter().map(|e| e.max_concurrent).sum()
    }

    /// Does this worker declare `kind` capability?
    pub fn has_executor(&self, kind: &str) -> bool {
        self.executors.iter().any(|e| e.kind == kind)
    }

    /// Derive workers from the legacy hosts list: one worker per host with
    /// a single claude executor. Tags carry the OS so `--requires linux`
    /// keeps working.
    pub fn from_hosts(hosts: &[Host]) -> Vec<Worker> {
        hosts
            .iter()
            .map(|h| Worker {
                name: h.name.clone(),
                channel: if h.ssh == "local" {
                    "local".into()
                } else {
                    format!("ssh:{}", h.ssh)
                },
                executors: vec![ExecutorCfg {
                    kind: "claude".into(),
                    max_concurrent: h.max_concurrent,
                    workdir: h.workdir.clone(),
                }],
                tags: vec![h.os.clone()],
                os: h.os.clone(),
            })
            .collect()
    }
}

impl FleetConfig {
    /// Load from default path ~/.hermes/fleet.toml or an explicit path.
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let p = path.unwrap_or_else(|| {
            dirs::home_dir()
                .expect("home dir")
                .join(".hermes")
                .join("fleet.toml")
        });
        let raw =
            fs::read_to_string(&p).map_err(|e| anyhow::anyhow!("read {}: {}", p.display(), e))?;
        let cfg: FleetConfig =
            toml::from_str(&raw).map_err(|e| anyhow::anyhow!("parse {}: {}", p.display(), e))?;
        if cfg.hosts.is_empty() {
            anyhow::bail!("no hosts in {}", p.display());
        }
        Ok(cfg)
    }

    /// All workers: declared `workers` if present, else derived from legacy
    /// `hosts` (one claude executor per host). Never empty on valid config.
    pub fn workers(&self) -> Vec<Worker> {
        if self.workers.is_empty() {
            Worker::from_hosts(&self.hosts)
        } else {
            self.workers.clone()
        }
    }

    /// Least-loaded host with remaining capacity, among the candidates the
    /// caller offers (the `running` list). FLEETD-WORKDIR-001 fix: a host
    /// ABSENT from `running` is ineligible — the dispatch gate expresses
    /// "never dispatch here" by omission, and treating an absent host as
    /// zero-load re-admitted gated hosts and re-admitted unreachable ones.
    /// load = running / max_concurrent; pick min load among those with
    /// running < max.
    pub fn pick(&self, running: &[(String, usize)]) -> Option<Host> {
        let mut best: Option<(f32, Host)> = None;
        for (name, cur) in running {
            let h = match self.hosts.iter().find(|h| &h.name == name) {
                Some(h) => h,
                None => continue, // not a configured host; ignore
            };
            if cur >= &h.max_concurrent {
                continue; // at capacity
            }
            let load = if h.max_concurrent == 0 {
                f32::MAX
            } else {
                *cur as f32 / h.max_concurrent as f32
            };
            match &best {
                Some((bl, _)) if *bl <= load => {}
                _ => best = Some((load, h.clone())),
            }
        }
        best.map(|(_, h)| h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, max_concurrent: usize, os: &str) -> Host {
        Host {
            name: name.into(),
            ssh: name.into(),
            max_concurrent,
            os: os.into(),
            workdir: String::new(),
            scratch: String::new(),
            cleanup_hours: 0,
            jump: String::new(),
            iroh_id: None,
        }
    }

    fn cfg(hosts: Vec<Host>) -> FleetConfig {
        FleetConfig {
            hosts,
            workers: Vec::new(),
            serve: ServeCfg::default(),
            loadguard: LoadGuardCfg::default(),
            update: UpdateCfg::default(),
        }
    }

    #[test]
    fn update_section_overrides_the_ship_list_or_keeps_the_default() {
        // Absent section: the built-in three, in update order.
        let c: FleetConfig = toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();
        assert_eq!(c.update.hosts, ["local", "work-runner", "imac"]);
        // A fleet with other ships overrides the list.
        let c: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"dev\"\nssh=\"dev\"\nos=\"windows\"\n\n[update]\nhosts=[\"local\", \"dev\"]\n",
        )
        .unwrap();
        assert_eq!(c.update.hosts, ["local", "dev"]);
        assert_eq!(c.hosts[0].os, "windows");
        // An empty list is not "update nothing": it falls back too.
        let c: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[update]\nhosts=[]\n",
        )
        .unwrap();
        assert_eq!(UpdateCfg::default().hosts, ["local", "work-runner", "imac"]);
        assert!(c.update.hosts.is_empty(), "serde keeps what was written; update_hosts() applies the fallback");
    }

    #[test]
    fn picks_least_loaded() {
        let c = cfg(vec![host("a", 4, "linux"), host("b", 4, "linux")]);
        let running = vec![("a".into(), 1), ("b".into(), 2)];
        assert_eq!(c.pick(&running).unwrap().name, "a");
    }

    #[test]
    fn skips_at_capacity() {
        let c = cfg(vec![host("a", 1, "linux"), host("b", 4, "linux")]);
        let running = vec![("a".into(), 1), ("b".into(), 0)];
        assert_eq!(c.pick(&running).unwrap().name, "b");
    }

    #[test]
    fn none_when_full() {
        let c = cfg(vec![host("a", 1, "linux"), host("b", 1, "linux")]);
        let running = vec![("a".into(), 1), ("b".into(), 1)];
        assert!(c.pick(&running).is_none());
    }

    #[test]
    fn zero_running_picks_first() {
        let c = cfg(vec![host("a", 2, "linux"), host("b", 2, "linux")]);
        assert_eq!(
            c.pick(&[("a".into(), 0), ("b".into(), 0)]).unwrap().name,
            "a"
        );
    }

    /// FLEETD-WORKDIR-001 regression: a host absent from `running` is NOT a
    /// zero-load freebie. The dispatch gate (falcon incident) withholds
    /// gated hosts from the candidate list; pick must never re-admit them
    /// by defaulting their load to 0 (live acceptance hit exactly this:
    /// gated imac got picked because it was missing from the list).
    #[test]
    fn absent_host_is_ineligible_not_zero_load() {
        let c = cfg(vec![host("local", 4, "linux"), host("imac", 4, "windows")]);
        // imac gated/unreachable -> only local offered, even mid-task
        let running = vec![("local".into(), 3)];
        assert_eq!(c.pick(&running).unwrap().name, "local");
        // nothing offered -> nothing picked
        assert!(c.pick(&[]).is_none());
        // a name that is not a configured host is ignored, not fatal
        assert!(c.pick(&[("ghost".into(), 0)]).is_none());
    }

    #[test]
    fn loadguard_defaults_when_section_absent() {
        let c: FleetConfig = toml::from_str(
            r#"
[[hosts]]
name = "l"
ssh = "local"
"#,
        )
        .unwrap();
        assert_eq!(c.loadguard.disk_frozen_pct, 90.0);
        assert_eq!(c.loadguard.cpu_sustain_secs, 300);
    }

    #[test]
    fn loadguard_section_overrides() {
        let c: FleetConfig = toml::from_str(
            r#"
[[hosts]]
name = "l"
ssh = "local"
[loadguard]
disk_frozen_pct = 65.0
cpu_sustain_secs = 60
"#,
        )
        .unwrap();
        assert_eq!(c.loadguard.disk_frozen_pct, 65.0);
        assert_eq!(c.loadguard.cpu_sustain_secs, 60);
        // untouched fields keep spec defaults
        assert_eq!(c.loadguard.mem_alert_pct, 92.0);
        let g = c.loadguard.gate_config();
        assert_eq!(g.disk_frozen_pct, 65.0);
    }

    #[test]
    fn windows_default_scratch() {
        assert_eq!(
            host("w", 1, "windows").scratch_dir(),
            r"C:\Users\cui\fleetd"
        );
        assert_eq!(host("l", 1, "linux").scratch_dir(), "/tmp/fleetd");
    }

    #[test]
    fn explicit_scratch_wins() {
        let mut h = host("w", 1, "windows");
        h.scratch = r"D:\scratch".into();
        assert_eq!(h.scratch_dir(), r"D:\scratch");
    }

    #[test]
    fn workers_derive_from_legacy_hosts() {
        let c = cfg(vec![host("dev", 4, "linux")]);
        let ws = c.workers();
        assert_eq!(ws.len(), 1);
        assert_eq!(ws[0].name, "dev");
        assert_eq!(ws[0].channel, "ssh:dev"); // host() helper sets ssh=name
        assert!(ws[0].has_executor("claude"));
        assert!(!ws[0].has_executor("shell"));
        assert_eq!(ws[0].max_concurrent(), 4);
    }

    #[test]
    fn declared_workers_win_over_hosts() {
        let cfg: FleetConfig = toml::from_str(
            r#"
[[hosts]]
name = "legacy"
ssh = "local"
[[workers]]
name = "w1"
channel = "ssh:imac"
os = "windows"
executors = [
  { kind = "claude", max_concurrent = 2 },
  { kind = "shell", max_concurrent = 8 },
]
tags = ["desktop"]
"#,
        )
        .unwrap();
        let ws = cfg.workers();
        assert_eq!(ws.len(), 1); // declared workers replace derived ones
        assert_eq!(ws[0].name, "w1");
        assert!(ws[0].has_executor("shell"));
        assert_eq!(ws[0].max_concurrent(), 10);
    }

    #[test]
    fn parse_bind_reads_host_port_and_refuses_the_rest() {
        assert_eq!(
            parse_bind("0.0.0.0:3790"),
            Some(("0.0.0.0".to_string(), DEFAULT_PORT))
        );
        assert_eq!(parse_bind("[::]:4000"), Some(("[::]".to_string(), 4000)));
        assert_eq!(parse_bind("127.0.0.1"), None);
        assert_eq!(parse_bind("host:port"), None);
        assert_eq!(parse_bind(":70000"), None);
        assert_eq!(parse_bind(""), None);
    }
}
