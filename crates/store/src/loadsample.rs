//! Water-level sample history (LOADGUARD-001, 2026-11-30).
//!
//! Every sampler write goes through [record]: insert the raw row, purge
//! raw rows older than 24 h, roll the last hours into `load_samples_hourly`
//! (kept 7 d). The gate decision itself lives in fleetd_core::loadgate —
//! this module is the persistence and query face.

use anyhow::Result;
use fleetd_core::loadgate::{GateState, LoadSample};
use rusqlite::{params, Connection, OptionalExtension};

/// Raw sample retention: 24 hours.
const RAW_KEEP_SECS: i64 = 24 * 3600;
/// Hourly rollup retention: 7 days.
const HOURLY_KEEP_SECS: i64 = 7 * 24 * 3600;

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Insert one sample with its gate verdict, then run retention + rollup.
pub fn record(
    c: &Connection,
    host: &str,
    sample: &LoadSample,
    gate: GateState,
) -> Result<()> {
    c.execute(
        "INSERT INTO load_samples(host, sampled_at, cpu_pct, mem_pct, disk_pct, gate)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            host,
            sample.sampled_at,
            sample.cpu_pct,
            sample.mem_pct,
            sample.disk_pct,
            gate.as_str()
        ],
    )?;
    let cutoff = sample.sampled_at - RAW_KEEP_SECS;
    c.execute(
        "DELETE FROM load_samples WHERE sampled_at < ?1",
        params![cutoff],
    )?;
    rollup_hourly(c, host, sample.sampled_at)?;
    let hcut = sample.sampled_at - HOURLY_KEEP_SECS;
    c.execute(
        "DELETE FROM load_samples_hourly WHERE hour_ts < ?1",
        params![hcut],
    )?;
    Ok(())
}

/// Re-aggregate the hour containing `at` plus the one before, so boundary
/// rows stay correct as late samples land. Cheap at fleet scale — a
/// handful of rows per hour per host.
fn rollup_hourly(c: &Connection, host: &str, at: i64) -> Result<()> {
    let hour = at - at.rem_euclid(3600);
    c.execute(
        "INSERT OR REPLACE INTO load_samples_hourly
            (host, hour_ts, cpu_avg, cpu_max, mem_avg, mem_max, disk_avg, disk_max)
         SELECT host, ?2,
                avg(cpu_pct), max(cpu_pct),
                avg(mem_pct), max(mem_pct),
                avg(disk_pct), max(disk_pct)
         FROM load_samples
         WHERE host = ?1 AND sampled_at >= ?2 AND sampled_at < ?2 + 3600
         GROUP BY host",
        params![host, hour],
    )?;
    let prev_hour = hour - 3600;
    c.execute(
        "INSERT OR REPLACE INTO load_samples_hourly
            (host, hour_ts, cpu_avg, cpu_max, mem_avg, mem_max, disk_avg, disk_max)
         SELECT host, ?2,
                avg(cpu_pct), max(cpu_pct),
                avg(mem_pct), max(mem_pct),
                avg(disk_pct), max(disk_pct)
         FROM load_samples
         WHERE host = ?1 AND sampled_at >= ?2 AND sampled_at < ?2 + 3600
         GROUP BY host",
        params![host, prev_hour],
    )?;
    Ok(())
}

/// Latest sample + gate state for one host.
pub fn latest(c: &Connection, host: &str) -> Result<Option<(LoadSample, GateState)>> {
    let mut st = c.prepare(
        "SELECT sampled_at, cpu_pct, mem_pct, disk_pct, gate
         FROM load_samples WHERE host = ?1
         ORDER BY sampled_at DESC LIMIT 1",
    )?;
    st.query_row(params![host], |r| {
        let gate = r.get::<_, String>(4)?;
        Ok((
            LoadSample {
                sampled_at: r.get(0)?,
                cpu_pct: r.get(1)?,
                mem_pct: r.get(2)?,
                disk_pct: r.get(3)?,
            },
            GateState::from_str(&gate).unwrap_or(GateState::Open),
        ))
    })
    .optional()
    .map_err(Into::into)
}

