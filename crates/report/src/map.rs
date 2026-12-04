//! Seat-machine map (FLEET-FLEETVIEW-001): the whole fleet's task
//! distribution by machine — machine → seat count → in-flight count →
//! load. Answers "which machines run how many tasks" in one read of the
//! ledger(s); `fleetd fleet map` prints it, `GET /v1/fleet/map` serves the
//! same answer as JSON for the board.
//!
//! Sources: this machine's ledger plus every pulled ship ledger under
//! `<home>/.fleetd/ships/*.db` (the same aggregation set `fleet status`
//! reads). Each ledger's rows are grouped by the seat's `machine` column;
//! rows with no value read as that ledger's owner (the local host name for
//! the self ledger, the ship file stem for pulled copies).

use anyhow::{Context as _, Result};
use rusqlite::Connection;
use serde::Serialize;

use store::ledger;

/// The load gauge of one machine (latest LOADGUARD sample for that host).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoadGauge {
    pub cpu_pct: f64,
    pub mem_pct: f64,
    pub disk_pct: f64,
    pub gate: String,
    /// Seconds since the sample was taken (freshness for the reader).
    pub age_secs: i64,
}

/// One machine's task distribution row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MachineRow {
    /// Registered host name (seats.machine; ledger owner as the fallback).
    pub machine: String,
    /// Seats registered for this machine.
    pub seats: i64,
    /// Open dispatch rows (finished_at IS NULL) across those seats.
    pub inflight: i64,
    /// Queue rows this machine's seats currently hold
    /// (claimed/delivered/review — the working set).
    pub queued: i64,
    /// Latest load sample, when this ledger has one for the machine.
    pub load: Option<LoadGauge>,
}

/// The full map, ready for JSON.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FleetMap {
    pub machines: Vec<MachineRow>,
    pub generated_at: i64,
}

/// Accumulator shared by [from_ledger] and [merge]: the slot for a machine
/// name, created on first sight.
fn slot(machines: &mut Vec<MachineRow>, machine: &str) -> usize {
    if let Some(i) = machines.iter().position(|m| m.machine == machine) {
        return i;
    }
    machines.push(MachineRow {
        machine: machine.to_string(),
        seats: 0,
        inflight: 0,
        queued: 0,
        load: None,
    });
    machines.len() - 1
}

