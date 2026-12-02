//! Load gate (LOADGUARD-001, 2026-11-30): system water levels feed the
//! dispatch rate limiter. This module is the pure decision half — sampling,
//! thresholds, hysteresis — so every rule is unit-testable without a host.
//!
//! Gate ladder (all "stop" states only gate NEW dispatches; running jobs
//! are never killed — killing work does not free a full disk):
//!
//! | state  | trigger                              | effect on dispatch        |
//! |--------|--------------------------------------|---------------------------|
//! | OPEN   | no firing rule                       | normal                    |
//! | SLOW   | cpu >= cpu_slow sustained 5 min      | host capacity halved      |
//! | PAUSED | mem >= 85  or  cpu >= 95             | no new dispatch to host   |
//! | FROZEN | disk >= 90                           | no new dispatch to host   |
//!
//! Hysteresis: once elevated, the gate only returns to OPEN when ALL three
//! metrics stay below 75% for 10 minutes (prevents flapping around a
//! threshold). A stale or missing sample is "unknown" — unknown never
//! blocks, it only warns (a dead sampler must not freeze the fleet).

/// One water-level reading of a machine.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadSample {
    pub cpu_pct: f64,
    pub mem_pct: f64,
    pub disk_pct: f64,
    pub sampled_at: i64,
}

/// Thresholds and hysteresis windows. Defaults are the LOADGUARD-001 spec
/// values; fleet.toml `[loadguard]` overrides them.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadGateConfig {
    pub cpu_slow_pct: f64,
    pub cpu_pause_pct: f64,
    pub mem_pause_pct: f64,
    pub mem_alert_pct: f64,
    pub disk_frozen_pct: f64,
    pub disk_alert_pct: f64,
    pub recover_below_pct: f64,
    pub cpu_sustain_secs: i64,
    pub recover_sustain_secs: i64,
    pub sample_max_age_secs: i64,
}

impl Default for LoadGateConfig {
    fn default() -> Self {
        Self {
            cpu_slow_pct: 85.0,
            cpu_pause_pct: 95.0,
            mem_pause_pct: 85.0,
            mem_alert_pct: 92.0,
            disk_frozen_pct: 90.0,
            disk_alert_pct: 95.0,
            recover_below_pct: 75.0,
            cpu_sustain_secs: 300,
            recover_sustain_secs: 600,
            sample_max_age_secs: 300,
        }
    }
}

/// Gate states as stored in load_samples.gate and shown by `fleetd load`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateState {
    Open,
    Slow,
    Paused,
    Frozen,
}

impl GateState {
    pub fn as_str(&self) -> &'static str {
        match self {
            GateState::Open => "open",
            GateState::Slow => "slow",
            GateState::Paused => "paused",
            GateState::Frozen => "frozen",
        }
    }

    pub fn from_str(s: &str) -> Option<GateState> {
        match s {
            "open" => Some(GateState::Open),
            "slow" => Some(GateState::Slow),
            "paused" => Some(GateState::Paused),
            "frozen" => Some(GateState::Frozen),
            _ => None,
        }
    }

    /// Is this state blocking new dispatches entirely?
    pub fn blocks_dispatch(&self) -> bool {
        matches!(self, GateState::Paused | GateState::Frozen)
    }
}

/// The decision for one host at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct GateVerdict {
    pub state: GateState,
    pub reason: String,
}

