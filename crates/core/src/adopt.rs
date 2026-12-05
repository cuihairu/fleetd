//! Adopted jobs (MACHINE-ACCOUNTING-001): the dispatch CLI is a one-shot
//! process — its machine pool dies right after delivery, so /v1/machines
//! (served by the resident flagship from ITS pool) never saw CLI-routed
//! jobs and the machine cards read 0 running while agents really work.
//! The CLI now hands each delivered job to the flagship over the local
//! socket (`POST /v1/machines/adopt`); the flagship counts adopted jobs in
//! its machines snapshot until the seat's Stop-hook event releases them
//! (agent finished), an explicit release, or the TTL expires (a killed
//! agent never posts its Stop hook).
//!
//! All functions take the clock as a parameter so tests pin time instead of
//! sleeping, and every value is derived from one Vec behind a mutex — no
//! background task, the readers (snapshot tick, adopt face) do the work.

use crate::machine::MachineStat;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// One CLI machine-route dispatch adopted by the flagship.
#[derive(Debug, Clone, PartialEq)]
pub struct AdoptedJob {
    pub job_id: String,
    pub machine: String,
    pub seat: String,
    pub adopted_at: i64,
}

/// Adopted entries older than this drop out of the count even without a
/// release. A killed agent never posts its Stop hook, and a running count
/// that never comes down is worse than one that briefly under-reports.
pub const ADOPT_TTL_SECS: i64 = 24 * 3600;

static ADOPTED: OnceLock<Mutex<Vec<AdoptedJob>>> = OnceLock::new();

