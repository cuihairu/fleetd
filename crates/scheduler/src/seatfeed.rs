//! The events consumer's tmux face (SEAT-FEED-TMUX-001).
//!
//! AUTO-DISPATCH-001 retired the shell `fleet-idle-watch` pane watcher and
//! moved continuation into the stop-event consumer — but only stream seats
//! were wired (their runner ingests the stop in-process and feeds through
//! its channel). A tmux seat's stop event landed in the ledger with no
//! consumer at all: no seat_feed row, no continuation — the vacuum since
//! the watcher retired (the todo entry's evidence: three kode stops on
//! 2026-12-04, zero seat_feed rows fleet-wide except one stream seat).
//! This module is that consumer's tmux half: on a completed stop event
//! with actionable todo left, recheck the pane's presence (idle only) and
//! hand the seat the standing continuation order through the same paste
//! channel a human `seat send` uses. No pane keyword watching — the
//! trigger is the seat's own stop event, one feed per completed turn.
//!
//! Delivery runs off the HTTP thread: the Stop hook's curl allows the
//! face 3 s and the paste-verify loops take longer, so `request()` spawns
//! the work on a detached worker and the handler returns at once. One
//! feed per seat at a time (an inflight set) — two events replaying the
//! same turn end (Stop + StopFailure) must not paste two orders into one
//! pane, and the idle recheck inside the worker absorbs a stop that
//! arrives while an earlier feed is still running.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use store::ledger;

