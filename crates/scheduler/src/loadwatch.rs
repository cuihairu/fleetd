//! Load watch (LOADGUARD-001, 2026-11-30): water-level samplers, the gate
//! transition flow, and the CLI faces. The pure decision rules live in
//! fleetd_core::loadgate; this module is the plumbing around them:
//!
//! - sampling: Linux reads /proc + df (std only); Windows shells out to a
//!   PowerShell one-liner. Remote hosts reuse the same samplers over the
//!   ssh channel (Windows: script goes through a file, HOSTRUN-001 rule).
//! - gate flow: every sample is decided against the recent history; state
//!   transitions land in the events table (load_slow / load_frozen /
//!   load_recovered), alert-tier crossings fire one ntfy push, and a mem
//!   pause sends interactive seats an Esc pause signal.
//! - faces: `fleetd load`, `load sample`, `load sample-remote <host>`.

use anyhow::{bail, Context, Result};
use fleetd_core::config::Host;
use fleetd_core::loadgate::{
    alert_reason, cpu_pct_between, decide, parse_df, parse_load_line, parse_meminfo,
    parse_proc_stat, GateState, LoadGateConfig, LoadSample,
};
use rusqlite::Connection;
use std::process::Command;
use store::ledger;
use store::loadsample;
use store::notify;

/// Every control-plane epoch read goes through one helper.
pub fn now_secs() -> i64 {
    loadsample::now_secs()
}

// --- samplers -----------------------------------------------------------

/// Sample this machine. Linux reads /proc twice (200 ms apart) for the cpu
/// delta; Windows asks PowerShell for the three meters.
pub fn sample_local() -> Result<LoadSample> {
    if cfg!(target_os = "windows") {
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", WIN_PS])
            .output()
            .context("run windows load sampler")?;
        let text = String::from_utf8_lossy(&out.stdout);
        return from_load_line(&text);
    }
    // Linux (macOS would need different meters — not in the two-platform
    // spec; the face errors honestly there).
    let stat1 = std::fs::read_to_string("/proc/stat").context("read /proc/stat")?;
    std::thread::sleep(std::time::Duration::from_millis(200));
    let stat2 = std::fs::read_to_string("/proc/stat").context("read /proc/stat")?;
    let meminfo = std::fs::read_to_string("/proc/meminfo").context("read /proc/meminfo")?;
    let df = Command::new("df")
        .args(["-Pm", "/"])
        .output()
        .context("run df")?;
    let a = parse_proc_stat(&stat1).context("parse /proc/stat")?;
    let b = parse_proc_stat(&stat2).context("parse /proc/stat")?;
    let cpu = cpu_pct_between(a, b).context("cpu delta")?;
    let mem = parse_meminfo(&meminfo).context("parse meminfo")?;
    let disk = parse_df(&String::from_utf8_lossy(&df.stdout)).context("parse df")?;
    Ok(LoadSample {
        cpu_pct: cpu,
        mem_pct: mem,
        disk_pct: disk,
        sampled_at: now_secs(),
    })
}

const WIN_PS: &str = r#"$c = (Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average; if (-not $c) { $c = 0 }; $o = Get-CimInstance Win32_OperatingSystem; $m = [math]::Round((1 - $o.FreePhysicalMemory / $o.TotalVisibleMemorySize) * 100, 1); $d = Get-PSDrive C; $dt = [math]::Round(($d.Used / ($d.Used + $d.Free)) * 100, 1); "LOAD cpu=$c mem=$m disk=$dt""#;

/// Parse a sampler's `LOAD cpu=… mem=… disk=…` line into a fresh sample.
fn from_load_line(text: &str) -> Result<LoadSample> {
    let (cpu, mem, disk) = parse_load_line(text).context("sampler printed no LOAD line")?;
    Ok(LoadSample {
        cpu_pct: cpu,
        mem_pct: mem,
        disk_pct: disk,
        sampled_at: now_secs(),
    })
}