fn registry() -> &'static Mutex<Vec<AdoptedJob>> {
    ADOPTED.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register one delivered CLI job. Duplicate job_ids are ignored (a CLI
/// retry must not double-count). Returns the machine's adopted running
/// count after the insert, so the caller can answer "how many now" without
/// a second locked read.
pub fn adopt(job_id: &str, machine: &str, seat: &str, now_secs: i64) -> usize {
    let mut reg = registry().lock().unwrap();
    if reg.iter().any(|j| j.job_id == job_id) {
        return live_count(&reg, machine, now_secs);
    }
    reg.push(AdoptedJob {
        job_id: job_id.to_string(),
        machine: machine.to_string(),
        seat: seat.to_string(),
        adopted_at: now_secs,
    });
    live_count(&reg, machine, now_secs)
}

/// The seat's agent posted its Stop hook at `event_ts` — drop that seat's
/// adopted jobs adopted at or before the event. The time guard keeps an old
/// stop event (read from the ledger after a quiet stretch) from releasing a
/// job adopted moments later. One seat can hold jobs on N machines at once
/// and the event carries no host, so the release is per seat; the TTL
/// bounds the over-release window. Returns entries removed.
pub fn release_seat_at(seat: &str, event_ts: i64) -> usize {
    let mut reg = registry().lock().unwrap();
    let before = reg.len();
    reg.retain(|j| !(j.seat == seat && j.adopted_at <= event_ts));
    before - reg.len()
}

/// Unconditional seat release (operator release face / test cleanup).
pub fn release_seat(seat: &str) -> usize {
    let mut reg = registry().lock().unwrap();
    let before = reg.len();
    reg.retain(|j| j.seat != seat);
    before - reg.len()
}

/// Drop one adopted job by id (operator release face / tests). True when a
/// row matched.
pub fn release_job(job_id: &str) -> bool {
    let mut reg = registry().lock().unwrap();
    let before = reg.len();
    reg.retain(|j| j.job_id != job_id);
    before != reg.len()
}

/// The live (TTL-filtered) adopted rows, for the reconcile reaper.
pub fn adopted_jobs(now_secs: i64) -> Vec<AdoptedJob> {
    let mut reg = registry().lock().unwrap();
    reg.retain(|j| now_secs - j.adopted_at < ADOPT_TTL_SECS);
    reg.clone()
}

/// BOARD-R2: release adopted jobs whose seat log has gone quiet — a
/// headless `claude -p` turn posts no Stop hook, so without this the
/// machine cards' running never falls until the 24h TTL (2026-12-05 field
/// evidence: 30 s double sample read 9 -> 9 while the process count was
/// 0). One probe round per adopted job over the host channel; the shared
/// [`crate::jobstatus::log_is_quiet`] rule decides. A probe with no
/// signal (host unreachable, log not there yet) never reaps — a missing
/// log must not read as a finished job. Unknown machines are skipped.
/// Returns the reaped job ids.
pub fn reap_quiet(hosts: &[crate::config::Host], now_secs: i64, idle_secs: u64) -> Vec<String> {
    let mut reaped = Vec::new();
    for job in adopted_jobs(now_secs) {
        let Some(host) = hosts.iter().find(|h| h.name == job.machine) else {
            continue;
        };
        let sample = crate::jobstatus::probe_log(host, &job.seat);
        if crate::jobstatus::log_is_quiet(&sample, idle_secs) && release_job(&job.job_id) {
            reaped.push(job.job_id);
        }
    }
    reaped
}

/// Adopted running count per machine id. Expired entries are evicted here —
/// the reader owns the clock sweep, so there is no background task to
/// restart and a killed agent's row cannot accumulate forever.
pub fn running_by_machine(now_secs: i64) -> HashMap<String, usize> {
    let mut reg = registry().lock().unwrap();
    reg.retain(|j| now_secs - j.adopted_at < ADOPT_TTL_SECS);
    let mut out: HashMap<String, usize> = HashMap::new();
    for j in reg.iter() {
        *out.entry(j.machine.clone()).or_default() += 1;
    }
    out
}

/// Merge the adopted counts into a machines snapshot. The resident pool's
/// mailbox stays authoritative for queued/slots (adopted jobs launched
/// outside that mailbox); only `running` grows, by the machine's live
/// adopted count.
pub fn merge_into(mut stats: Vec<MachineStat>, now_secs: i64) -> Vec<MachineStat> {
    let adopted = running_by_machine(now_secs);
    if adopted.is_empty() {
        return stats;
    }
    for m in stats.iter_mut() {
        if let Some(n) = adopted.get(&m.id) {
            m.running += *n;
        }
    }
    stats
}

fn live_count(reg: &[AdoptedJob], machine: &str, now_secs: i64) -> usize {
    reg.iter()
        .filter(|j| j.machine == machine && now_secs - j.adopted_at < ADOPT_TTL_SECS)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The registry is process-global and tests run in parallel threads, and
    // one test's clock sweep (running_by_machine evicts expired rows) would
    // otherwise wipe rows another parallel test just adopted. Unique
    // seat/machine ids keep counts apart; this lock keeps clock sweeps from
    // crossing test boundaries.
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            release_seat(&self.0);
        }
    }

    #[test]
    fn adopted_job_counts_in_merge_and_releases_on_seat_hook() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let seat = "adopt-merge";
        let machine = "adopt-merge-host";
        let _c = Cleanup(seat.to_string());
        assert_eq!(adopt("j1", machine, seat, 1000), 1);
        let stats = vec![MachineStat {
            id: machine.into(),
            channel: "ssh:coding".into(),
            os: "linux".into(),
            executors: vec!["claude".into()],
            tags: vec!["linux".into()],
            running: 2,
            queued: 0,
            slots: 4,
        }];
        let merged = merge_into(stats.clone(), 1000);
        assert_eq!(merged[0].running, 3, "adopted job adds to the pool's own count");
        assert_eq!(merged[0].queued, 0, "mailbox depth stays pool-authoritative");
        assert_eq!(merged[0].slots, 4);
        // A machine with no adopted jobs is untouched.
        let mut other = stats[0].clone();
        other.id = "adopt-merge-other-host".into();
        assert_eq!(merge_into(vec![other], 1000)[0].running, 2);
        // The seat's Stop hook drops it.
        assert_eq!(release_seat(seat), 1);
        assert_eq!(merge_into(stats, 1000)[0].running, 2);
        assert_eq!(release_seat(seat), 0, "second release finds nothing");
    }

    #[test]
    fn duplicate_job_id_does_not_double_count() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let seat = "adopt-dedup";
        let machine = "adopt-dedup-host";
        let _c = Cleanup(seat.to_string());
        assert_eq!(adopt("j-dup", machine, seat, 1000), 1);
        assert_eq!(adopt("j-dup", machine, seat, 1000), 1, "same job_id ignored");
        assert_eq!(adopt("j-other", machine, seat, 1000), 2);
        assert_eq!(release_seat(seat), 2);
    }

    #[test]
    fn ttl_expires_stale_entries_without_a_release() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let seat = "adopt-ttl";
        let machine = "adopt-ttl-host";
        let _c = Cleanup(seat.to_string());
        adopt("j-stale", machine, seat, 1000);
        assert_eq!(running_by_machine(1000 + ADOPT_TTL_SECS - 1)[machine], 1);
        assert!(
            !running_by_machine(1000 + ADOPT_TTL_SECS).contains_key(machine),
            "TTL drops the entry"
        );
        // The sweep evicted the row, so the same id can be adopted again
        // (a CLI retry after a TTL gap must not be swallowed by dedup).
        assert_eq!(adopt("j-stale", machine, seat, 1000 + ADOPT_TTL_SECS), 1);
        assert_eq!(release_seat(seat), 1);
    }

    #[test]
    fn event_release_respects_the_adoption_time_guard() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let seat = "adopt-guard";
        let machine = "adopt-guard-host";
        let _c = Cleanup(seat.to_string());
        adopt("j-new", machine, seat, 2000);
        // An event ingested before the adoption must not release it (the
        // ledger drain replays finish events, including old ones).
        assert_eq!(release_seat_at(seat, 1000), 0);
        assert_eq!(running_by_machine(2000).get(machine), Some(&1));
        // An event at/after the adoption does.
        assert_eq!(release_seat_at(seat, 2000), 1);
        assert_eq!(running_by_machine(2000).get(machine), None);
        assert_eq!(release_seat(seat), 0);
    }

    #[test]
    fn release_job_drops_one_row_and_reports_the_miss() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let seat = "adopt-release-job";
        let _c = Cleanup(seat.to_string());
        adopt("j-a", "adopt-rj-host-a", seat, 1000);
        adopt("j-b", "adopt-rj-host-b", seat, 1000);
        assert!(release_job("j-a"));
        assert!(!release_job("j-a"), "already gone");
        assert_eq!(running_by_machine(1000).get("adopt-rj-host-a"), None);
        assert_eq!(running_by_machine(1000).get("adopt-rj-host-b"), Some(&1));
        assert_eq!(release_seat(seat), 1);
    }

    #[test]
    fn empty_registry_merges_to_the_same_snapshot() {
        let _serial = TEST_SERIAL.lock().unwrap();
        release_seat("adopt-empty-nonexistent-seat");
        let stats = vec![MachineStat {
            id: "adopt-empty-host".into(),
            channel: "ssh:coding".into(),
            os: "linux".into(),
            executors: vec!["claude".into()],
            tags: vec!["linux".into()],
            running: 0,
            queued: 1,
            slots: 4,
        }];
        assert_eq!(merge_into(stats, 1000)[0].running, 0);
    }

    #[cfg(unix)]
    fn reap_host(scratch: &std::path::Path) -> crate::config::Host {
        crate::config::Host {
            name: "reap-host".into(),
            ssh: "local".into(),
            max_concurrent: 1,
            os: "linux".into(),
            workdir: String::new(),
            scratch: scratch.to_string_lossy().to_string(),
            cleanup_hours: 0,
            jump: String::new(),
            iroh_id: None,
            repo: Vec::new(),
        }
    }

    /// Age a file's mtime into the past (std has no mtime setter; touch is
    /// the same lever the cleanup jobs use).
    #[cfg(unix)]
    fn age_file(path: &std::path::Path, epoch: i64) {
        std::process::Command::new("touch")
            .args(["-d", &format!("@{epoch}")])
            .arg(path)
            .status()
            .expect("touch");
    }

    #[cfg(unix)]
    #[test]
    fn reap_quiet_releases_a_stale_log_and_keeps_a_warm_one() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let seat = "adopt-reap";
        let machine = "reap-host";
        let _c = Cleanup(seat.to_string());
        let dir = std::env::temp_dir().join(format!("b2-reap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = vec![reap_host(&dir)];

        // The probe reads the log named after the job's seat; adopt times
        // sit inside the TTL of the fake `now` the reaper is called with.
        let now = 2_000_000;
        // Warm log (just written): stays adopted.
        std::fs::write(dir.join("fleetd-warm.log"), "working\n").unwrap();
        adopt("j-warm", machine, "warm", now - 60);
        // Stale log: mtime aged well past the idle window (real wall clock
        // minus an old epoch — the probe computes age from the real clock).
        std::fs::write(dir.join("fleetd-stale.log"), "finished\n").unwrap();
        age_file(&dir.join("fleetd-stale.log"), 1_000_000);
        adopt("j-stale", machine, "stale", now - 60);
        // A machine the config does not name is skipped untouched.
        adopt("j-ghost", "no-such-machine", seat, now - 60);

        let reaped = reap_quiet(&hosts, now, 180);
        assert_eq!(reaped, vec!["j-stale".to_string()], "{reaped:?}");
        // The warm row survives; running still counts it.
        assert_eq!(running_by_machine(now).get(machine), Some(&1));
        assert_eq!(release_seat(seat), 1, "the ghost row");
        assert_eq!(release_seat("warm"), 1);
        assert_eq!(release_seat("stale"), 0, "already reaped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn reap_quiet_never_reaps_on_a_missing_log() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let machine = "reap-host";
        let dir = std::env::temp_dir().join(format!("b2-reap-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = vec![reap_host(&dir)];
        // No log file at all: probe reads missing, no signal, no reap.
        let now = 2_000_000;
        adopt("j-nolog", machine, "never-started", now - 60);
        assert!(
            reap_quiet(&hosts, now, 180).is_empty(),
            "a missing log must not read as a finished job"
        );
        assert_eq!(running_by_machine(now).get(machine), Some(&1));
        assert_eq!(release_seat("never-started"), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
