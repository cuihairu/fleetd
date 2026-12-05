//! job status (BOARD-R1): classify a dispatched job from its remote seat log.
//!
//! The ADOPTED receipt only proves the launch was handed over; after that
//! the operator had no way to tell "started / finished / never started"
//! apart (2026-12-04/05 field evidence: 30+ dispatches read as ADOPTED
//! while the coding-side process count said zero, and the seat logs later
//! proved every one had run to completion). This module is the decision
//! core of the `fleetd job status <dispatch-id>` face:
//!
//! - [`remote_log_path`] — where the seat log lives on the machine
//!   (`<scratch>/fleetd-<seat>.log`, the HeadlessExecutor convention);
//! - [`probe_command`] / [`parse_probe`] — one host-run round trip that
//!   returns mtime age, byte size and the tail lines, per OS;
//! - [`verdict`] — the pure classifier: a ledger-terminal row reads done,
//!   a log that grew between two samples reads running, a log whose last
//!   write is older than [`IDLE_DONE_SECS`] reads done, anything else is
//!   unknown instead of a guess.
//!
//! Pure std, no IO: the host run face stays in hostexec and the ledger
//! reader in store, so tests feed fabricated samples.

/// A log with no write for this long reads as finished. `claude -p` turns
/// print per step while they work, so three quiet minutes after a dispatch
/// means the turn has ended (or died) either way. A run that stays silent
/// for three minutes mid-flight misreads as done — accepted blind spot,
/// the tail lines are printed right above the verdict for exactly that.
pub const IDLE_DONE_SECS: u64 = 180;

/// BOARD-R3: the reconcile reaper for dispatched task rows waits this long
/// before trusting a quiet log. Wider than [`IDLE_DONE_SECS`] on purpose —
/// a wrong done here buries a ledger row until someone re-dispatches, while
/// the machines running count only leans on this to drop a card number.
/// The taskbook names 15 minutes; the fast path stays the launcher's
/// job-done callback, which fires the moment claude exits.
pub const STALE_DONE_SECS: u64 = 900;

/// Wall clock in whole seconds — the unit every age comparison here speaks.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The shared idle rule (BOARD-R1's verdict and BOARD-R2's machines reaper
/// decide with the same function, not two hand-rolled thresholds): a log
/// whose last write is at least `idle_secs` old has gone quiet. A missing
/// or unreadable mtime is NOT quiet — no signal never reaps.
pub fn log_is_quiet(sample: &ProbeSample, idle_secs: u64) -> bool {
    matches!(sample.age_secs, Some(age) if age >= idle_secs)
}

/// One full probe round against a host: name the seat log, run the stat
/// face over the host channel, parse into a sample. Probe failures read as
/// a missing sample (the callers decide what no-signal means). Shared by
/// the CLI `job status` face and the machines reconcile reaper (BOARD-R2).
pub fn probe_log(host: &crate::config::Host, repo: &str) -> ProbeSample {
    let log = remote_log_path(&host.scratch_dir(), repo);
    match crate::hostexec::run(host, &probe_command(&host.os, &log), 15) {
        Ok(out) => parse_probe(&host.os, &out.stdout, now_secs()),
        Err(_) => ProbeSample::missing(),
    }
}

/// One sample of the remote seat log. `None` fields mean "could not be
/// read", not zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSample {
    /// Seconds since the log's last write (now - mtime).
    pub age_secs: Option<u64>,
    /// Log size in bytes.
    pub size_bytes: Option<u64>,
    /// Last lines of the log, in order (at most three).
    pub tail: Vec<String>,
}

impl ProbeSample {
    /// The sample for a log that is not there (or could not be stated).
    pub fn missing() -> Self {
        Self {
            age_secs: None,
            size_bytes: None,
            tail: Vec::new(),
        }
    }
}

/// The status face's answer for one dispatch row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The turn is writing (or just wrote) to the log.
    Running,
    /// The ledger row is terminal, or the log stopped growing and went
    /// quiet past [`IDLE_DONE_SECS`].
    Done,
    /// The log says nothing usable — say so instead of guessing.
    Unknown(String),
}

impl Verdict {
    /// The single word the CLI prints after `VERDICT`.
    pub fn word(&self) -> &'static str {
        match self {
            Verdict::Running => "running",
            Verdict::Done => "done",
            Verdict::Unknown(_) => "unknown",
        }
    }

    /// The one-line why, printed after the word.
    pub fn reason(&self) -> &str {
        match self {
            Verdict::Running => "the seat log is being written",
            Verdict::Done => "the log went quiet past the idle threshold, or the ledger row is terminal",
            Verdict::Unknown(r) => r,
        }
    }
}