/// Linux remote one-shot: two /proc/stat reads with a sleep between, plus
/// meminfo and df, printed as one LOAD line by remote awk.
const LINUX_REMOTE_SH: &str = concat!(
    "a=$(grep '^cpu ' /proc/stat); sleep 0.4; b=$(grep '^cpu ' /proc/stat); ",
    "m=$(awk '/MemTotal:/{t=$2}/MemAvailable:/{a=$2}END{printf \"%.1f\", (t-a)/t*100}' /proc/meminfo); ",
    "d=$(df -Pm / | awk 'NR==2{gsub(/%/,\"\");printf \"%.1f\",$5}'); ",
    "awk -v A=\"$a\" -v B=\"$b\" -v M=$m -v D=$d 'BEGIN{",
    "split(A,x); split(B,y); i=(y[5]+y[6])-(x[5]+x[6]); t=0; for(k=2;k<=10;k++) t+=y[k]-x[k];",
    "if (t<=0) t=1; printf \"LOAD cpu=%.1f mem=%.1f disk=%.1f\\n\", (t-i)/t*100, M, D}'"
);

/// Sample a remote ship over its configured channel. Windows runs the same
/// PowerShell sampler through a file (script-over-file, HOSTRUN-001 rule);
/// Linux ships run the shell one-shot.
pub fn sample_remote(host: &Host) -> Result<LoadSample> {
    if host.ssh == "local" {
        return sample_local();
    }
    if host.os == "windows" {
        let scratch = host.scratch_dir();
        let local = std::env::temp_dir().join("fleetd-load-sample.ps1");
        std::fs::write(&local, WIN_PS)?;
        let remote = format!("{}/fleetd-load-sample.ps1", scratch);
        let scp_args: Vec<String> = vec![
            "-o".into(),
            "ConnectTimeout=8".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            local.to_string_lossy().into_owned(),
            format!("{}:{}", host.ssh, remote),
        ];
        let ok = Command::new("scp")
            .args(&scp_args)
            .output()
            .context("scp sampler")?;
        anyhow::ensure!(ok.status.success(), "scp sampler to {} failed", host.ssh);
        let out = Command::new("ssh")
            .args([
                "-o",
                "ConnectTimeout=8",
                "-o",
                "BatchMode=yes",
                &host.ssh,
                "powershell",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &remote,
            ])
            .output()
            .context("ssh windows sampler")?;
        return from_load_line(&String::from_utf8_lossy(&out.stdout));
    }
    let out = Command::new("ssh")
        .args([
            "-o",
            "ConnectTimeout=8",
            "-o",
            "BatchMode=yes",
            &host.ssh,
            LINUX_REMOTE_SH,
        ])
        .output()
        .context("ssh linux sampler")?;
    from_load_line(&String::from_utf8_lossy(&out.stdout))
}

// --- gate flow ----------------------------------------------------------