/// Decide the gate state for a host from its recent sample history.
///
/// `samples` must be sorted by sampled_at ascending. `prev` is the last
/// recorded gate state (None = fresh host) and drives the hysteresis hold.
pub fn decide(
    samples: &[LoadSample],
    cfg: &LoadGateConfig,
    now: i64,
    prev: Option<GateState>,
) -> GateVerdict {
    let Some(latest) = samples.last() else {
        return open("no samples yet (unknown does not block)");
    };
    if now - latest.sampled_at > cfg.sample_max_age_secs {
        return open(&format!(
            "stale sample ({}s old > {}s): unknown does not block",
            now - latest.sampled_at,
            cfg.sample_max_age_secs
        ));
    }

    // FROZEN: a full disk stops everything (precedence over the rest —
    // nothing runs well on a full disk).
    if latest.disk_pct >= cfg.disk_frozen_pct {
        return verdict(
            GateState::Frozen,
            &format!("disk {:.1}% >= {:.0}%", latest.disk_pct, cfg.disk_frozen_pct),
        );
    }
    // PAUSED: memory (OOM risk) or cpu saturation stops new work.
    if latest.mem_pct >= cfg.mem_pause_pct {
        return verdict(
            GateState::Paused,
            &format!("mem {:.1}% >= {:.0}%", latest.mem_pct, cfg.mem_pause_pct),
        );
    }
    if latest.cpu_pct >= cfg.cpu_pause_pct {
        return verdict(
            GateState::Paused,
            &format!("cpu {:.1}% >= {:.0}%", latest.cpu_pct, cfg.cpu_pause_pct),
        );
    }
    // SLOW: cpu elevated for the whole sustain window.
    if let Some(reason) = sustained_cpu(samples, cfg, now) {
        return verdict(GateState::Slow, &reason);
    }

    // Nothing fires right now. If the gate was elevated, hysteresis holds
    // it until every metric stayed below the recovery line for the whole
    // recovery window.
    if let Some(p) = prev.filter(|p| *p != GateState::Open) {
        if recovered(samples, cfg, now) {
            return open("all metrics below recovery line sustained");
        }
        return verdict(
            p,
            &format!(
                "hysteresis hold: below-{:.0}% not yet {}s",
                cfg.recover_below_pct, cfg.recover_sustain_secs
            ),
        );
    }
    open("no threshold crossed")
}

fn open(reason: &str) -> GateVerdict {
    GateVerdict {
        state: GateState::Open,
        reason: reason.to_string(),
    }
}

fn verdict(state: GateState, reason: &str) -> GateVerdict {
    GateVerdict {
        state,
        reason: reason.to_string(),
    }
}

/// SLOW rule: at least one sample at or before `now - cpu_sustain_secs`
/// (within the freshness horizon) and every sample inside the window has
/// cpu >= cpu_slow_pct. Returns the reason when sustained.
fn sustained_cpu(samples: &[LoadSample], cfg: &LoadGateConfig, now: i64) -> Option<String> {
    let window_start = now - cfg.cpu_sustain_secs;
    let in_window: Vec<&LoadSample> = samples.iter().filter(|s| s.sampled_at >= window_start).collect();
    // The window must actually reach back the full sustain period, else a
    // short burst right after boot would read as "sustained".
    let reaches_back = in_window
        .first()
        .is_some_and(|s| s.sampled_at <= window_start + 60);
    let all_hot = in_window.iter().all(|s| s.cpu_pct >= cfg.cpu_slow_pct);
    if reaches_back && all_hot && !in_window.is_empty() {
        return Some(format!(
            "cpu >= {:.0}% for {}s",
            cfg.cpu_slow_pct,
            now - in_window[0].sampled_at
        ));
    }
    None
}

/// Recovery rule: every metric of every sample in the recovery window is
/// below the recovery line, and the window reaches back the full period.
fn recovered(samples: &[LoadSample], cfg: &LoadGateConfig, now: i64) -> bool {
    let window_start = now - cfg.recover_sustain_secs;
    let in_window: Vec<&LoadSample> = samples.iter().filter(|s| s.sampled_at >= window_start).collect();
    if in_window.is_empty() {
        return false;
    }
    // Coverage check: the window must reach back to window_start. With slow
    // sample cadences (interval > sustain window) a strict "first sample
    // within 60s of window_start" check can never pass, permanently wedging
    // a PAUSED host in hysteresis hold (imac 12h outage, 2026-12-03).
    // Fallback for sparse cadence: require the oldest in-window sample to be
    // within one sampling interval of window_start (so no unobserved hot gap
    // can hide between window_start and the first sample) AND every sample
    // since the window opened (the all_cool scan below) to be cool. The
    // cadence itself is proven by requiring consecutive gaps no longer than
    // one interval past the sustain window.
    let max_gap = samples
        .windows(2)
        .map(|w| w[1].sampled_at - w[0].sampled_at)
        .max()
        .unwrap_or(0);
    // Sparse cadence fallback (interval > sustain window): the newest sample
    // must be cool, the gap must be bounded (<= 2x sustain + slack), and the
    // closest sample BEFORE window_start must also be cool — so no unobserved
    // hot gap can hide between window_start and the first in-window sample.
    let last_before = samples.iter().rev().find(|s| s.sampled_at < window_start);
    let reaches_back = in_window[0].sampled_at <= window_start + 60
        || (max_gap <= cfg.recover_sustain_secs * 2 + 120
            && in_window[0].sampled_at <= window_start + max_gap
            && last_before.is_some_and(|s| {
                s.cpu_pct < cfg.recover_below_pct
                    && s.mem_pct < cfg.recover_below_pct
                    && s.disk_pct < cfg.recover_below_pct
            }));
    let all_cool = in_window.iter().all(|s| {
        s.cpu_pct < cfg.recover_below_pct
            && s.mem_pct < cfg.recover_below_pct
            && s.disk_pct < cfg.recover_below_pct
    });
    reaches_back && all_cool
}