/// The seat log path on a machine whose scratch dir is `scratch`: the
/// HeadlessExecutor writes `<scratch>/fleetd-<seat>.log`. The separator
/// follows the scratch string (a windows scratch carries backslashes), and
/// a trailing separator is tolerated.
pub fn remote_log_path(scratch: &str, seat: &str) -> String {
    let sep = if scratch.contains('\\') { '\\' } else { '/' };
    let trimmed = scratch.trim_end_matches(['/', '\\']);
    format!("{trimmed}{sep}fleetd-{seat}.log")
}

/// The one remote command that states mtime age, byte size and the tail
/// lines of `log`, per OS. Both shapes print a `--TAIL--` marker, the
/// stats before it and the tail after, so [`parse_probe`] is OS-shape
/// only. Windows rides the cmd-wrapped powershell face (single-quoted
/// path, log_tail's proven shape); linux rides stat + tail.
pub fn probe_command(os: &str, log: &str) -> String {
    if os == "windows" {
        format!(
            "powershell -NoProfile -Command \"$i=Get-Item -LiteralPath '{log}' \
             -ErrorAction SilentlyContinue; if($i){{ \
             Write-Output ('AGE '+[int]([DateTime]::UtcNow-$i.LastWriteTimeUtc).TotalSeconds); \
             Write-Output ('SIZE '+$i.Length) }} else {{ Write-Output 'MISSING' }}; \
             Write-Output '--TAIL--'; \
             if($i){{ Get-Content -LiteralPath '{log}' -Tail 3 -Encoding UTF8 }}\""
        )
    } else {
        format!(
            "stat -c '%Y %s' '{log}' 2>/dev/null || echo MISSING; \
             echo '--TAIL--'; tail -n 3 '{log}' 2>/dev/null"
        )
    }
}

/// Parse one probe round's cleaned stdout into a sample. `now` anchors the
/// linux face (stat prints the raw mtime epoch; age is computed here),
/// while the windows face prints its age directly. A `MISSING` line, or
/// no stat line at all, reads as a log that is not there.
pub fn parse_probe(os: &str, output: &str, now: u64) -> ProbeSample {
    let mut sample = ProbeSample::missing();
    let mut in_tail = false;
    for line in output.lines() {
        let line = line.trim_end_matches('\r').trim_end();
        if line == "--TAIL--" {
            in_tail = true;
            continue;
        }
        if in_tail {
            sample.tail.push(line.to_string());
            continue;
        }
        if line == "MISSING" {
            continue;
        }
        if os == "windows" {
            if let Some(rest) = line.strip_prefix("AGE ") {
                // A clock behind the file mtime yields a negative age;
                // clamp instead of failing the whole probe.
                sample.age_secs = rest.trim().parse::<i64>().ok().map(|v| v.max(0) as u64);
            } else if let Some(rest) = line.strip_prefix("SIZE ") {
                sample.size_bytes = rest.trim().parse::<u64>().ok();
            }
        } else if sample.size_bytes.is_none() {
            // linux stat line: "<mtime-epoch> <size>" — exactly two words.
            let mut it = line.split_whitespace();
            if let (Some(e), Some(s), None) = (it.next(), it.next(), it.next()) {
                if let (Ok(epoch), Ok(size)) = (e.parse::<i64>(), s.parse::<u64>()) {
                    sample.size_bytes = Some(size);
                    sample.age_secs = Some(now.saturating_sub(epoch.max(0) as u64));
                }
            }
        }
    }
    if sample.tail.len() > 3 {
        sample.tail = sample.tail.split_off(sample.tail.len() - 3);
    }
    sample
}