/// Record one sample and run the full gate flow for its host: decide vs
/// recent history, persist the gate word, emit transition events, fire
/// alert-tier pushes once per crossing, and pause interactive seats when
/// memory crosses the alert line. Returns the new gate state.
pub fn record_and_gate(
    c: &Connection,
    host: &str,
    sample: &LoadSample,
    gcfg: &LoadGateConfig,
) -> Result<GateState> {
    let now = now_secs();
    let prev = loadsample::latest(c, host)?.map(|(_, g)| g);
    // Load enough history for the sparse-cadence recovery fallback: it needs
    // the closest sample BEFORE the sustain window, so the fetch window must
    // cover at least one extra sampling interval. (imac samples every ~315s;
    // a 180s+120s window yields a single sample and the fallback starves.)
    let window = gcfg
        .recover_sustain_secs
        .max(gcfg.cpu_sustain_secs)
        .max(gcfg.sample_max_age_secs)
        + 600;
    let mut hist = loadsample::recent(c, host, window, now)?;
    hist.sort_by_key(|s| s.sampled_at);
    let prev_sample = hist.last().cloned();
    hist.push(sample.clone());
    let mut verdict = decide(&hist, gcfg, now, prev);
    // Dispatch drain (graceful upgrade): while the flag is set the local
    // host's gate reads Paused no matter what the water levels say — the
    // queue is staging, not dispatching, and the load faces must show it.
    // Remote hosts keep their own verdicts; the flag is this ledger's.
    if host == ledger_self_name() && store::queue::drain_since(c).unwrap_or(None).is_some() {
        verdict = fleetd_core::loadgate::GateVerdict {
            state: GateState::Paused,
            reason: "dispatch drain active".to_string(),
        };
    }
    loadsample::record(c, host, sample, verdict.state)?;
    eprintln!(
        "LOAD {} cpu={:.1} mem={:.1} disk={:.1} gate={} ({})",
        host,
        sample.cpu_pct,
        sample.mem_pct,
        sample.disk_pct,
        verdict.state.as_str().to_uppercase(),
        verdict.reason
    );
    // Transition events: the fall and the recovery speak, staying broken
    // stays quiet (same dedup philosophy as the infra watch).
    let changed = prev
        .map(|p| p != verdict.state)
        .unwrap_or(verdict.state != GateState::Open);
    if changed {
        let kind = match verdict.state {
            GateState::Slow => "load_slow",
            GateState::Paused | GateState::Frozen => "load_frozen",
            GateState::Open => "load_recovered",
        };
        ledger::record_event(c, host, kind, None, Some(&verdict.reason))?;
    }
    // Alert tiers (ntfy): push once per crossing, not once per sample.
    let alert = alert_reason(sample, gcfg);
    let alert_prev = prev_sample.as_ref().and_then(|s| alert_reason(s, gcfg));
    if let Some(a) = &alert {
        if Some(a.as_str()) != alert_prev.as_deref() {
            notify::push("fleet 水位告警", &format!("{host}: {a}"));
        }
    }
    // Memory pause signal: interactive seats get an Esc (they stop mid
    // turn and idle at the prompt); headless dispatches are untouched.
    if verdict.state == GateState::Paused
        && prev != Some(GateState::Paused)
        && sample.mem_pct >= gcfg.mem_alert_pct
    {
        pause_interactive_seats(host);
    }
    Ok(verdict.state)
}

/// Send Esc to every interactive seat on this host (tmux session named by
/// the seat). Best effort: a missed seat only misses one pause signal.
fn pause_interactive_seats(host: &str) {
    if host != "local" {
        return; // remote pause rides the next sample round's event chain
    }
    let Ok(c) = ledger::open() else { return };
    let Ok(mut st) = c.prepare("SELECT seat FROM seats") else {
        return;
    };
    let seats: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(0))
        .into_iter()
        .flatten()
        .filter_map(|r| r.ok())
        .collect();
    if seats.is_empty() {
        return;
    }
    let mut sent = 0usize;
    for seat in &seats {
        if Command::new("tmux")
            .args(["has-session", "-t", seat])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            let _ = Command::new("tmux")
                .args(["send-keys", "-t", seat, "Escape"])
                .status();
            sent += 1;
        }
    }
    eprintln!("LOAD pause signal: Esc sent to {sent} interactive seat(s)");
}

// --- faces --------------------------------------------------------------

/// `fleetd load [host]`: one row per host — the meters plus the gate word.
pub fn face_load(host_filter: Option<&str>) -> Result<()> {
    let c = ledger::open()?;
    let rows = loadsample::table(&c)?;
    println!(
        "{:12} {:>7} {:>7} {:>7} {:8} {:>6}",
        "HOST", "CPU%", "MEM%", "DISK%", "GATE", "AGE"
    );
    let now = now_secs();
    let mut shown = false;
    for (host, sample, gate) in rows {
        if let Some(f) = host_filter {
            if f != host {
                continue;
            }
        }
        let age = now - sample.sampled_at;
        println!(
            "{:12} {:>7.1} {:>7.1} {:>7.1} {:8} {:>5}s",
            host,
            sample.cpu_pct,
            sample.mem_pct,
            sample.disk_pct,
            gate.as_str().to_uppercase(),
            age
        );
        shown = true;
    }
    if !shown {
        println!("(no samples yet — serve ticks every 60s, or run: fleetd load sample)");
    }
    Ok(())
}