/// Alert tiers (ntfy fires only here, LOADGUARD-001 spec §2).
pub fn alert_reason(sample: &LoadSample, cfg: &LoadGateConfig) -> Option<String> {
    if sample.disk_pct >= cfg.disk_alert_pct {
        return Some(format!("disk {:.1}% >= alert {:.0}%", sample.disk_pct, cfg.disk_alert_pct));
    }
    if sample.mem_pct >= cfg.mem_alert_pct {
        return Some(format!("mem {:.1}% >= alert {:.0}%", sample.mem_pct, cfg.mem_alert_pct));
    }
    None
}

// --- samplers (Linux local face; std only, no new deps) ----------------

/// Parse one `cpu ` line of /proc/stat into (idle_all, total_all).
pub fn parse_proc_stat(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    // idle = idle + iowait; total = every counter present.
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    Some((idle, total))
}

/// cpu utilization between two /proc/stat snapshots, in percent.
pub fn cpu_pct_between(a: (u64, u64), b: (u64, u64)) -> Option<f64> {
    let d_total = b.1.checked_sub(a.1)?;
    let d_idle = b.0.checked_sub(a.0)?;
    if d_total == 0 {
        return None;
    }
    Some(((d_total - d_idle) as f64 / d_total as f64) * 100.0)
}

/// mem utilization from /proc/meminfo (MemTotal - MemAvailable), percent.
pub fn parse_meminfo(text: &str) -> Option<f64> {
    let get = |key: &str| -> Option<f64> {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<f64>().ok())
    };
    let total = get("MemTotal:")?;
    let avail = get("MemAvailable:")?;
    if total <= 0.0 {
        return None;
    }
    Some(((total - avail) / total) * 100.0)
}

/// disk utilization from `df -Pm <path>` output (Capacity column), percent.
pub fn parse_df(text: &str) -> Option<f64> {
    let row = text.lines().nth(1)?;
    let col = row.split_whitespace().nth(4)?; // Use% e.g. "61%"
    let pct: f64 = col.trim_end_matches('%').parse().ok()?;
    Some(pct)
}