/// One machine-grouped count query, or None when the database cannot
/// answer it (a table or column the snapshot predates).
fn grouped_counts(c: &Connection, sql: &str, fallback: &str) -> Option<Vec<(String, i64)>> {
    let mut st = c.prepare(sql).ok()?;
    let rows = st
        .query_map(rusqlite::params![fallback], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .ok()?;
    rows.collect::<std::result::Result<Vec<_>, _>>().ok()
}

/// Aggregate one ledger into machine rows. `fallback_machine` names the
/// ledger's owner: seat rows whose `machine` is empty (legacy rows between
/// the v22 backfill and the next bootstrap/fire) read as this machine, as
/// do dispatch/queue rows whose seat has no seats row at all.
pub fn from_ledger(c: &Connection, fallback_machine: &str) -> Result<Vec<MachineRow>> {
    let mut machines: Vec<MachineRow> = Vec::new();
    // Seats per machine.
    for (machine, seats) in grouped_counts(
        c,
        "SELECT COALESCE(NULLIF(machine, ''), ?1), COUNT(*) FROM seats GROUP BY 1",
        fallback_machine,
    )
    .context("seats aggregation failed")?
    {
        let i = slot(&mut machines, &machine);
        machines[i].seats = seats;
    }
    // Open dispatches per machine (seat joined through seats.machine).
    for (machine, inflight) in grouped_counts(
        c,
        "SELECT COALESCE(NULLIF(s.machine, ''), ?1), COUNT(*)
         FROM dispatches d LEFT JOIN seats s ON s.seat = d.seat
         WHERE d.finished_at IS NULL GROUP BY 1",
        fallback_machine,
    )
    .context("dispatch aggregation failed")?
    {
        let i = slot(&mut machines, &machine);
        machines[i].inflight = inflight;
    }
    // Held queue rows per machine (claimed_by joined through seats.machine).
    for (machine, queued) in grouped_counts(
        c,
        "SELECT COALESCE(NULLIF(s.machine, ''), ?1), COUNT(*)
         FROM task_queue q LEFT JOIN seats s ON s.seat = q.claimed_by
         WHERE q.status IN ('claimed', 'delivered', 'review') GROUP BY 1",
        fallback_machine,
    )
    .context("queue aggregation failed")?
    {
        let i = slot(&mut machines, &machine);
        machines[i].queued = queued;
    }
    // Load gauge: the latest sample per machine we mention. A machine with
    // no sample (pulled ship ledger older than its sampler, say) carries
    // None — the reader renders it as a dash, not a zero.
    for m in &mut machines {
        m.load = load_gauge(c, &m.machine)?;
    }
    machines.sort_by(|a, b| a.machine.cmp(&b.machine));
    Ok(machines)
}

/// [from_ledger] over a pulled ship snapshot, degrading instead of failing:
/// a snapshot predating the v22 `machine` column (or the queue tables)
/// still contributes what it has — seats fall back to the ledger owner,
/// metrics the snapshot cannot answer read as zero. The live ledger keeps
/// the strict path; a stale copy must not sink the whole map.
pub fn from_snapshot(c: &Connection, fallback_machine: &str) -> Vec<MachineRow> {
    let mut machines: Vec<MachineRow> = Vec::new();
    // Seats: by machine column when the snapshot has one, else all of the
    // snapshot's seats count for its owner.
    let seat_counts = grouped_counts(
        c,
        "SELECT COALESCE(NULLIF(machine, ''), ?1), COUNT(*) FROM seats GROUP BY 1",
        fallback_machine,
    )
    .or_else(|| {
        grouped_counts(
            c,
            "SELECT ?1, COUNT(*) FROM seats",
            fallback_machine,
        )
    })
    .unwrap_or_default();
    for (machine, seats) in seat_counts {
        let i = slot(&mut machines, &machine);
        machines[i].seats = seats;
    }
    // Open dispatches / held queue rows: same queries as the live ledger,
    // skipped wholesale when the snapshot cannot answer them.
    let inflight_counts = grouped_counts(
        c,
        "SELECT COALESCE(NULLIF(s.machine, ''), ?1), COUNT(*)
         FROM dispatches d LEFT JOIN seats s ON s.seat = d.seat
         WHERE d.finished_at IS NULL GROUP BY 1",
        fallback_machine,
    )
    .or_else(|| {
        grouped_counts(
            c,
            "SELECT ?1, COUNT(*) FROM dispatches WHERE finished_at IS NULL",
            fallback_machine,
        )
    });
    if let Some(counts) = inflight_counts {
        for (machine, inflight) in counts {
            let i = slot(&mut machines, &machine);
            machines[i].inflight = inflight;
        }
    }
    if let Some(counts) = grouped_counts(
        c,
        "SELECT COALESCE(NULLIF(s.machine, ''), ?1), COUNT(*)
         FROM task_queue q LEFT JOIN seats s ON s.seat = q.claimed_by
         WHERE q.status IN ('claimed', 'delivered', 'review') GROUP BY 1",
        fallback_machine,
    ) {
        for (machine, queued) in counts {
            let i = slot(&mut machines, &machine);
            machines[i].queued = queued;
        }
    }
    for m in &mut machines {
        m.load = load_gauge(c, &m.machine).unwrap_or(None);
    }
    machines.sort_by(|a, b| a.machine.cmp(&b.machine));
    machines
}

/// Latest load sample for one host, as the map renders it.
fn load_gauge(c: &Connection, host: &str) -> Result<Option<LoadGauge>> {
    let Some((s, g)) = store::loadsample::latest(c, host)? else {
        return Ok(None);
    };
    let now = store::loadsample::now_secs();
    Ok(Some(LoadGauge {
        cpu_pct: s.cpu_pct,
        mem_pct: s.mem_pct,
        disk_pct: s.disk_pct,
        gate: g.as_str().to_string(),
        age_secs: now - s.sampled_at,
    }))
}

/// Merge per-ledger rows into one fleet-wide list: same machine from two
/// ledgers sums its counts, the first seen load sample wins (the self
/// ledger goes first, so a local sample beats a pulled stale one).
pub fn merge(parts: Vec<Vec<MachineRow>>) -> Vec<MachineRow> {
    let mut machines: Vec<MachineRow> = Vec::new();
    for part in parts {
        for row in part {
            let i = slot(&mut machines, &row.machine);
            machines[i].seats += row.seats;
            machines[i].inflight += row.inflight;
            machines[i].queued += row.queued;
            if machines[i].load.is_none() {
                machines[i].load = row.load;
            }
        }
    }
    machines.sort_by(|a, b| a.machine.cmp(&b.machine));
    machines
}

/// The pulled ship ledgers: `<home>/.fleetd/ships/*.db` (same set
/// `fleet status` aggregates). Ship name = file stem.
pub fn ship_ledgers() -> Vec<(String, std::path::PathBuf)> {
    let mut out = Vec::new();
    let ships_dir = std::path::Path::new(&ledger::home_dir()).join(".fleetd/ships");
    let Ok(entries) = std::fs::read_dir(&ships_dir) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().map(|x| x == "db").unwrap_or(false) {
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((name, path));
        }
    }
    out.sort();
    out
}