/// Samples of one host within the window [now - window_secs, now],
/// ascending by time — the decide() input shape.
pub fn recent(
    c: &Connection,
    host: &str,
    window_secs: i64,
    now: i64,
) -> Result<Vec<LoadSample>> {
    let mut st = c.prepare(
        "SELECT sampled_at, cpu_pct, mem_pct, disk_pct
         FROM load_samples
         WHERE host = ?1 AND sampled_at >= ?2 AND sampled_at <= ?3
         ORDER BY sampled_at ASC",
    )?;
    let rows = st.query_map(params![host, now - window_secs, now], |r| {
        Ok(LoadSample {
            sampled_at: r.get(0)?,
            cpu_pct: r.get(1)?,
            mem_pct: r.get(2)?,
            disk_pct: r.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
    .map_err(Into::into)
}

/// Latest sample per host — the `fleetd load` table face.
pub fn table(c: &Connection) -> Result<Vec<(String, LoadSample, GateState)>> {
    // One row per host: the newest sample, ties (same-second writes from
    // the boot sample and the cron sample) broken by rowid — a max()
    // subquery alone matches both tied rows and the board showed the host
    // twice (observed on the isolated drain-acceptance serve, 2026-12-03).
    let mut st = c.prepare(
        "SELECT host, sampled_at, cpu_pct, mem_pct, disk_pct, gate
         FROM load_samples
         WHERE rowid = (SELECT s2.rowid FROM load_samples s2
                        WHERE s2.host = load_samples.host
                        ORDER BY s2.sampled_at DESC, s2.rowid DESC LIMIT 1)
         ORDER BY host",
    )?;
    let rows = st.query_map([], |r| {
        let gate = r.get::<_, String>(5)?;
        Ok((
            r.get::<_, String>(0)?,
            LoadSample {
                sampled_at: r.get(1)?,
                cpu_pct: r.get(2)?,
                mem_pct: r.get(3)?,
                disk_pct: r.get(4)?,
            },
            GateState::from_str(&gate).unwrap_or(GateState::Open),
        ))
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
    .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::migrate;
    use fleetd_core::loadgate::LoadGateConfig;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA busy_timeout=2000;").unwrap();
        migrate(&c).unwrap();
        c
    }

    fn s(cpu: f64, mem: f64, disk: f64, at: i64) -> LoadSample {
        LoadSample { cpu_pct: cpu, mem_pct: mem, disk_pct: disk, sampled_at: at }
    }

    #[test]
    fn record_keeps_latest_gate_and_recent_window() {
        let c = mem_db();
        record(&c, "local", &s(10.0, 10.0, 10.0, 1000), GateState::Open).unwrap();
        record(&c, "local", &s(90.0, 10.0, 10.0, 1100), GateState::Slow).unwrap();
        let (sample, gate) = latest(&c, "local").unwrap().unwrap();
        assert_eq!(sample.cpu_pct, 90.0);
        assert_eq!(gate, GateState::Slow);
        // recent returns ascending within the window only
        let win = recent(&c, "local", 90, 1100).unwrap();
        assert_eq!(win.len(), 1, "t=1000 sample is outside a 90s window");
        assert_eq!(recent(&c, "local", 500, 1100).unwrap().len(), 2);
        assert!(recent(&c, "ghost", 500, 1100).unwrap().is_empty());
    }

    #[test]
    fn retention_purges_old_raw_and_rollup_stays() {
        let c = mem_db();
        let now = now_secs();
        record(&c, "local", &s(5.0, 5.0, 5.0, now - RAW_KEEP_SECS - 10), GateState::Open).unwrap();
        record(&c, "local", &s(6.0, 6.0, 6.0, now), GateState::Open).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM load_samples", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "raw rows beyond 24h are purged on write");
        // hourly rollup carries the aggregated old hour for the 7d window
        let n: i64 = c
            .query_row("SELECT count(*) FROM load_samples_hourly", [], |r| r.get(0))
            .unwrap();
        assert!(n >= 1, "rollup rows exist");
    }

    #[test]
    fn table_face_reads_latest_per_host() {
        let c = mem_db();
        record(&c, "a", &s(1.0, 1.0, 1.0, 100), GateState::Open).unwrap();
        record(&c, "a", &s(2.0, 2.0, 2.0, 200), GateState::Paused).unwrap();
        record(&c, "b", &s(3.0, 3.0, 3.0, 150), GateState::Frozen).unwrap();
        let t = table(&c).unwrap();
        assert_eq!(t.len(), 2);
        let a = t.iter().find(|(h, _, _)| h == "a").unwrap();
        assert_eq!(a.1.cpu_pct, 2.0);
        assert_eq!(a.2, GateState::Paused);
        let b = t.iter().find(|(h, _, _)| h == "b").unwrap();
        assert_eq!(b.2, GateState::Frozen);
    }

    #[test]
    fn gate_config_defaults_flow_through_decide() {
        // store layer only carries the structs; sanity: config -> decide end
        // to end so a refactor cannot silently detach the wiring.
        let cfg = LoadGateConfig::default();
        let h = vec![s(10.0, 10.0, 95.0, 1000)];
        let v = fleetd_core::loadgate::decide(&h, &cfg, 1000, None);
        assert_eq!(v.state, GateState::Frozen);
    }
}
