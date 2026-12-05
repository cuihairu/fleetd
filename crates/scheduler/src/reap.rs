//! Dead-row reaper (DASH-TRUTH-001 ③). The tasks-table reaper existed
//! (BOARD-R3, `ledger::close_stale_tasks`) and had two drivers — the
//! machine-pool tick (idle whenever no machine jobs flow) and a manual
//! backfill subcommand — so dispatched rows piled up for days: 95 of them
//! on 2026-12-05, 76 over a day old, plus 31 done dispatch rows missing
//! their finish stamp, and every face that counts open work counted the
//! corpses. This module's resident loop runs unconditionally:
//! quiet-log tasks rows and unsignalled rows past the hard age stamp
//! 'skipped' (the reaper never saw a finish report, so it must not write
//! 'done'), and finished dispatch rows missing their finished_at get the
//! stamp that takes them out of the in-flight count.

use store::ledger;

/// One pass every 15 minutes: the probe budget per pass is small (one ssh
/// stat per (host, repo) group) and the rows it closes are hours old —
/// no need for tighter.
pub const TICK_SECS: u64 = 900;

/// A dispatch whose repo log has been quiet for 6 h is over (the task
/// book's horizon: a turn runs minutes to low hours, never six).
pub const IDLE_SECS: u64 = 6 * 3600;

/// No signal at all (unknown or unreachable host): rows past this age are
/// dead by any operator standard — a live turn never runs two days.
pub const HARD_AGE_SECS: i64 = 48 * 3600;

/// Probe cap per pass (the stale_task_rows LIMIT): a 300-row orphan
/// backlog costs ~10 probes a pass, not 300; the next pass continues.
const LIMIT: u32 = 50;

/// One reap pass against an explicit connection and host list — the
/// testable core. Returns (tasks closed, dispatch finishes stamped).
pub fn reap_round_at(
    c: &rusqlite::Connection,
    hosts: &[fleetd_core::config::Host],
    now: i64,
) -> (usize, usize) {
    let tasks = ledger::close_stale_tasks(c, hosts, now, IDLE_SECS, HARD_AGE_SECS, LIMIT)
        .map(|ids| ids.len())
        .unwrap_or(0);
    let stamped = ledger::normalize_dispatch_finishes(c, now).unwrap_or(0);
    (tasks, stamped)
}

/// The production pass: the live ledger plus the default fleet.toml roster.
pub fn reap_round() -> (usize, usize) {
    let Ok(c) = ledger::open() else {
        return (0, 0);
    };
    let hosts = fleetd_core::config::FleetConfig::load(None)
        .map(|cfg| cfg.hosts)
        .unwrap_or_default();
    reap_round_at(&c, &hosts, store::loadsample::now_secs())
}

/// Run forever, one pass per tick. The serve process spawns this beside the
/// presence watch; every close lands in the ledger the same faces read, so
/// the board heals without a restart.
pub fn watch_forever() -> ! {
    loop {
        let (tasks, stamped) = reap_round();
        if tasks > 0 || stamped > 0 {
            eprintln!(
                "reap: closed {tasks} dead task row(s), stamped {stamped} missing finish(es)"
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(TICK_SECS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reap_host(dir: &std::path::Path) -> fleetd_core::config::Host {
        fleetd_core::config::Host {
            name: "reap-host".into(),
            ssh: "local".into(),
            max_concurrent: 1,
            os: "linux".into(),
            workdir: String::new(),
            scratch: dir.to_string_lossy().to_string(),
            cleanup_hours: 0,
            jump: String::new(),
            iroh_id: None,
            repo: Vec::new(),
        }
    }

    fn seed_task(c: &rusqlite::Connection, id: &str, host: &str, repo: &str, created_at: i64) {
        c.execute(
            "INSERT INTO tasks (id, host, repo, task_file, state, created_at)
             VALUES (?1, ?2, ?3, 'x', 'dispatched', ?4)",
            rusqlite::params![id, host, repo, created_at],
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn age_file(path: &std::path::Path, epoch: i64) {
        std::process::Command::new("touch")
            .args(["-d", &format!("@{epoch}")])
            .arg(path)
            .status()
            .expect("touch");
    }

    #[test]
    fn reap_round_closes_dead_tasks_and_stamps_missing_finishes() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        ledger::migrate(&c).unwrap();
        let now = 2_000_000_i64;
        // A quiet log (old mtime) answers for the whole repo group.
        let dir = std::env::temp_dir().join(format!("reap-round-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fleetd-stale.log"), "finished\n").unwrap();
        age_file(&dir.join("fleetd-stale.log"), now - 100_000);
        // The quiet-log group closes as skipped (the row must also clear
        // the 6 h launch grace — a 1 h-old row is not a candidate yet);
        // the unreachable ghost past the hard age closes too; the young
        // ghost waits.
        seed_task(&c, "100-stale", "reap-host", "stale", now - 10 * 3600);
        seed_task(&c, "200-ancient-ghost", "no-such-host", "ghost", now - 200_000);
        seed_task(&c, "300-young-ghost", "no-such-host", "ghost", now - 3600);
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at, state) VALUES ('kode','k1',100,'done')",
            [],
        )
        .unwrap();
        let hosts = vec![reap_host(&dir)];
        let (tasks, stamped) = reap_round_at(&c, &hosts, now);
        assert_eq!(tasks, 2, "quiet-log + ancient unsignalled: {tasks}");
        assert_eq!(stamped, 1, "the done row without a finish stamp: {stamped}");
        let state = |id: &str| -> String {
            c.query_row("SELECT state FROM tasks WHERE id = ?1", [id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(state("100-stale"), "skipped");
        assert_eq!(state("200-ancient-ghost"), "skipped");
        assert_eq!(state("300-young-ghost"), "dispatched");
        assert_eq!(ledger::in_flight_count_at(&c), 0, "the corpse stopped flying");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