/// What one continuation feed decided. `Fed` carries the face name for the
/// decision summary; `Skipped` carries the honest why.
pub enum Feed {
    Fed(&'static str),
    Skipped(&'static str),
}

impl Feed {
    /// The fragment appended to the ingest decision summary.
    pub fn describe(&self) -> String {
        match self {
            Feed::Fed(how) => format!(" auto-fed({how})"),
            Feed::Skipped(why) => format!(" auto-feed skipped ({why})"),
        }
    }
}

/// Seats with a feed worker running right now. The set is the
/// double-drive guard, not a cache: a poisoned lock is a worker's panic
/// echo, never a busy pane, so recovery reads straight through.
static FEEDING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn feeding() -> &'static Mutex<HashSet<String>> {
    FEEDING.get_or_init(|| Mutex::new(HashSet::new()))
}

fn feeding_insert(seat: &str) -> bool {
    let mut set = feeding().lock().unwrap_or_else(|p| p.into_inner());
    set.insert(seat.to_string())
}

fn feeding_remove(seat: &str) {
    let mut set = feeding().lock().unwrap_or_else(|p| p.into_inner());
    set.remove(seat);
}

/// Hand a completed tmux seat its next unit. Returns immediately — the
/// paste/verify loops run on a detached worker (the Stop hook's curl only
/// waits 3 s); the seat_feed row lands when the order is actually in the
/// pane. `Ok(())` covers both "worker spawned" and "a worker for this
/// seat is already feeding" — the second stop has nothing new to add.
pub fn request(seat: &str) -> Result<()> {
    if !feeding_insert(seat) {
        return Ok(());
    }
    let owned = seat.to_string();
    let spawned = std::thread::Builder::new()
        .name(format!("seatfeed-{owned}"))
        .spawn(move || {
            let outcome = match ledger::open() {
                Ok(c) => feed(&c, &owned),
                Err(e) => Err(e.context("ledger unavailable")),
            };
            feeding_remove(&owned);
            match outcome {
                Ok(Feed::Fed(how)) => eprintln!("fleetd seat-feed: {owned} fed ({how})"),
                Ok(Feed::Skipped(why)) => {
                    eprintln!("fleetd seat-feed: {owned} skipped ({why})")
                }
                Err(e) => eprintln!("fleetd seat-feed: {owned} failed: {e:#}"),
            }
        });
    match spawned {
        Ok(_) => Ok(()),
        Err(e) => {
            feeding_remove(seat);
            Err(anyhow::Error::new(e).context("spawn seat-feed worker"))
        }
    }
}

/// The real decision for one seat: gates in order, then dispatch row,
/// paste, Enter, seat_feed row. The tmux IO rides injectable closures so
/// the gate order stays testable without a tmux server.
pub fn feed(c: &rusqlite::Connection, seat: &str) -> Result<Feed> {
    let noauto =
        fleetd_core::paths::noauto_flag_set("ALL") || fleetd_core::paths::noauto_flag_set(seat);
    let workdir = crate::seatstream::seat_workdir(seat);
    feed_in(
        c,
        seat,
        &workdir,
        noauto,
        queue_has_work(c, seat),
        &|| fleetd_core::executor::tmux_session_alive(None, seat).unwrap_or(false),
        &|| fleetd_core::executor::tmux_pane_capture(None, seat, None),
        &|prompt| deliver(seat, prompt),
    )
}

fn feed_in(
    c: &rusqlite::Connection,
    seat: &str,
    workdir: &Path,
    noauto: bool,
    queue_work: bool,
    alive: &dyn Fn() -> bool,
    pane_of: &dyn Fn() -> anyhow::Result<String>,
    deliver: &dyn Fn(&str) -> Result<()>,
) -> Result<Feed> {
    if noauto {
        return Ok(Feed::Skipped("noauto"));
    }
    // The dispatch gate (2026-11-26 falcon incident): a disabled seat
    // never receives anything, continuations included.
    if ledger::is_disabled(c, seat)? {
        return Ok(Feed::Skipped("gated"));
    }
    // A seat the dispatcher still owes work to is the queue's to drive:
    // a continuation order racing a queued delivery would interleave two
    // turns on one baseline, and newest-row attribution misclassifies
    // both. The feed stays out of the way until the queue settles.
    if queue_work {
        return Ok(Feed::Skipped("queue has work"));
    }
    if !alive() {
        return Ok(Feed::Skipped("no tmux session"));
    }
    let pane = match pane_of() {
        Ok(pane) => pane,
        Err(_) => return Ok(Feed::Skipped("pane unreadable")),
    };
    // Presence idle recheck (the todo entry's second half of the
    // trigger): the stop says the seat just went idle; the pane must
    // agree before anything is pasted — a self-continuing seat, a human
    // mid-sentence, or an interactive menu all read busy here and the
    // feed stands down (never double-drive a pane).
    if !fleetd_core::presence::pane_idle(&pane) {
        return Ok(Feed::Skipped("pane busy"));
    }
    // AUTO-DISPATCH-001 ② pointed discovery, same as the stream face:
    // name the seat's first open P0/P1 unit instead of only nudging
    // "continue"; no candidate keeps the generic order alone.
    let pointer = fleetd_core::presence::next_task_at(workdir);
    let prompt = match &pointer {
        Some(t) => format!(
            "{}\n(自动指派)下一单: {t}",
            crate::seatstream::CONTINUE_PROMPT
        ),
        None => crate::seatstream::CONTINUE_PROMPT.to_string(),
    };
    // The dispatch row IS the attempt identity (DISPATCH-ATTEMPT-001):
    // the baseline captured now is what the fed turn's stop event
    // classifies against — without it the next stop reads untracked and
    // the continuation chain dies after one fed turn (caught live on the
    // stream face 2026-12-04: stalled -> completed -> untracked).
    let attempt = ledger::record_dispatch(c, seat, "auto-feed", None)?;
    if let Err(e) = deliver(&prompt) {
        // Never pasted = never started: the row must not sit in-flight
        // forever with a baseline the seat never worked against.
        let _ = c.execute(
            "UPDATE dispatches SET state='done', outcome='launch_failed', finished_at=?2
             WHERE id=?1 AND finished_at IS NULL",
            rusqlite::params![attempt, crate::events::now_secs()],
        );
        return Err(e.context("continuation order never reached the composer"));
    }
    // AUTO-DISPATCH-001 ⑥: every feed leaves one seat_feed row on the
    // same events chain the stop hooks write, so `fleetd seat-feed list`
    // shows what the tmux face fed and which unit it pointed at.
    let note = format!("tmux {}", pointer.as_deref().unwrap_or("(none)"));
    ledger::record_event(c, seat, "seat_feed", None, Some(&note))?;
    Ok(Feed::Fed("tmux"))
}

/// True when the task queue still owes this seat work (queued, claimed or
/// delivered rows — a delivered row's turn may still be running). A
/// missing task_queue table (a face opened before migration) reads as no
/// work: the feed is not the component that should fail loudly there.
fn queue_has_work(c: &rusqlite::Connection, seat: &str) -> bool {
    c.query_row(
        "SELECT COUNT(*) FROM task_queue WHERE repo=?1
         AND status IN ('queued','claimed','delivered')",
        [seat],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// The paste channel a human `seat send` uses (FLEETD-RELIABILITY-001
/// R1): buffer paste, composer verify (the probe is the prompt's head —
/// short enough to survive composer wrapping), Enter. Err = the composer
/// never showed the order; the caller closes the attempt as launch_failed.
fn deliver(seat: &str, prompt: &str) -> Result<()> {
    fleetd_core::executor::tmux_paste_buffer(None, seat, prompt)?;
    let probe: String = prompt.chars().take(12).collect();
    let mut landed = false;
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(800));
        if let Ok(pane) = fleetd_core::executor::tmux_pane_capture(None, seat, Some(3)) {
            if pane.contains(&probe) {
                landed = true;
                break;
            }
        }
    }
    anyhow::ensure!(landed, "composer never showed the order");
    std::thread::sleep(std::time::Duration::from_millis(400));
    let enter = std::process::Command::new("tmux")
        .args(["send-keys", "-t", seat, "Enter"])
        .output()
        .context("tmux send-keys Enter")?;
    anyhow::ensure!(enter.status.success(), "tmux refused Enter");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same minimal schema the seatstream tests use (AUTO-DISPATCH-001
    /// lesson: a scratch schema missing a column the write faces touch
    /// blows up far from the assertion — copy the production shapes).
    fn db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE dispatches (id INTEGER PRIMARY KEY AUTOINCREMENT,
                seat TEXT NOT NULL, tag TEXT NOT NULL, fired_at INTEGER NOT NULL,
                baseline_head TEXT, finished_at INTEGER, outcome TEXT,
                head_at_finish TEXT, open_at_finish INTEGER, dirty_at_finish INTEGER, note TEXT,
                state TEXT NOT NULL DEFAULT 'active', acceptance TEXT,
                evidence_path TEXT, review_note TEXT,
                reject_count INTEGER NOT NULL DEFAULT 0,
                env_spec TEXT, data_spec TEXT);
             CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL, seat TEXT NOT NULL, head TEXT,
                open_count INTEGER, dirty_count INTEGER,
                kind TEXT NOT NULL DEFAULT 'stop', verdict TEXT, note TEXT);
             CREATE TABLE seats (seat TEXT PRIMARY KEY, cwd TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'idle', current_tag TEXT,
                baseline_head TEXT, updated_at INTEGER NOT NULL DEFAULT 0,
                stopped_by TEXT, stopped_at INTEGER,
                executor TEXT NOT NULL DEFAULT 'tmux');",
        )
        .unwrap();
        c
    }

    fn idle_pane() -> anyhow::Result<String> {
        Ok("● done\n  ⏵⏵ bypass permissions on · esc to interrupt · ← for agents\n❯ ".into())
    }

    fn busy_pane() -> anyhow::Result<String> {
        Ok("● Bash(cargo test)\n  ⏵⏵ bypass permissions on · esc to interrupt · 12s · ← for agents".into())
    }

    fn live() -> bool {
        true
    }

    fn no_deliver(prompt: &str) -> Result<()> {
        let _ = prompt;
        Ok(())
    }

    fn rows(c: &rusqlite::Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_fed_order_leaves_the_attempt_row_and_the_seat_feed_trail() {
        let c = db();
        let workdir = std::env::temp_dir().join(format!("seatfeed-fed-{}", std::process::id()));
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(
            workdir.join("todo.md"),
            "# TODO\n- [x] done unit\n- [ ] NEXT-UNIT [P1] the pointed one\n- [ ] later [P2]\n",
        )
        .unwrap();
        let delivered = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = delivered.clone();
        let feed = feed_in(
            &c,
            "fed-seat",
            &workdir,
            false,
            false,
            &live,
            &idle_pane,
            &move |prompt: &str| {
                *sink.lock().unwrap() = prompt.to_string();
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(feed, Feed::Fed("tmux")));
        // The attempt row exists, still in flight (the fed turn owns it).
        assert_eq!(
            rows(&c, "SELECT COUNT(*) FROM dispatches WHERE tag='auto-feed'"),
            1
        );
        assert_eq!(
            rows(
                &c,
                "SELECT COUNT(*) FROM dispatches WHERE finished_at IS NULL"
            ),
            1
        );
        // The trail names the face and the pointed unit.
        let note: String = c
            .query_row("SELECT note FROM events WHERE kind='seat_feed'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(note, "tmux NEXT-UNIT [P1]");
        // The order itself names the unit.
        assert!(delivered.lock().unwrap().contains("NEXT-UNIT [P1]"));
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn a_busy_pane_stands_down_without_touching_the_ledger() {
        let c = db();
        let workdir = std::env::temp_dir().join(format!("seatfeed-busy-{}", std::process::id()));
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(workdir.join("todo.md"), "- [ ] NEXT-UNIT [P1] x\n").unwrap();
        let feed = feed_in(
            &c,
            "busy-seat",
            &workdir,
            false,
            false,
            &live,
            &busy_pane,
            &no_deliver,
        )
        .unwrap();
        assert_eq!(feed.describe(), " auto-feed skipped (pane busy)");
        assert_eq!(rows(&c, "SELECT COUNT(*) FROM dispatches"), 0);
        assert_eq!(rows(&c, "SELECT COUNT(*) FROM events"), 0);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn the_gates_fire_in_order_and_stay_honest() {
        let c = db();
        let workdir = std::env::temp_dir().join(format!("seatfeed-gates-{}", std::process::id()));
        std::fs::create_dir_all(&workdir).unwrap();
        let no_session = || false;
        // noauto wins first.
        let feed = feed_in(
            &c,
            "g1",
            &workdir,
            true,
            false,
            &no_session,
            &idle_pane,
            &no_deliver,
        )
        .unwrap();
        assert_eq!(feed.describe(), " auto-feed skipped (noauto)");
        // A gated seat is never fed (status='disabled').
        c.execute(
            "INSERT INTO seats (seat, status) VALUES ('g2', 'disabled')",
            [],
        )
        .unwrap();
        let feed = feed_in(
            &c,
            "g2",
            &workdir,
            false,
            false,
            &no_session,
            &idle_pane,
            &no_deliver,
        )
        .unwrap();
        assert_eq!(feed.describe(), " auto-feed skipped (gated)");
        // Queue work wins over the pane (the queue drives that seat).
        let feed = feed_in(
            &c,
            "g3",
            &workdir,
            false,
            true,
            &no_session,
            &idle_pane,
            &no_deliver,
        )
        .unwrap();
        assert_eq!(feed.describe(), " auto-feed skipped (queue has work)");
        // No session: nothing to paste into.
        let feed = feed_in(
            &c,
            "g4",
            &workdir,
            false,
            false,
            &no_session,
            &idle_pane,
            &no_deliver,
        )
        .unwrap();
        assert_eq!(feed.describe(), " auto-feed skipped (no tmux session)");
        // Unreadable pane: stand down rather than paste blind.
        let feed = feed_in(
            &c,
            "g5",
            &workdir,
            false,
            false,
            &live,
            &|| Err(anyhow::anyhow!("no server")),
            &no_deliver,
        )
        .unwrap();
        assert_eq!(feed.describe(), " auto-feed skipped (pane unreadable)");
        assert_eq!(rows(&c, "SELECT COUNT(*) FROM dispatches"), 0);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn a_failed_delivery_closes_the_attempt_as_launch_failed() {
        let c = db();
        let workdir = std::env::temp_dir().join(format!("seatfeed-fail-{}", std::process::id()));
        std::fs::create_dir_all(&workdir).unwrap();
        let refuse = |_: &str| Err(anyhow::anyhow!("composer never showed the order"));
        let feed = feed_in(
            &c,
            "fail-seat",
            &workdir,
            false,
            false,
            &live,
            &idle_pane,
            &refuse,
        );
        assert!(feed.is_err());
        // The row closed honestly — not an in-flight ghost with a baseline
        // the seat never worked against.
        assert_eq!(
            rows(
                &c,
                "SELECT COUNT(*) FROM dispatches WHERE state='done' AND outcome='launch_failed'"
            ),
            1
        );
        assert_eq!(rows(&c, "SELECT COUNT(*) FROM events"), 0);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn queue_work_check_reads_the_real_table_shape() {
        let c = db();
        c.execute_batch(
            "CREATE TABLE task_queue (id TEXT PRIMARY KEY, repo TEXT,
                status TEXT NOT NULL DEFAULT 'queued');",
        )
        .unwrap();
        assert!(!queue_has_work(&c, "q-seat"));
        c.execute(
            "INSERT INTO task_queue (id, repo, status) VALUES ('j1', 'q-seat', 'delivered')",
            [],
        )
        .unwrap();
        assert!(queue_has_work(&c, "q-seat"));
        c.execute("UPDATE task_queue SET status='done' WHERE id='j1'", [])
            .unwrap();
        assert!(!queue_has_work(&c, "q-seat"));
        assert!(!queue_has_work(&c, "other-seat"));
    }
}