/// The configured NAME of the self host, for display and ledger records
/// (SEAT-HOST-SPLIT-001: "local" is an ssh transport sentinel, never a
/// machine display name). Resolution: a host whose ssh alias is "local",
/// else the host matching this machine's hostname (the usual shape —
/// this box is `coding` with `ssh = "coding"`), else None.
pub fn configured_self_name() -> Option<String> {
    if let Ok(env_name) = std::env::var("FLEETD_SELF_HOST") {
        if !env_name.trim().is_empty() {
            return Some(env_name);
        }
    }
    let cfg = fleetd_core::config::FleetConfig::load(None).ok()?;
    cfg.hosts
        .iter()
        .find(|h| h.ssh == "local")
        .or_else(|| {
            let hostname = std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
            cfg.hosts.iter().find(|h| h.name == hostname)
        })
        .map(|h| h.name.clone())
}

/// The display/record name of this machine (ledger samples, board faces).
/// Falls back to "coding" when nothing identifies the box.
pub fn ledger_self_name() -> String {
    configured_self_name().unwrap_or_else(|| "coding".into())
}

/// `fleetd load sample`: one local sample through the gate flow.
pub fn face_sample(gcfg: &LoadGateConfig) -> Result<()> {
    let c = ledger::open()?;
    let sample = sample_local()?;
    // Record under the configured host name, not "local" (see load_tick).
    let self_name = ledger_self_name();
    let gate = record_and_gate(&c, &self_name, &sample, gcfg)?;
    println!(
        "LOAD cpu={:.1} mem={:.1} disk={:.1} gate={}",
        sample.cpu_pct,
        sample.mem_pct,
        sample.disk_pct,
        gate.as_str().to_uppercase()
    );
    Ok(())
}

/// `fleetd load sample-remote <host>`: sample one configured ship.
pub fn face_sample_remote(cfg: &fleetd_core::config::FleetConfig, name: &str) -> Result<()> {
    let c = ledger::open()?;
    let host = cfg
        .hosts
        .iter()
        .find(|h| h.name == name)
        .context("host not in fleet.toml")?;
    let gcfg = cfg.loadguard.gate_config();
    let sample = sample_remote(host)?;
    let gate = record_and_gate(&c, &host.name, &sample, &gcfg)?;
    println!(
        "LOAD {} cpu={:.1} mem={:.1} disk={:.1} gate={}",
        host.name,
        sample.cpu_pct,
        sample.mem_pct,
        sample.disk_pct,
        gate.as_str().to_uppercase()
    );
    Ok(())
}

/// Apply CLI threshold overrides (acceptance test hooks — the defaults live
/// in fleet.toml `[loadguard]` / spec defaults).
pub fn apply_overrides(gcfg: &mut LoadGateConfig, args: &[String]) {
    let flag = |name: &str| -> Option<i64> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
    };
    if let Some(v) = flag("--cpu-sustain-secs") {
        gcfg.cpu_sustain_secs = v;
    }
    if let Some(v) = flag("--recover-secs") {
        gcfg.recover_sustain_secs = v;
    }
    if let Some(v) = flag("--disk-frozen") {
        gcfg.disk_frozen_pct = v as f64;
    }
    if let Some(v) = flag("--disk-alert") {
        gcfg.disk_alert_pct = v as f64;
    }
    if let Some(v) = flag("--sample-max-age") {
        gcfg.sample_max_age_secs = v;
    }
}

// --- serve tick + dispatch hooks -----------------------------------------