/// Parse a remote sampler's one-line output: `LOAD cpu=12.3 mem=61.2 disk=43.0`.
pub fn parse_load_line(text: &str) -> Option<(f64, f64, f64)> {
    let line = text.lines().find(|l| l.starts_with("LOAD "))?;
    let get = |key: &str| -> Option<f64> {
        line.split_whitespace()
            .find(|t| t.starts_with(key))
            .and_then(|t| t.split('=').nth(1))
            .and_then(|v| v.parse::<f64>().ok())
    };
    Some((get("cpu=")?, get("mem=")?, get("disk=")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> LoadGateConfig {
        // Shortened windows keep the hysteresis tests readable; the default
        // values themselves are asserted in defaults_match_the_spec.
        LoadGateConfig {
            cpu_sustain_secs: 300,
            recover_sustain_secs: 600,
            ..LoadGateConfig::default()
        }
    }

    fn s(cpu: f64, mem: f64, disk: f64, at: i64) -> LoadSample {
        LoadSample { cpu_pct: cpu, mem_pct: mem, disk_pct: disk, sampled_at: at }
    }

    fn gate(samples: &[LoadSample], now: i64, prev: Option<GateState>) -> GateVerdict {
        decide(samples, &cfg(), now, prev)
    }

    #[test]
    fn defaults_match_the_spec() {
        let c = LoadGateConfig::default();
        assert_eq!(c.cpu_slow_pct, 85.0);
        assert_eq!(c.cpu_pause_pct, 95.0);
        assert_eq!(c.mem_pause_pct, 85.0);
        assert_eq!(c.mem_alert_pct, 92.0);
        assert_eq!(c.disk_frozen_pct, 90.0);
        assert_eq!(c.disk_alert_pct, 95.0);
        assert_eq!(c.recover_below_pct, 75.0);
        assert_eq!(c.cpu_sustain_secs, 300);
        assert_eq!(c.recover_sustain_secs, 600);
        assert_eq!(c.sample_max_age_secs, 300);
    }

    #[test]
    fn no_samples_or_stale_is_open() {
        let c = cfg();
        assert_eq!(gate(&[], 1000, None).state, GateState::Open);
        // stale by one second past the horizon
        let h = vec![s(99.0, 99.0, 99.0, 1000 - c.sample_max_age_secs - 1)];
        assert_eq!(gate(&h, 1000, Some(GateState::Frozen)).state, GateState::Open,
            "stale data must not hold a gate shut");
    }

    #[test]
    fn disk_at_threshold_freezes_and_wins_precedence() {
        let c = cfg();
        let h = vec![s(99.0, 99.0, 90.0, 1000)];
        assert_eq!(gate(&h, 1000, None).state, GateState::Frozen);
        // disk beats mem pause in the ladder
        let h = vec![s(99.0, 99.0, 95.0, 1000)];
        assert_eq!(gate(&h, 1000, None).state, GateState::Frozen);
        // just below the line is not frozen
        let h = vec![s(10.0, 10.0, 89.9, 1000)];
        assert_ne!(gate(&h, 1000, None).state, GateState::Frozen);
    }

    #[test]
    fn mem_pause_blocks_dispatch() {
        let c = cfg();
        let h = vec![s(10.0, 85.0, 10.0, 1000)];
        assert_eq!(gate(&h, 1000, None).state, GateState::Paused);
        let h = vec![s(10.0, 84.9, 10.0, 1000)];
        assert_ne!(gate(&h, 1000, None).state, GateState::Paused);
    }

    #[test]
    fn cpu_saturation_pauses_regardless_of_sustain() {
        let c = cfg();
        let h = vec![s(95.0, 10.0, 10.0, 1000)];
        assert_eq!(gate(&h, 1000, None).state, GateState::Paused);
    }

    #[test]
    fn sustained_cpu_slows_dispatch() {
        let c = cfg();
        // 86% for the full 5-minute window -> SLOW
        let h: Vec<LoadSample> = (0..=5).map(|i| s(86.0, 10.0, 10.0, i * 60)).collect();
        assert_eq!(gate(&h, 300, None).state, GateState::Slow);
        // a single spike under the window is not sustained -> OPEN
        let h = vec![s(10.0, 10.0, 10.0, 0), s(90.0, 10.0, 10.0, 300)];
        assert_eq!(gate(&h, 300, None).state, GateState::Open);
        // window that does not reach back the sustain period -> not yet SLOW
        let h = vec![s(86.0, 10.0, 10.0, 240), s(86.0, 10.0, 10.0, 300)];
        assert_eq!(gate(&h, 300, None).state, GateState::Open);
    }

    #[test]
    fn hysteresis_holds_until_below_line_is_sustained() {
        let c = cfg();
        // prev Slow, cpu dropped to 80 (below slow 85, above recover 75):
        // no new firing, but the hold keeps SLOW.
        let h: Vec<LoadSample> = (0..=5).map(|i| s(86.0, 10.0, 10.0, i * 60)).collect::<Vec<_>>()
            .into_iter()
            .chain((6..=10).map(|i| s(80.0, 10.0, 10.0, i * 60)))
            .collect();
        assert_eq!(gate(&h, 600, Some(GateState::Slow)).state, GateState::Slow);
        // prev Slow, ALL metrics < 75 for the whole 10-minute window -> OPEN
        let h: Vec<LoadSample> = (0..=10).map(|i| s(70.0, 70.0, 70.0, 600 + i * 60)).collect();
        assert_eq!(gate(&h, 1200, Some(GateState::Slow)).state, GateState::Open);
        // < 75 for only half the window -> still held
        let h: Vec<LoadSample> = (0..=5).map(|i| s(70.0, 70.0, 70.0, 600 + i * 60)).collect();
        assert_eq!(gate(&h, 900, Some(GateState::Slow)).state, GateState::Slow);
    }

    #[test]
    fn slow_sample_cadence_recovers_after_pause() {
        // Regression (imac 12h wedge, 2026-12-03): sampling interval (315s)
        // longer than the recovery window (180s in prod config) must not
        // wedge a PAUSED host in hysteresis hold forever — all-cool samples
        // must recover even when no sample lands within 60s of window_start.
        let mut c = cfg();
        c.recover_sustain_secs = 180;
        let now = 10_000_000i64;
        // Two samples 315s apart, both fully cool.
        let h = vec![s(20.0, 26.0, 56.0, now - 315), s(20.0, 26.0, 56.0, now)];
        let verd = decide(&h, &c, now, Some(GateState::Paused));
        assert_eq!(verd.state, GateState::Open, "{}", verd.reason);
        // But a hot sample inside the window still holds the gate.
        let h = vec![s(96.0, 26.0, 56.0, now - 100), s(20.0, 26.0, 56.0, now)];
        let verd = decide(&h, &c, now, Some(GateState::Paused));
        assert_eq!(verd.state, GateState::Paused, "{}", verd.reason);
    }

    #[test]
    fn prev_open_does_not_hold_but_still_records_recover_only_from_elevated() {
        let c = cfg();
        // prev None/Open and everything cool -> plain OPEN, no hold talk
        let h = vec![s(10.0, 10.0, 10.0, 1000)];
        let verd = decide(&h, &c, 1000, None);
        assert_eq!(verd.state, GateState::Open);
        // fresh elevation from an open gate fires immediately
        let h = vec![s(10.0, 10.0, 91.0, 1000)];
        assert_eq!(gate(&h, 1000, Some(GateState::Open)).state, GateState::Frozen);
    }

    #[test]
    fn alert_tiers_fire_only_above_alert_lines() {
        let c = cfg();
        assert!(alert_reason(&s(10.0, 10.0, 95.0, 0), &c).is_some());
        assert!(alert_reason(&s(10.0, 92.0, 10.0, 0), &c).is_some());
        assert!(alert_reason(&s(10.0, 10.0, 90.0, 0), &c).is_none(),
            "disk at frozen-but-below-alert only freezes, no ntfy");
        assert!(alert_reason(&s(10.0, 91.9, 10.0, 0), &c).is_none());
    }

    #[test]
    fn parsers_read_proc_df_and_load_line() {
        let stat = "cpu  100 0 100 700 0 0 0 0 0 0\ncpu0 100 0 100 700 0 0 0 0 0 0";
        assert_eq!(parse_proc_stat(stat), Some((700, 900)));
        let pct = cpu_pct_between((700, 900), (760, 1000));
        let p = pct.unwrap();
        assert!((p - 40.0).abs() < 1e-9, "40% busy expected, got {p}");
        // idle regression -> not plottable
        assert!(cpu_pct_between((760, 1000), (700, 900)).is_none());
        let mem = "MemTotal:        16090348 kB\nMemFree:         1234567 kB\nMemAvailable:    8045174 kB\n";
        let p = parse_meminfo(mem).unwrap();
        assert!((p - 50.0).abs() < 0.1, "half-used mem expected, got {p}");
        let df = "Filesystem 1M-blocks Used Available Capacity Mounted on\n/dev/sda1 1536000 936960 582656 62% /";
        assert_eq!(parse_df(df), Some(62.0));
        let (cpu, m, d) = parse_load_line("LOAD cpu=12.3 mem=61.2 disk=43.0\n").unwrap();
        assert_eq!((cpu, m, d), (12.3, 61.2, 43.0));
        assert!(parse_load_line("garbage").is_none());
    }

    #[test]
    fn gate_state_roundtrip_and_dispatch_flags() {
        for g in [GateState::Open, GateState::Slow, GateState::Paused, GateState::Frozen] {
            assert_eq!(GateState::from_str(g.as_str()), Some(g));
        }
        assert!(GateState::from_str("nope").is_none());
        assert!(!GateState::Open.blocks_dispatch());
        assert!(!GateState::Slow.blocks_dispatch());
        assert!(GateState::Paused.blocks_dispatch());
        assert!(GateState::Frozen.blocks_dispatch());
    }
}