/// The whole map: self ledger + pulled ship ledgers, merged by machine.
pub fn build() -> Result<FleetMap> {
    let self_machine = fleetd_core::topology::hostname();
    let c = ledger::open()?;
    let mut parts = vec![from_ledger(&c, &self_machine)?];
    for (ship, path) in ship_ledgers() {
        // Pulled copies open raw (no migrate — a ship ledger is a snapshot,
        // not writable state) and degrade instead of failing: one that
        // predates a table this query needs still contributes its seats.
        if let Ok(sc) = Connection::open(&path) {
            parts.push(from_snapshot(&sc, &ship));
        }
    }
    Ok(FleetMap {
        machines: merge(parts),
        generated_at: store::loadsample::now_secs(),
    })
}

/// The map as the JSON body `/v1/fleet/map` serves.
pub fn build_json() -> Result<String> {
    Ok(serde_json::to_string(&build()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    use fleetd_core::loadgate::{GateState, LoadSample};
    use store::loadsample;

    /// A scratch ledger at the head schema in its own directory (no
    /// FLEETD_DB env — tests must not race the shared env var).
    fn scratch(dir: &std::path::Path) -> Connection {
        let path = dir.join("ledger.db");
        ledger::open_at(&path).unwrap()
    }

    fn seat(c: &Connection, name: &str, machine: Option<&str>) {
        c.execute(
            "INSERT INTO seats (seat, cwd, status, machine, updated_at)
             VALUES (?1, '/tmp', 'idle', ?2, 0)",
            rusqlite::params![name, machine],
        )
        .unwrap();
    }

    fn open_dispatch(c: &Connection, seat: &str, tag: &str) {
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at, state)
             VALUES (?1, ?2, 0, 'active')",
            rusqlite::params![seat, tag],
        )
        .unwrap();
    }

    fn queue_row(c: &Connection, id: &str, status: &str, claimed_by: Option<&str>) {
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, priority, status, claimed_by, created_at)
             VALUES (?1, 'demo', 'tasks/demo.md', 5, ?2, ?3, 0)",
            rusqlite::params![id, status, claimed_by],
        )
        .unwrap();
    }

    fn sample(c: &Connection, host: &str, cpu: f64) {
        loadsample::record(
            c,
            host,
            &LoadSample {
                sampled_at: loadsample::now_secs(),
                cpu_pct: cpu,
                mem_pct: 40.0,
                disk_pct: 30.0,
            },
            GateState::Open,
        )
        .unwrap();
    }

    #[test]
    fn from_ledger_groups_rows_by_machine_column() {
        let dir = std::env::temp_dir().join(format!("fleetd-map-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = scratch(&dir);
        seat(&c, "kode", Some("coding"));
        seat(&c, "falcon", Some("coding"));
        seat(&c, "legacy-seat", None); // reads as the fallback machine
        open_dispatch(&c, "kode", "T1");
        open_dispatch(&c, "falcon", "T2");
        queue_row(&c, "q1", "claimed", Some("kode"));
        queue_row(&c, "q2", "review", Some("falcon"));
        queue_row(&c, "q3", "done", Some("kode")); // terminal: never counted
        sample(&c, "coding", 12.5);
        sample(&c, "cuihairu-pc", 8.0); // fallback machine load

        let rows = from_ledger(&c, "cuihairu-pc").unwrap();
        let coding = rows.iter().find(|r| r.machine == "coding").unwrap();
        assert_eq!(coding.seats, 2);
        assert_eq!(coding.inflight, 2);
        assert_eq!(coding.queued, 2);
        let gauge = coding.load.as_ref().unwrap();
        assert_eq!(gauge.cpu_pct, 12.5);
        assert_eq!(gauge.gate, "open");
        let fallback = rows.iter().find(|r| r.machine == "cuihairu-pc").unwrap();
        assert_eq!(fallback.seats, 1);
        assert_eq!(fallback.inflight, 0);
        assert_eq!(fallback.queued, 0);
        assert!(fallback.load.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn from_snapshot_degrades_over_a_legacy_ship_ledger() {
        // A pulled snapshot like the real work-runner copy: seats/dispatches
        // only, no machine column, no task_queue, no load_samples. It must
        // still surface its seats under its owner's name — not sink the map.
        let dir = std::env::temp_dir().join(format!("fleetd-map-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = Connection::open(dir.join("ship.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE seats (seat TEXT PRIMARY KEY, cwd TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'idle', updated_at INTEGER NOT NULL);
             CREATE TABLE dispatches (id INTEGER PRIMARY KEY AUTOINCREMENT,
                seat TEXT NOT NULL, tag TEXT NOT NULL, fired_at INTEGER NOT NULL,
                finished_at INTEGER);
             INSERT INTO seats VALUES ('alpha', '/w/alpha', 'idle', 0);
             INSERT INTO seats VALUES ('beta', '/w/beta', 'idle', 0);
             INSERT INTO dispatches (seat, tag, fired_at) VALUES ('alpha', 'T1', 0);",
        )
        .unwrap();
        let rows = from_snapshot(&c, "work-runner");
        let wr = rows.iter().find(|r| r.machine == "work-runner").unwrap();
        assert_eq!(wr.seats, 2);
        assert_eq!(wr.inflight, 1);
        assert_eq!(wr.queued, 0);
        assert!(wr.load.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn merge_sums_one_machine_seen_by_two_ledgers() {
        let self_rows = vec![MachineRow {
            machine: "coding".into(),
            seats: 2,
            inflight: 1,
            queued: 1,
            load: Some(LoadGauge {
                cpu_pct: 9.0,
                mem_pct: 40.0,
                disk_pct: 30.0,
                gate: "open".into(),
                age_secs: 3,
            }),
        }];
        let ship_rows = vec![
            MachineRow {
                machine: "coding".into(),
                seats: 1,
                inflight: 1,
                queued: 0,
                load: Some(LoadGauge {
                    cpu_pct: 99.0,
                    mem_pct: 40.0,
                    disk_pct: 30.0,
                    gate: "open".into(),
                    age_secs: 3600,
                }),
            },
            MachineRow {
                machine: "work-runner".into(),
                seats: 3,
                inflight: 0,
                queued: 2,
                load: None,
            },
        ];
        let merged = merge(vec![self_rows, ship_rows]);
        assert_eq!(merged.len(), 2);
        let coding = merged.iter().find(|r| r.machine == "coding").unwrap();
        assert_eq!(coding.seats, 3);
        assert_eq!(coding.inflight, 2);
        assert_eq!(coding.queued, 1);
        // The self ledger's sample wins over the pulled stale one.
        assert_eq!(coding.load.as_ref().unwrap().cpu_pct, 9.0);
        let wr = merged.iter().find(|r| r.machine == "work-runner").unwrap();
        assert_eq!(wr.seats, 3);
        assert!(wr.load.is_none());
    }

    #[test]
    fn build_json_round_trips_the_machine_shape() {
        let dir = std::env::temp_dir().join(format!("fleetd-map-json-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = scratch(&dir);
        seat(&c, "kode", Some("coding"));
        let map = FleetMap {
            machines: from_ledger(&c, "coding").unwrap(),
            generated_at: 1,
        };
        let j = serde_json::to_string(&map).unwrap();
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["machines"][0]["machine"], "coding");
        assert_eq!(v["machines"][0]["seats"], 1);
        assert!(v["machines"][0]["load"].is_null(), "no sample -> null load");
        std::fs::remove_dir_all(&dir).ok();
    }
}