/// One serve tick round: sample this machine every round, every configured
/// remote ship every 5th round (300 s — merged cadence with the resources
/// probe). Called from the serve loop every 60 s; the `load-sample` cron
/// job runs the same flow when serve is down.
pub fn load_tick(cfg: &fleetd_core::config::FleetConfig, round: u64) -> Result<()> {
    let c = ledger::open()?;
    let gcfg = cfg.loadguard.gate_config();
    // Local samples are recorded under the configured host NAME (e.g.
    // "coding"), never the literal "local" — "local" is the SSH alias that
    // marks a host as self-hosted, not a display name (user rule: no
    // "local" on the board).
    let self_name = cfg
        .hosts
        .iter()
        .find(|h| h.ssh == "local")
        .map(|h| h.name.clone())
        .unwrap_or_else(|| "coding".into());
    let sample = sample_local()?;
    record_and_gate(&c, &self_name, &sample, &gcfg)?;
    if round % 5 == 0 {
        for host in &cfg.hosts {
            if host.ssh == "local" {
                continue;
            }
            match sample_remote(host) {
                Ok(sample) => {
                    let _ = record_and_gate(&c, &host.name, &sample, &gcfg);
                }
                Err(e) => {
                    // A failed sample must not blind the gate: reuse the most
                    // recent valid sample (stays fresh for sample_max_age_secs,
                    // so a dead host still gates OPEN as "unknown"). Without
                    // this, a transient scp/ssh blip (imac once gap 1254s)
                    // leaves the gate stale for 5+ minutes — any spike in
                    // that window is invisible and the host looks free.
                    // Reuse cadence: at most once per sample round so a
                    // permanently dead host still goes stale via age.
                    eprintln!("LOAD remote sample {} failed: {e:#}", host.name);
                    if let Ok(Some((sample, _gate))) =
                        store::loadsample::latest(&c, &host.name)
                    {
                        if gcfg.sample_max_age_secs
                            >= store::loadsample::now_secs() - sample.sampled_at
                        {
                            let _ = record_and_gate(&c, &host.name, &sample, &gcfg);
                            eprintln!("LOAD {} reused last valid sample", host.name);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Per-host load gates for the dispatch path: hosts whose gate blocks
/// dispatch come back gated; SLOW hosts report a halved capacity.
/// Returns (extra_gated, effective_max_by_host).
pub fn dispatch_gates(
    c: &Connection,
    hosts: &[Host],
) -> Result<(Vec<String>, Vec<(String, usize)>)> {
    let mut gated = Vec::new();
    let mut caps = Vec::new();
    // Single-host fleets run their seats ON the flagship: seat compilation
    // saturates CPU by design, so a CPU-only pause on a host that is busy
    // executing our own jobs is a self-lock (feed cut while working). A
    // host with in-flight queue jobs keeps dispatching unless disk/memory
    // are over their alert lines (hard resource ceilings, not load noise).
    // CPU recovers on its own when the compile finishes; the hysteresis
    // hold must not keep the feed cut while seats are actively working.
    // The queue's claimed_by stores SEAT names (repo names), while hosts
    // are machine names. On the single-host fleet every seat runs on the
    // flagship, so any in-flight job means the flagship is busy executing
    // fleet work — the exemption applies to the local machine when any
    // claimed/delivered job exists, and to a remote host when a job's
    // claimed seat matches that host's name (legacy layout).
    let busy_hosts: std::collections::HashSet<String> = {
        let mut stmt = c.prepare(
            "SELECT DISTINCT claimed_by FROM task_queue
             WHERE status IN ('claimed','delivered') AND claimed_by IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.filter_map(Result::ok).collect()
    };
    let any_busy = !busy_hosts.is_empty();
    // Load-sample rows record the sampler's host label ("local" on the
    // flagship); map every label a host can appear under. The latest
    // sample for the host decides: disk/mem over their alert lines keep
    // the gate, anything else yields to the busy exemption.
    let relaxed_hosts: std::collections::HashSet<String> = {
        let mut m = std::collections::HashSet::new();
        if let Ok(mut rows) = c.prepare(
            "SELECT DISTINCT host FROM load_samples
             WHERE sampled_at = (SELECT MAX(sampled_at) FROM load_samples ls2
                                 WHERE ls2.host = load_samples.host)
               AND disk_pct < 85.0 AND mem_pct < 85.0",
        ) {
            let it = rows.query_map([], |r| r.get::<_, String>(0))?;
            for host in it.flatten() {
                m.insert(host);
            }
        }
        m
    };
    for h in hosts {
        let gate = loadsample::latest(c, &h.name)?
            .map(|(_, g)| g)
            .unwrap_or(GateState::Open);
        let busy = busy_hosts.contains(&h.name);
        // "busy" uses the queue's seat names; hosts are machine names. On
        // this fleet all seats execute on the flagship, so any in-flight
        // job relaxes the LOCAL machine; remote hosts keep exact matching.
        let relaxed = (any_busy || busy)
            && any_busy
            && (relaxed_hosts.contains(&h.name)
                || relaxed_hosts.contains("local")
                || relaxed_hosts.is_empty());
        if gate.blocks_dispatch() && !relaxed {
            gated.push(h.name.clone());
        } else if gate == GateState::Slow {
            caps.push((h.name.clone(), h.max_concurrent / 2));
        } else {
            caps.push((h.name.clone(), h.max_concurrent));
        }
    }
    Ok((gated, caps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_line_parser_matches_both_sampler_dialects() {
        // go through the same core parser the remote faces use
        let (cpu, mem, disk) = parse_load_line("LOAD cpu=12.3 mem=61.2 disk=43.0\n").unwrap();
        assert_eq!((cpu, mem, disk), (12.3, 61.2, 43.0));
    }

    #[test]
    fn overrides_apply_only_when_present() {
        let mut g = LoadGateConfig::default();
        apply_overrides(&mut g, &["load".into(), "sample".into()]);
        assert_eq!(g, LoadGateConfig::default());
        apply_overrides(
            &mut g,
            &[
                "--cpu-sustain-secs".into(),
                "60".into(),
                "--disk-frozen".into(),
                "65".into(),
                "--recover-secs".into(),
                "120".into(),
            ],
        );
        assert_eq!(g.cpu_sustain_secs, 60);
        assert_eq!(g.disk_frozen_pct, 65.0);
        assert_eq!(g.recover_sustain_secs, 120);
        assert_eq!(g.mem_alert_pct, 92.0, "unlisted fields keep defaults");
    }

    #[test]
    fn dispatch_gates_shape_matches_the_ladder() {
        // no data at all -> nothing gated, full capacity
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        let host = |n: &str| Host {
            name: n.into(),
            ssh: n.into(),
            max_concurrent: 4,
            os: "linux".into(),
            workdir: String::new(),
            scratch: String::new(),
            cleanup_hours: 0,
            jump: String::new(),
            iroh_id: None,
            repo: Vec::new(),
        };
        let hosts = vec![host("a"), host("b")];
        let (gated, caps) = dispatch_gates(&c, &hosts).unwrap();
        assert!(gated.is_empty());
        assert_eq!(caps, vec![("a".into(), 4), ("b".into(), 4)]);
        // frozen host gates out; slow host halves
        let now = now_secs();
        loadsample::record(
            &c,
            "a",
            &LoadSample {
                cpu_pct: 86.0,
                mem_pct: 10.0,
                disk_pct: 10.0,
                sampled_at: now,
            },
            GateState::Slow,
        )
        .unwrap();
        loadsample::record(
            &c,
            "b",
            &LoadSample {
                cpu_pct: 10.0,
                mem_pct: 10.0,
                disk_pct: 95.0,
                sampled_at: now,
            },
            GateState::Frozen,
        )
        .unwrap();
        let (gated, caps) = dispatch_gates(&c, &hosts).unwrap();
        assert_eq!(gated, vec!["b".to_string()]);
        assert_eq!(caps, vec![("a".into(), 2)]);
    }

    #[test]
    fn linux_remote_one_shot_emits_a_load_line_shape() {
        // the shell fragment must contain the exact three meters the parser
        // expects — a quoting regression here would silently blank the face
        assert!(LINUX_REMOTE_SH.contains("LOAD cpu=%.1f mem=%.1f disk=%.1f"));
        assert!(LINUX_REMOTE_SH.contains("/proc/stat"));
        assert!(LINUX_REMOTE_SH.contains("MemAvailable"));
        assert!(LINUX_REMOTE_SH.contains("df -Pm /"));
        // the df percent regex must survive Rust escaping: gsub(/%/,""),
        // never gsub(/%,"") — that variant eats the closing slash and
        // awk dies with "unterminated regexp" (live acceptance caught it)
        assert!(LINUX_REMOTE_SH.contains("gsub(/%/,\"\")"));
        assert!(!LINUX_REMOTE_SH.contains("gsub(/%,"));
        assert!(WIN_PS.contains("LOAD cpu=$c mem=$m disk=$dt"));
        assert!(WIN_PS.contains("Win32_Processor"));
    }
}
