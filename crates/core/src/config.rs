use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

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
    /// Repos this host carries checkouts for (REPO-BIND-001). A seat
    /// launches in `<workdir>/<repo>`; a host not bound to the job's repo
    /// has no such checkout, so dispatch refuses the job instead of
    /// spawning the agent in a foreign or missing directory. Accepts a
    /// single string or a list. Empty = unbound: the host takes any repo
    /// (binding is opt-in; legacy configs keep flowing untouched).
    #[serde(default, deserialize_with = "string_or_vec")]
    pub repo: Vec<String>,
}

/// fleet.toml ergonomics for `[[hosts]]`: `repo = "fleetd"` (the common
/// one-checkout host) and `repo = ["fleetd", "kode"]` (multi-repo hosts)
/// both parse into the same Vec<String>.
fn string_or_vec<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct StringOrVec;
    impl<'de> serde::de::Visitor<'de> for StringOrVec {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a repo name or a list of repo names")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Vec<String>, E> {
            Ok(vec![v.to_string()])
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Vec<String>, A::Error> {
            let mut out = Vec::new();
            while let Some(s) = seq.next_element::<String>()? {
                out.push(s);
            }
            Ok(out)
        }
    }
    d.deserialize_any(StringOrVec)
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

    /// REPO-BIND-001: is this host bound to the job's repo? An unbound
    /// (empty) host accepts anything — binding is opt-in, legacy configs
    /// keep flowing.
    pub fn accepts_repo(&self, repo: &str) -> bool {
        self.repo.is_empty() || self.repo.iter().any(|r| r == repo)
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

fn lg_cpu_slow() -> f64 {
    85.0
}
fn lg_cpu_pause() -> f64 {
    95.0
}
fn lg_mem_pause() -> f64 {
    85.0
}
fn lg_mem_alert() -> f64 {
    92.0
}
fn lg_disk_frozen() -> f64 {
    90.0
}
fn lg_disk_alert() -> f64 {
    95.0
}
fn lg_recover() -> f64 {
    75.0
}
fn lg_cpu_sustain() -> i64 {
    300
}
fn lg_recover_sustain() -> i64 {
    600
}
fn lg_sample_max_age() -> i64 {
    300
}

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
    /// Defaults to empty so a file that carries only the `[ship]`/`[fleet]`
    /// topology sections parses (as an unusable config, see `load_file`)
    /// instead of failing the whole default-path fallback.
    #[serde(default)]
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
    /// Optional `[flagship]` section (CLI-002); absent = this box executes
    /// like any other host.
    #[serde(default)]
    pub flagship: FlagshipCfg,
    /// Optional `[tools-config]` section (TOOLS-CONFIG-001): per-agent
    /// config the fleet pushes onto every host it manages (`tools
    /// configure`, and auto-config right after a successful install).
    #[serde(default, rename = "tools-config")]
    pub tools_config: ToolsCfg,
}

/// TOOLS-CONFIG-001: operator-owned agent config tables. fleetd is the
/// transport, not the author: the tables render verbatim into each
/// agent's native file (claude → JSON at ~/.claude/settings.json, codex →
/// TOML at ~/.codex/config.toml). Credential-looking keys are masked in
/// any log or summary output — values never land in logs (mcp::tools).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ToolsCfg {
    /// Renders to `~/.claude/settings.json` (JSON).
    #[serde(default)]
    pub claude: Option<toml::Table>,
    /// Renders to `~/.codex/config.toml` (TOML verbatim).
    #[serde(default)]
    pub codex: Option<toml::Table>,
}