/// The status decision for one dispatch row. `state`/`finished_at` come
/// from the ledger's `tasks` row, the samples from two probe rounds a few
/// seconds apart. Open rows speak through their log: grown between the
/// samples reads running; otherwise freshness decides per
/// [`IDLE_DONE_SECS`]; a log that is not there is unknown — never a guess.
pub fn verdict(
    state: &str,
    finished_at: Option<i64>,
    first: &ProbeSample,
    second: &ProbeSample,
) -> Verdict {
    let terminal =
        matches!(state, "done" | "failed" | "skipped" | "error") || finished_at.is_some();
    if terminal {
        return Verdict::Done;
    }
    let Some(size1) = first.size_bytes else {
        return Verdict::Unknown(
            "seat log not found at the remote path (never started, or scratch wiped)".into(),
        );
    };
    // A second sample bigger than the first is the one unambiguous
    // running signal; it beats mtime freshness (a log can rest for a
    // stretch while its turn still works).
    if second.size_bytes.map_or(false, |s| s > size1) {
        return Verdict::Running;
    }
    match first.age_secs {
        Some(_) if log_is_quiet(first, IDLE_DONE_SECS) => Verdict::Done,
        // Fresh but not grown inside the window: mtime says the turn is
        // (or was, seconds ago) alive — read running per the taskbook.
        Some(_) => Verdict::Running,
        None => Verdict::Unknown("log exists but its mtime is unreadable".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_log_path_follows_the_headless_executor_convention() {
        // The two scratches HeadlessExecutor scratch() can produce.
        assert_eq!(
            remote_log_path(r"C:\Users\cui\fleetd", "kode"),
            r"C:\Users\cui\fleetd\fleetd-kode.log"
        );
        assert_eq!(
            remote_log_path("/tmp/fleetd", "kode"),
            "/tmp/fleetd/fleetd-kode.log"
        );
    }

    #[test]
    fn remote_log_path_tolerates_a_trailing_separator() {
        assert_eq!(remote_log_path("/tmp/fleetd/", "s"), "/tmp/fleetd/fleetd-s.log");
        assert_eq!(remote_log_path(r"C:\f\", "s"), r"C:\f\fleetd-s.log");
    }

    #[test]
    fn probe_command_shapes_per_os() {
        let linux = probe_command("linux", "/tmp/fleetd/fleetd-kode.log");
        assert!(linux.contains("stat -c '%Y %s' '/tmp/fleetd/fleetd-kode.log'"), "{linux}");
        assert!(linux.contains("tail -n 3"), "{linux}");
        assert!(linux.contains("--TAIL--"), "{linux}");

        let win = probe_command("windows", r"C:\Users\cui\fleetd\fleetd-kode.log");
        assert!(win.contains("powershell -NoProfile -Command"), "{win}");
        assert!(win.contains(r"-LiteralPath 'C:\Users\cui\fleetd\fleetd-kode.log'"), "{win}");
        assert!(win.contains("-Tail 3 -Encoding UTF8"), "{win}");
        // The windows face wraps the whole command in `cmd /c "..."`: no
        // cmd variable marker may leak, and the only quotes are the outer
        // -Command pair.
        assert!(!win.contains('%'), "{win}");
        assert_eq!(win.matches('"').count(), 2, "only the outer -Command quotes: {win}");
    }

    #[test]
    fn parse_probe_reads_the_linux_stat_line() {
        let s = parse_probe("linux", "1796425360 1234\n--TAIL--\nstep one\nstep two\nstep three\n", 1796425369);
        assert_eq!(s.age_secs, Some(9));
        assert_eq!(s.size_bytes, Some(1234));
        assert_eq!(s.tail, vec!["step one", "step two", "step three"]);
    }

    #[test]
    fn parse_probe_reads_the_windows_age_size_lines() {
        let s = parse_probe("windows", "AGE 12\r\nSIZE 999\r\n--TAIL--\r\ndone\r\n", 0);
        assert_eq!(s.age_secs, Some(12));
        assert_eq!(s.size_bytes, Some(999));
        assert_eq!(s.tail, vec!["done"]);
    }

    #[test]
    fn parse_probe_missing_log_reads_as_missing() {
        let s = parse_probe("linux", "MISSING\n--TAIL--\n", 0);
        assert_eq!(s, ProbeSample::missing());
        // Stat failing without the marker (odd remotes) reads the same.
        assert_eq!(parse_probe("linux", "--TAIL--\n", 0), ProbeSample::missing());
    }

    #[test]
    fn parse_probe_clamps_negative_age_and_caps_tail_at_three() {
        // A clock behind the file's mtime must not poison the sample.
        let s = parse_probe("windows", "AGE -5\nSIZE 7\n--TAIL--\na\nb\nc\nd\n", 0);
        assert_eq!(s.age_secs, Some(0));
        assert_eq!(s.size_bytes, Some(7));
        assert_eq!(s.tail, vec!["b", "c", "d"], "keep the last three");
    }

    #[test]
    fn parse_probe_never_reads_tail_lines_as_stats() {
        let s = parse_probe("windows", "AGE 4\nSIZE 10\n--TAIL--\nSIZE 999\nAGE 999\n", 0);
        assert_eq!(s.size_bytes, Some(10));
        assert_eq!(s.age_secs, Some(4));
        assert_eq!(s.tail, vec!["SIZE 999", "AGE 999"]);
    }

    #[test]
    fn verdict_ledger_terminal_rows_read_done() {
        let a = ProbeSample::missing();
        let b = ProbeSample::missing();
        assert_eq!(verdict("done", None, &a, &b), Verdict::Done);
        assert_eq!(verdict("failed", None, &a, &b), Verdict::Done);
        assert_eq!(verdict("dispatched", Some(1), &a, &b), Verdict::Done);
    }

    #[test]
    fn verdict_missing_log_is_unknown_not_done() {
        // The 12-04 misread inverted exactly this: no process seen meant
        // "chain broken", when the truth was "already finished" or "never
        // started". A missing log is genuinely unknowable here.
        let m = ProbeSample::missing();
        let grown = ProbeSample { age_secs: Some(1), size_bytes: Some(9), tail: vec![] };
        assert_eq!(
            verdict("dispatched", None, &m, &grown),
            Verdict::Unknown("seat log not found at the remote path (never started, or scratch wiped)".into())
        );
    }

    #[test]
    fn verdict_growth_beats_everything_on_open_rows() {
        let a = ProbeSample { age_secs: Some(400), size_bytes: Some(100), tail: vec![] };
        let b = ProbeSample { age_secs: Some(397), size_bytes: Some(140), tail: vec![] };
        // Grown but old mtime: still running — the growth is the fact.
        assert_eq!(verdict("dispatched", None, &a, &b), Verdict::Running);
    }

    #[test]
    fn verdict_mtime_freshness_decides_when_no_growth() {
        let fresh = ProbeSample { age_secs: Some(10), size_bytes: Some(100), tail: vec![] };
        let stale = ProbeSample { age_secs: Some(IDLE_DONE_SECS), size_bytes: Some(100), tail: vec![] };
        let later = ProbeSample { age_secs: Some(7), size_bytes: Some(100), tail: vec![] };
        // Fresh, not grown in the window: running per the taskbook's
        // mtime rule (fresh -> running).
        assert_eq!(verdict("dispatched", None, &fresh, &later), Verdict::Running);
        // Quiet past the threshold: done — this is the "minutes later"
        // leg of the acceptance run.
        assert_eq!(verdict("dispatched", None, &stale, &later), Verdict::Done);
        // Exactly at the threshold counts as quiet.
        assert_eq!(stale.age_secs, Some(IDLE_DONE_SECS));
    }

    #[test]
    fn verdict_unreadable_mtime_is_unknown() {
        let a = ProbeSample { age_secs: None, size_bytes: Some(5), tail: vec![] };
        let b = ProbeSample { age_secs: None, size_bytes: Some(5), tail: vec![] };
        assert_eq!(
            verdict("dispatched", None, &a, &b),
            Verdict::Unknown("log exists but its mtime is unreadable".into())
        );
    }

    #[test]
    fn quiet_rule_needs_a_signal_and_a_real_age() {
        // BOARD-R2's reaper must not act on no-signal: a missing or
        // unreadable mtime never reads quiet.
        let stale = ProbeSample { age_secs: Some(200), size_bytes: Some(1), tail: vec![] };
        let fresh = ProbeSample { age_secs: Some(10), size_bytes: Some(1), tail: vec![] };
        assert!(log_is_quiet(&stale, IDLE_DONE_SECS));
        assert!(log_is_quiet(&stale, 199), "exactly-past threshold");
        assert!(log_is_quiet(&stale, 200), ">= semantics: at the threshold it counts quiet");
        assert!(!log_is_quiet(&stale, 201), "one below the threshold is still warm");
        assert!(!log_is_quiet(&fresh, IDLE_DONE_SECS));
        assert!(!log_is_quiet(&ProbeSample::missing(), IDLE_DONE_SECS));
    }

    #[cfg(unix)]
    #[test]
    fn probe_log_reads_a_local_seat_log_end_to_end() {
        // The same round trip the imac probe makes, over the local face:
        // scratch dir, log file, probe_log -> size and age agree.
        let dir = std::env::temp_dir().join(format!("b2-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let host = crate::hostexec::local_host();
        let mut host = host;
        host.scratch = dir.to_string_lossy().to_string();
        let log = std::path::Path::new(&dir).join("fleetd-probe.log");
        std::fs::write(&log, "hello probe\n").unwrap();
        let s = probe_log(&host, "probe");
        assert_eq!(s.size_bytes, Some(12), "{}", log.display());
        assert!(s.age_secs.unwrap_or(999) <= 5, "{:?}", s.age_secs);
        assert_eq!(s.tail, vec!["hello probe"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn probe_log_missing_log_reads_missing_not_error() {
        let dir = std::env::temp_dir().join(format!("b2-probe-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut host = crate::hostexec::local_host();
        host.scratch = dir.to_string_lossy().to_string();
        assert_eq!(probe_log(&host, "ghost"), ProbeSample::missing());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