/// `[flagship]` section (CLI-002): the pure control plane switch. With
/// `agent_enabled = false` the flagship only schedules — dispatch never
/// targets this box's own `[[hosts]]` entry, so no agent process starts
/// here. `fleetd serve --no-agent` and `FLEETD_NO_AGENT=1` say the same
/// thing without a file (see `agent_enabled` for the precedence).
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct FlagshipCfg {
    #[serde(default = "default_true")]
    pub agent_enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for FlagshipCfg {
    fn default() -> Self {
        Self {
            agent_enabled: true,
        }
    }
}

/// Process-wide override set by `fleetd serve --no-agent` (and `--agent`,
/// for symmetry): 0 = unset, 1 = enabled, 2 = disabled.
static AGENT_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Set the process-wide switch (`None` clears it).
pub fn set_agent_enabled(enabled: Option<bool>) {
    let v = match enabled {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    };
    AGENT_OVERRIDE.store(v, std::sync::atomic::Ordering::Relaxed);
}

fn agent_override() -> Option<bool> {
    match AGENT_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Does this box execute agent work? Precedence: the `--no-agent` flag,
/// then `FLEETD_NO_AGENT` (1/true/off), then `[flagship] agent_enabled`
/// in fleet.toml, then yes. The config read is best effort — a missing or
/// broken fleet.toml must not turn the switch by accident.
pub fn agent_enabled() -> bool {
    resolve_agent_enabled(
        agent_override(),
        std::env::var("FLEETD_NO_AGENT").ok().as_deref(),
        FleetConfig::load(None)
            .ok()
            .map(|c| c.flagship.agent_enabled),
    )
}

/// The precedence as a pure function (tests pass every layer explicitly).
pub fn resolve_agent_enabled(
    override_: Option<bool>,
    env: Option<&str>,
    file: Option<bool>,
) -> bool {
    if let Some(v) = override_ {
        return v;
    }
    if let Some(raw) = env {
        let raw = raw.trim().to_ascii_lowercase();
        if raw == "1" || raw == "true" || raw == "off" || raw == "no" || raw == "disabled" {
            return false;
        }
        if raw == "0" || raw == "false" || raw == "on" || raw == "yes" || raw == "enabled" {
            return true;
        }
    }
    file.unwrap_or(true)
}

/// Is `host` this box's own `[[hosts]]` entry? Two spellings count: the
/// `ssh = "local"` convention, and a name equal to `FLEETD_SELF_HOST`
/// (the fleet's name for this machine, set on every ship since
/// IROH-HB-CHT; unset means the legacy name `local`).
pub fn host_is_local(host: &Host, self_host: &str) -> bool {
    host.ssh == "local" || host.name == self_host
}

/// The entries a pure control plane must never dispatch to (empty when
/// agents run here): its own `[[hosts]]` entry, plus any explicit
/// `[[workers]]` on the `local` channel (the machine-plane route picks
/// workers by name, so the gate has to name them too).
pub fn hosts_skipped_without_agent(
    cfg: &FleetConfig,
    enabled: bool,
    self_host: &str,
) -> Vec<String> {
    if enabled {
        return Vec::new();
    }
    let mut skipped: Vec<String> = cfg
        .hosts
        .iter()
        .filter(|h| host_is_local(h, self_host))
        .map(|h| h.name.clone())
        .collect();
    for w in &cfg.workers {
        if w.channel == "local" && !skipped.contains(&w.name) {
            skipped.push(w.name.clone());
        }
    }
    skipped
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
    /// A credential reference `IDENTITY/ITEM/FIELD` for the GitHub token the
    /// update face hands to its `gh` children as `GITHUB_TOKEN` (VAULT-001;
    /// D10 reserved this hook). Resolved through the credential seam at run
    /// time, never stored. Unset = the box's own gh login.
    #[serde(default)]
    pub token_ref: Option<String>,
}

fn update_hosts_default() -> Vec<String> {
    ["local", "work-runner", "imac"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

impl Default for UpdateCfg {
    fn default() -> Self {
        Self {
            hosts: update_hosts_default(),
            token_ref: None,
        }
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
    /// Load from the default location or an explicit path. Use
    /// `load_with_source` when the caller shows the user which file was read.
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        Self::load_with_source(path).map(|(cfg, _)| cfg)
    }

    /// `load`, plus the path that was actually read.
    ///
    /// The default is a two-level fallback (user order 2026-12-01: fleetd
    /// has nothing to do with hermes, its config does not belong under
    /// `~/.hermes`): `~/.fleetd/fleet.toml` first, then the legacy
    /// `~/.hermes/fleet.toml`, so a ship that upgrades keeps its config
    /// with no manual step. A candidate that parses but carries no hosts is
    /// skipped rather than fatal — `~/.fleetd/fleet.toml` also holds the
    /// `[ship]`/`[fleet]` topology sections and may exist as a stub before
    /// the fleet config is moved there. A candidate that fails to parse or
    /// read is an error: a broken file is never silently bypassed.
    pub fn load_with_source(path: Option<PathBuf>) -> anyhow::Result<(Self, PathBuf)> {
        match path {
            Some(p) => Self::load_file(&p).map(|cfg| (cfg, p)),
            None => Self::load_first_usable(&crate::paths::config_paths()),
        }
    }

    /// First usable config among `candidates`, in order, with its path.
    pub fn load_first_usable(candidates: &[PathBuf]) -> anyhow::Result<(Self, PathBuf)> {
        let mut no_hosts = None;
        for p in candidates {
            if !p.exists() {
                continue;
            }
            let cfg = Self::parse_file(p)?;
            if cfg.hosts.is_empty() {
                no_hosts = Some(anyhow::anyhow!("no hosts in {}", p.display()));
                continue;
            }
            return Ok((cfg, p.clone()));
        }
        match no_hosts {
            Some(e) => Err(e),
            None => anyhow::bail!(
                "config not found: tried {}",
                candidates
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Read and parse one file. Fails on a read/parse error or when the
    /// file declares no hosts (a topology-only file is not a fleet config).
    pub fn load_file(p: &Path) -> anyhow::Result<Self> {
        let cfg = Self::parse_file(p)?;
        if cfg.hosts.is_empty() {
            anyhow::bail!("no hosts in {}", p.display());
        }
        Ok(cfg)
    }

    /// Read and parse one file; the hosts check is the caller's.
    fn parse_file(p: &Path) -> anyhow::Result<Self> {
        let raw =
            fs::read_to_string(p).map_err(|e| anyhow::anyhow!("read {}: {}", p.display(), e))?;
        toml::from_str(&raw).map_err(|e| anyhow::anyhow!("parse {}: {}", p.display(), e))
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
            repo: Vec::new(),
        }
    }

    #[test]
    fn repo_binding_parses_string_list_and_absent() {
        // Single string (the common one-checkout host).
        let c: FleetConfig =
            toml::from_str("[[hosts]]\nname = 'a'\nssh = 'local'\nrepo = 'fleetd'\n").unwrap();
        assert_eq!(c.hosts[0].repo, vec!["fleetd".to_string()]);
        // List (multi-repo hosts).
        let c: FleetConfig =
            toml::from_str("[[hosts]]\nname = 'b'\nssh = 'local'\nrepo = ['fleetd', 'kode']\n")
                .unwrap();
        assert_eq!(
            c.hosts[0].repo,
            vec!["fleetd".to_string(), "kode".to_string()]
        );
        // Absent = unbound: takes any repo.
        let c: FleetConfig = toml::from_str("[[hosts]]\nname = 'c'\nssh = 'local'\n").unwrap();
        assert!(c.hosts[0].repo.is_empty());
        assert!(c.hosts[0].accepts_repo("anything"));
        // accepts_repo: bound hosts admit their own and refuse others.
        let mut h = host("d", 1, "linux");
        h.repo = vec!["fleetd".to_string()];
        assert!(h.accepts_repo("fleetd"));
        assert!(!h.accepts_repo("kode"));
    }

    fn cfg(hosts: Vec<Host>) -> FleetConfig {
        FleetConfig {
            hosts,
            workers: Vec::new(),
            serve: ServeCfg::default(),
            loadguard: LoadGuardCfg::default(),
            update: UpdateCfg::default(),
            flagship: FlagshipCfg::default(),
            tools_config: ToolsCfg::default(),
        }
    }

    #[test]
    fn tools_config_section_parses_per_agent_tables() {
        // Both agent tables, nested env table included.
        let c: FleetConfig = toml::from_str(
            "[tools-config.claude]\nmodel = 'opus'\n\n\
             [tools-config.claude.env]\nCLAUDE_CODE_MAX_TOKENS = '8192'\n\n\
             [tools-config.codex]\nmodel = 'gpt-5.2'\n",
        )
        .unwrap();
        let claude = c.tools_config.claude.as_ref().unwrap();
        assert_eq!(claude["model"].as_str(), Some("opus"));
        assert_eq!(
            claude["env"]["CLAUDE_CODE_MAX_TOKENS"].as_str(),
            Some("8192")
        );
        assert_eq!(
            c.tools_config.codex.as_ref().unwrap()["model"].as_str(),
            Some("gpt-5.2")
        );
        // Absent section: defaults (both None) — old fleet.toml files keep
        // parsing untouched.
        let c: FleetConfig = toml::from_str("[[hosts]]\nname = 'a'\nssh = 'local'\n").unwrap();
        assert!(c.tools_config.claude.is_none());
        assert!(c.tools_config.codex.is_none());
    }

    #[test]
    fn flagship_section_switches_the_control_plane_off_and_absent_keeps_it_on() {
        // Absent section: this box executes like any other host.
        let c: FleetConfig = toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();
        assert!(c.flagship.agent_enabled);
        // The switch, by file.
        let c: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[flagship]\nagent_enabled=false\n",
        )
        .unwrap();
        assert!(!c.flagship.agent_enabled);
    }

    #[test]
    fn agent_enabled_resolves_flag_env_file_in_that_order() {
        // Nothing said: on.
        assert!(resolve_agent_enabled(None, None, None));
        assert!(!resolve_agent_enabled(None, None, Some(false)));
        // The file says off, the env says on: the env wins.
        assert!(resolve_agent_enabled(None, Some("0"), Some(false)));
        assert!(!resolve_agent_enabled(None, Some("off"), None));
        assert!(!resolve_agent_enabled(None, Some("1"), Some(true)));
        // Junk in the env falls through to the file.
        assert!(!resolve_agent_enabled(None, Some("maybe"), Some(false)));
        // The flag beats both.
        assert!(resolve_agent_enabled(Some(true), Some("1"), Some(false)));
        assert!(!resolve_agent_enabled(Some(false), Some("0"), Some(true)));
    }

    #[test]
    fn hosts_skipped_without_agent_are_the_local_entry_only_when_disabled() {
        let local = Host {
            ssh: "local".into(),
            ..host("coding", 4, "linux")
        };
        let mut c = cfg(vec![
            local,
            host("work-runner", 2, "linux"),
            host("imac", 2, "windows"),
        ]);
        assert!(hosts_skipped_without_agent(&c, true, "coding").is_empty());
        // ssh = "local" names this box however the entry is called.
        assert_eq!(hosts_skipped_without_agent(&c, false, "nobody"), ["coding"]);
        // FLEETD_SELF_HOST names it too when the entry does not say "local".
        c.hosts[0].ssh = "coding".into();
        assert!(hosts_skipped_without_agent(&c, false, "nobody").is_empty());
        assert_eq!(hosts_skipped_without_agent(&c, false, "coding"), ["coding"]);
        // An explicit local-channel worker is this box under another name.
        c.hosts[0].ssh = "coding".into();
        c.workers = vec![Worker::from_hosts(&[host("coding", 4, "linux")]).remove(0)];
        c.workers[0].channel = "local".into();
        c.workers[0].name = "box".into();
        assert_eq!(hosts_skipped_without_agent(&c, false, "nobody"), ["box"]);
        let mut skipped = hosts_skipped_without_agent(&c, false, "coding");
        skipped.sort();
        assert_eq!(skipped, ["box", "coding"]);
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
        let c: FleetConfig =
            toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[update]\nhosts=[]\n").unwrap();
        assert_eq!(UpdateCfg::default().hosts, ["local", "work-runner", "imac"]);
        assert!(
            c.update.hosts.is_empty(),
            "serde keeps what was written; update_hosts() applies the fallback"
        );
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

    /// host_is_local recognizes both spellings of "this box": the
    /// `ssh = "local"` sentinel and a name equal to the fleet's name for
    /// the machine. The usual fleet shape is name=<self>, ssh=<hostname
    /// alias>, so the name spelling is the one that actually fires in
    /// production — a raw `ssh == "local"` check (the stream-dispatch
    /// gate had this bug until 2026-12-07) strands every stream ticket.
    #[test]
    fn host_is_local_matches_both_spellings() {
        let mut sentinel = host("local", 4, "linux");
        sentinel.ssh = "local".into();
        assert!(host_is_local(&sentinel, "coding"));
        // The real shape: name matches self, ssh is a hostname alias.
        assert!(host_is_local(&host("coding", 8, "linux"), "coding"));
        // A different host is never local, under either spelling.
        assert!(!host_is_local(&host("imac", 40, "windows"), "coding"));
        assert!(!host_is_local(&host("coding", 8, "linux"), "imac"));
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

    // --- default-path fallback (2026-12-01: ~/.fleetd first, ~/.hermes legacy) ---

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-cfg-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const REAL: &str = "[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[serve]\nbind=\"0.0.0.0:3790\"\n";
    const STUB: &str = "[ship]\nname = \"coding\"\n\n[fleet]\nhub = true\n";

    #[test]
    fn default_candidates_in_order_new_then_legacy() {
        let home = scratch("order");
        let paths = crate::paths::config_paths_under(&home);
        assert_eq!(
            paths,
            vec![
                home.join(".fleetd/fleet.toml"),
                home.join(".hermes/fleet.toml")
            ]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn topology_stub_first_is_skipped_for_the_legacy_config() {
        // The flagship's pre-migration state: ~/.fleetd/fleet.toml holds only
        // the [ship]/[fleet] topology, the fleet config is still in ~/.hermes.
        let home = scratch("stub");
        std::fs::create_dir_all(home.join(".fleetd")).unwrap();
        std::fs::create_dir_all(home.join(".hermes")).unwrap();
        std::fs::write(home.join(".fleetd/fleet.toml"), STUB).unwrap();
        std::fs::write(home.join(".hermes/fleet.toml"), REAL).unwrap();
        let (cfg, used) =
            FleetConfig::load_first_usable(&crate::paths::config_paths_under(&home)).unwrap();
        assert_eq!(used, home.join(".hermes/fleet.toml"));
        assert_eq!(cfg.hosts[0].name, "wr");
        assert_eq!(cfg.serve.bind.as_deref(), Some("0.0.0.0:3790"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn migrated_file_wins_and_tolerates_the_topology_sections() {
        // After the move: one file in ~/.fleetd carrying [ship]/[fleet] too.
        let home = scratch("moved");
        std::fs::create_dir_all(home.join(".fleetd")).unwrap();
        std::fs::create_dir_all(home.join(".hermes")).unwrap();
        std::fs::write(home.join(".fleetd/fleet.toml"), format!("{REAL}{STUB}")).unwrap();
        std::fs::write(home.join(".hermes/fleet.toml"), REAL).unwrap();
        let (cfg, used) =
            FleetConfig::load_first_usable(&crate::paths::config_paths_under(&home)).unwrap();
        assert_eq!(used, home.join(".fleetd/fleet.toml"));
        assert_eq!(cfg.hosts.len(), 1);
        assert_eq!(cfg.serve.bind.as_deref(), Some("0.0.0.0:3790"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn only_legacy_config_still_loads() {
        let home = scratch("legacy-only");
        std::fs::create_dir_all(home.join(".hermes")).unwrap();
        std::fs::write(home.join(".hermes/fleet.toml"), REAL).unwrap();
        let (cfg, used) =
            FleetConfig::load_first_usable(&crate::paths::config_paths_under(&home)).unwrap();
        assert_eq!(used, home.join(".hermes/fleet.toml"));
        assert_eq!(cfg.hosts[0].name, "wr");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn explicit_path_is_exact_no_fallback() {
        let home = scratch("explicit");
        std::fs::create_dir_all(home.join("elsewhere")).unwrap();
        let p = home.join("elsewhere/fleet.toml");
        std::fs::write(&p, REAL).unwrap();
        std::fs::create_dir_all(home.join(".hermes")).unwrap();
        std::fs::write(home.join(".hermes/fleet.toml"), REAL).unwrap();
        let (cfg, used) = FleetConfig::load_with_source(Some(p.clone())).unwrap();
        assert_eq!(used, p);
        assert_eq!(cfg.hosts.len(), 1);
        let err = FleetConfig::load(Some(home.join("missing.toml"))).unwrap_err();
        assert!(err.to_string().contains("missing.toml"), "{err}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn broken_new_file_is_an_error_not_a_silent_fallback() {
        let home = scratch("broken");
        std::fs::create_dir_all(home.join(".fleetd")).unwrap();
        std::fs::create_dir_all(home.join(".hermes")).unwrap();
        std::fs::write(home.join(".fleetd/fleet.toml"), "[[hosts]\n").unwrap();
        std::fs::write(home.join(".hermes/fleet.toml"), REAL).unwrap();
        let err = FleetConfig::load_first_usable(&crate::paths::config_paths_under(&home))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("parse") && err.contains(".fleetd/fleet.toml"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn no_config_anywhere_names_both_candidates() {
        let home = scratch("none");
        let err = FleetConfig::load_first_usable(&crate::paths::config_paths_under(&home))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("config not found")
                && err.contains(".fleetd/fleet.toml")
                && err.contains(".hermes/fleet.toml"),
            "{err}"
        );
        // A stub alone is not a fleet config either.
        std::fs::create_dir_all(home.join(".fleetd")).unwrap();
        std::fs::write(home.join(".fleetd/fleet.toml"), STUB).unwrap();
        let err = FleetConfig::load_first_usable(&crate::paths::config_paths_under(&home))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no hosts"), "{err}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn load_file_reads_one_file_and_names_a_missing_one() {
        let home = scratch("loadfile");
        let p = home.join("x.toml");
        std::fs::write(&p, REAL).unwrap();
        assert_eq!(FleetConfig::load_file(p.as_path()).unwrap().hosts.len(), 1);
        let err = FleetConfig::load_file(Path::new("/nonexistent/fleet.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("read /nonexistent/fleet.toml"), "{err}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn update_token_ref_is_optional_and_a_plain_string() {
        // VAULT-001: absent → None (the box's own gh login); present → the
        // reference verbatim; the default struct agrees with the absent case.
        let c: FleetConfig = toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n").unwrap();
        assert!(c.update.token_ref.is_none());
        assert!(UpdateCfg::default().token_ref.is_none());
        let c: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[update]\nhosts=[\"local\"]\ntoken_ref=\"fleet/github/token\"\n",
        )
        .unwrap();
        assert_eq!(c.update.hosts, ["local"]);
        assert_eq!(c.update.token_ref.as_deref(), Some("fleet/github/token"));
    }
}
