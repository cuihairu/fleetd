//! Seat health model (TRAY-HEALTH-001 H1). Aggregates the per-seat signals
//! the flagship already holds — presence (session alive, idle, blocked
//! todos), the global queue (in-flight per seat), the adversarial-review
//! backlog, host load gates and the seat-local working queue (progress,
//! eta heartbeat) — into four levels:
//!
//! - `dead`: the seat's session is gone (pane dead / no transcript, the
//!   same ground truth the dead-seat sweep acts on);
//! - `stale`: the seat went silent — presence stopped reconciling for it,
//!   or it holds a task whose heartbeat passed 2x eta (its data can no
//!   longer be trusted, and the queue tick will reclaim that task);
//! - `degraded`: alive and working, but with a wart: a review backlog, an
//!   open blocked todo, an idle session still holding a task, or its host
//!   behind a load gate;
//! - `healthy`: everything read fine.
//!
//! Precedence is dead > stale > degraded > healthy; `reasons` carries the
//! human-readable why for every non-healthy level. The read faces
//! (/v1/health, the tray socket `health` command) share one builder here so
//! the web board and the tray can never disagree.

use serde::Serialize;
use store::loadsample;
use store::seatqueue;

/// Presence older than this reads as "the reconcile sweep is not covering
/// this seat" — data silence, level stale. The watch rounds every 60 s, so
/// this is 15 missed rounds, far above any single slow round.
pub const PRESENCE_STALE_SECS: i64 = 900;

/// An idle session still holding an in-flight task for longer than this is
/// a wart (working seat's transcript moves): minutes, from last_output_ts.
pub const IDLE_WHILE_HELD_MIN: i64 = 30;

/// Review rows parked longer than this are the gate-red alert (the same
/// horizon the review-stale reclaim acts at, minus its own margin).
pub const REVIEW_STUCK_SECS: i64 = 24 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Healthy,
    Degraded,
    Stale,
    Dead,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Healthy => "healthy",
            Level::Degraded => "degraded",
            Level::Stale => "stale",
            Level::Dead => "dead",
        }
    }

    /// Sort rank: worst first (the faces lead with what needs eyes).
    fn rank(self) -> u8 {
        match self {
            Level::Dead => 0,
            Level::Stale => 1,
            Level::Degraded => 2,
            Level::Healthy => 3,
        }
    }
}

/// One seat's aggregated inputs — everything `classify` needs, separate
/// from the IO that gathers it (the tests plant rows, they do not tmux).
#[derive(Debug, Clone, Default)]
pub struct HealthInputs {
    /// Some(true/false) when presence knows the session; None = the seat is
    /// only known to the queue (a remote claim this serve cannot see).
    pub session_alive: Option<bool>,
    pub presence_state: Option<String>,
    /// Minutes since the seat last produced output (transcript mtime).
    pub idle_min: Option<i64>,
    /// Age of the presence row itself (the reconcile's last touch).
    pub presence_age_secs: Option<i64>,
    pub inflight: usize,
    pub stuck_review: i64,
    pub blocked: i64,
    /// The seat holds a task whose heartbeat passed 2x eta (overdue).
    pub task_overdue: bool,
    pub load_gate: Option<String>,
}

/// The four-level verdict plus the reasons it was reached.
#[derive(Debug, Clone, Serialize)]
pub struct SeatHealth {
    pub seat: String,
    /// The machine the seat runs on — the serve's own host for presence
    /// seats; "-" for queue-only seats this serve cannot place.
    pub host: String,
    pub level: Level,
    pub session_alive: Option<bool>,
    pub state: Option<String>,
    pub idle_min: Option<i64>,
    pub inflight: usize,
    pub stuck_review: i64,
    pub open: i64,
    pub blocked: i64,
    pub load_gate: Option<String>,
    /// The seat's working-queue row (TRAY-HEALTH-001 two-level queue):
    /// what it holds and how far along, when the mirror has a row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskProgress>,
    pub reasons: Vec<String>,
}

/// The seat-local queue mirror of the seat's current task.
#[derive(Debug, Clone, Serialize)]
pub struct TaskProgress {
    pub id: String,
    pub repo: String,
    pub status: String,
    pub progress: i64,
    pub eta_seconds: i64,
    pub heartbeat_age_secs: i64,
}

/// One top-of-page alert (H2 banner): dead/stale seats, overdue task
/// heartbeats, review rows stuck past the gate horizon.
#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub kind: String,
    pub seat: String,
    pub message: String,
}

/// The pure classifier. Every rule reads exactly the inputs it names, so a
/// new signal joins by extending `HealthInputs` — never by re-reading the
/// ledger inside this function.
pub fn classify(i: &HealthInputs) -> (Level, Vec<String>) {
    let mut reasons = Vec::new();
    // dead: presence ground truth says the session is gone.
    if i.session_alive == Some(false) {
        reasons.push(format!(
            "session {}",
            i.presence_state.as_deref().unwrap_or("gone")
        ));
        return (Level::Dead, reasons);
    }
    // stale: silence — presence stopped reconciling, or a held task's
    // heartbeat passed its 2x eta horizon.
    if matches!(i.presence_age_secs, Some(age) if age > PRESENCE_STALE_SECS) {
        reasons.push(format!(
            "presence silent {}m",
            i.presence_age_secs.unwrap_or(0) / 60
        ));
    }
    if i.task_overdue {
        reasons.push("task heartbeat > 2x eta".into());
    }
    if !reasons.is_empty() {
        return (Level::Stale, reasons);
    }
    // degraded: alive, but with a wart worth seeing at a glance.
    if i.stuck_review > 0 {
        reasons.push(format!("{} stuck in review", i.stuck_review));
    }
    if i.blocked > 0 {
        reasons.push(format!("{} blocked todos", i.blocked));
    }
    if i.inflight > 0 && matches!(i.idle_min, Some(m) if m > IDLE_WHILE_HELD_MIN) {
        reasons.push(format!(
            "idle {}m while holding a task",
            i.idle_min.unwrap_or(0)
        ));
    }
    if matches!(i.load_gate.as_deref(), Some("paused") | Some("frozen")) {
        reasons.push(format!(
            "host gate {}",
            i.load_gate.as_deref().unwrap_or("?")
        ));
    }
    if reasons.is_empty() {
        (Level::Healthy, reasons)
    } else {
        (Level::Degraded, reasons)
    }
}

/// Gather every seat this serve knows and classify each. `self_host` names
/// the machine this serve runs on (presence seats live there); queue-only
/// seats carry host "-" because this serve has no better fact.
pub fn health_rows(
    c: &rusqlite::Connection,
    self_host: &str,
    now: i64,
) -> anyhow::Result<(Vec<SeatHealth>, Vec<Alert>)> {
    // presence: seat, state, last output, blocked todos, row age.
    let mut presence: std::collections::HashMap<String, (String, Option<i64>, i64, i64, i64)> =
        std::collections::HashMap::new();
    {
        let mut st = c.prepare(
            "SELECT seat, state, last_output_ts, blocked_todos, open_todos, updated_at
             FROM presence ORDER BY seat",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows {
            let (seat, state, last_output, blocked, open, updated) = row?;
            presence.insert(seat, (state, last_output, blocked, open, updated));
        }
    }
    // In-flight per seat: the global rows a seat currently owns.
    let mut inflight: std::collections::HashMap<String, Vec<store::queue::QueueRow>> =
        std::collections::HashMap::new();
    for r in store::queue::all_rows(c)?.into_iter().filter(|r| {
        matches!(r.status.as_str(), "claimed" | "delivered" | "review") && r.claimed_by.is_some()
    }) {
        inflight
            .entry(r.claimed_by.clone().unwrap_or_default())
            .or_default()
            .push(r);
    }
    let review: std::collections::HashMap<String, i64> = store::ledger::review_counts_by_seat(c)?
        .into_iter()
        .collect();
    // Host load gates (latest sample per host).
    let gates: std::collections::HashMap<String, String> = loadsample::table(c)?
        .into_iter()
        .map(|(host, _, g)| (host, g.as_str().to_string()))
        .collect();
    // Seat-local working queue: progress rows + which tasks are overdue
    // (heartbeat older than 2x that row's eta).
    let mirror = seatqueue::rows(c)?;
    let mut progress: std::collections::HashMap<String, &seatqueue::SeatQueueRow> =
        std::collections::HashMap::new();
    let mut overdue: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in &mirror {
        if seatqueue::ACTIVE_STATES.contains(&r.state.as_str()) {
            progress.insert(r.seat.clone(), r);
            if r.heartbeat_at < now - 2 * r.eta_seconds.max(60) {
                overdue.insert(r.seat.clone());
            }
        }
    }
    // Review rows parked past the gate horizon (the banner's gate-red).
    let mut review_stuck: Vec<(String, String)> = Vec::new();
    {
        let mut st = c.prepare(
            "SELECT id, claimed_by FROM task_queue
             WHERE status='review'
               AND COALESCE(review_at, claimed_at, created_at) < ?1",
        )?;
        let rows = st.query_map([now - REVIEW_STUCK_SECS], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_else(|| "-".into()),
            ))
        })?;
        for row in rows {
            review_stuck.push(row?);
        }
    }

    let mut seats: Vec<SeatHealth> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push_row = |seat: &str,
                    host: &str,
                    alive: Option<bool>,
                    state: Option<String>,
                    idle_min: Option<i64>,
                    presence_age: Option<i64>,
                    blocked: i64,
                    open: i64,
                    stuck: i64,
                    gate: Option<String>,
                    queue_rows: &[store::queue::QueueRow],
                    mirror_row: Option<&seatqueue::SeatQueueRow>,
                    is_overdue: bool,
                    seats: &mut Vec<SeatHealth>| {
        let inputs = HealthInputs {
            session_alive: alive,
            presence_state: state.clone(),
            idle_min,
            presence_age_secs: presence_age,
            inflight: queue_rows.len(),
            stuck_review: stuck,
            blocked,
            task_overdue: is_overdue,
            load_gate: gate.clone(),
        };
        let (level, reasons) = classify(&inputs);
        let task = mirror_row.map(|m| TaskProgress {
            id: m.task_id.clone(),
            repo: queue_rows
                .first()
                .map(|q| q.repo.clone())
                .unwrap_or_else(|| "-".into()),
            status: m.state.clone(),
            progress: m.progress,
            eta_seconds: m.eta_seconds,
            heartbeat_age_secs: now - m.heartbeat_at,
        });
        seats.push(SeatHealth {
            seat: seat.to_string(),
            host: host.to_string(),
            level,
            session_alive: alive,
            state,
            idle_min,
            inflight: queue_rows.len(),
            stuck_review: stuck,
            open,
            blocked,
            load_gate: gate,
            task,
            reasons,
        });
    };
    // Presence seats first (the host-known half).
    for (seat, (state, last_output, blocked, open, updated)) in &presence {
        seen.insert(seat.clone());
        let idle_min = last_output.map(|ts| (now - ts).max(0) / 60);
        let queue_rows = inflight.get(seat).cloned().unwrap_or_default();
        push_row(
            seat,
            self_host,
            Some(matches!(
                state.as_str(),
                "active" | "idle" | "draining" | "stuck"
            )),
            Some(state.clone()),
            idle_min,
            Some(now - updated),
            *blocked,
            *open,
            review.get(seat).copied().unwrap_or(0),
            gates.get(self_host).cloned(),
            &queue_rows,
            progress.get(seat).copied(),
            overdue.contains(seat),
            &mut seats,
        );
    }
    // Queue-only seats (remote claims this serve cannot see into).
    for (seat, queue_rows) in &inflight {
        if seen.contains(seat) {
            continue;
        }
        seen.insert(seat.clone());
        push_row(
            seat,
            "-",
            None,
            None,
            None,
            None,
            0,
            0,
            review.get(seat).copied().unwrap_or(0),
            None,
            queue_rows,
            progress.get(seat).copied(),
            overdue.contains(seat),
            &mut seats,
        );
    }
    seats.sort_by(|a, b| {
        a.level
            .rank()
            .cmp(&b.level.rank())
            .then_with(|| a.seat.cmp(&b.seat))
    });

    // Alerts: worst seats first, then the money rows (overdue, gate red).
    let mut alerts = Vec::new();
    for s in &seats {
        match s.level {
            Level::Dead => alerts.push(Alert {
                kind: "seat.dead".into(),
                seat: s.seat.clone(),
                message: format!("seat {} is dead ({})", s.seat, s.reasons.join("; ")),
            }),
            Level::Stale => alerts.push(Alert {
                kind: "seat.stale".into(),
                seat: s.seat.clone(),
                message: format!("seat {} went silent ({})", s.seat, s.reasons.join("; ")),
            }),
            _ => {}
        }
    }
    for (id, seat) in &review_stuck {
        alerts.push(Alert {
            kind: "review.stuck".into(),
            seat: seat.clone(),
            message: format!("job {id} stuck in review >24h (gate red)"),
        });
    }
    Ok((seats, alerts))
}

/// The `/v1/health` body: {self_host, seats, alerts, generated_at}.
pub fn health_json() -> anyhow::Result<String> {
    let c = store::ledger::open()?;
    let now = store::loadsample::now_secs();
    let self_host = crate::iroh_face::self_host();
    let (seats, alerts) = health_rows(&c, &self_host, now)?;
    Ok(serde_json::json!({
        "self_host": self_host,
        "seats": seats,
        "alerts": alerts,
        "generated_at": now,
    })
    .to_string())
}

/// One seat's detail face (the tray's click-through, H3): the working-queue
/// row, the task's own text, the pane's current screen (local seats only —
/// this serve cannot capture a remote pane) and the evidence path once the
/// work reported done.
pub fn seat_detail_json(seat: &str) -> anyhow::Result<String> {
    let c = store::ledger::open()?;
    seat_detail_body(&c, seat, store::loadsample::now_secs())
}

/// The injectable core of `seat_detail_json` (tests drive an in-memory
/// ledger; the production wrapper only opens it).
pub fn seat_detail_body(c: &rusqlite::Connection, seat: &str, now: i64) -> anyhow::Result<String> {
    let mirror = seatqueue::active_for_seat(c, seat)?;
    // The seat's task text: the active claim's inline brief, else the
    // newest dispatch row's note pointer.
    let task_text = mirror
        .as_ref()
        .and_then(|m| store::queue::get_row(c, &m.task_id).ok())
        .map(|row| store::queue::task_body(&row));
    let evidence = mirror
        .as_ref()
        .and_then(|m| store::queue::get_row(c, &m.task_id).ok())
        .and_then(|row| row.evidence_path);
    // Pane capture only for a seat presence actually tracks: those are the
    // seats with a local tmux pane on this host. A queue-only (remote) seat
    // has none, and an unknown name must not reach tmux from the wire —
    // this also keeps the detail face hermetic in tests.
    let local = c
        .prepare("SELECT 1 FROM presence WHERE seat = ?1")?
        .exists([seat])?;
    let snapshot = if local {
        crate::attach::snapshot(seat)
    } else {
        None
    };
    Ok(serde_json::json!({
        "seat": seat,
        "task": mirror.as_ref().map(|m| {
            serde_json::json!({
                "id": m.task_id,
                "state": m.state,
                "progress": m.progress,
                "eta_seconds": m.eta_seconds,
                "heartbeat_age_secs": now - m.heartbeat_at,
            })
        }),
        "task_text": task_text,
        "evidence": evidence,
        "snapshot": snapshot,
        "generated_at": now,
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> HealthInputs {
        HealthInputs {
            session_alive: Some(true),
            presence_state: Some("busy".into()),
            idle_min: Some(0),
            presence_age_secs: Some(10),
            inflight: 0,
            stuck_review: 0,
            blocked: 0,
            task_overdue: false,
            load_gate: Some("OPEN".into()),
        }
    }

    #[test]
    fn healthy_when_everything_reads_fine() {
        let (level, reasons) = classify(&inputs());
        assert_eq!(level, Level::Healthy);
        assert!(reasons.is_empty());
    }

    #[test]
    fn dead_outranks_everything() {
        let mut i = inputs();
        i.session_alive = Some(false);
        i.presence_state = Some("dead".into());
        i.task_overdue = true;
        i.blocked = 3;
        let (level, reasons) = classify(&i);
        assert_eq!(level, Level::Dead);
        assert!(reasons[0].contains("dead"), "{reasons:?}");
    }

    #[test]
    fn stale_from_presence_silence_and_from_overdue_task() {
        let mut i = inputs();
        i.presence_age_secs = Some(PRESENCE_STALE_SECS + 60);
        assert_eq!(classify(&i).0, Level::Stale);
        let mut i = inputs();
        i.task_overdue = true;
        let (level, reasons) = classify(&i);
        assert_eq!(level, Level::Stale);
        assert!(reasons.iter().any(|r| r.contains("2x eta")), "{reasons:?}");
    }

    #[test]
    fn degraded_from_review_blocked_idle_and_gate() {
        let mut i = inputs();
        i.stuck_review = 2;
        assert_eq!(classify(&i).0, Level::Degraded);
        let mut i = inputs();
        i.blocked = 1;
        assert_eq!(classify(&i).0, Level::Degraded);
        let mut i = inputs();
        i.inflight = 1;
        i.idle_min = Some(IDLE_WHILE_HELD_MIN + 1);
        assert_eq!(classify(&i).0, Level::Degraded);
        let mut i = inputs();
        i.load_gate = Some("paused".into());
        assert_eq!(classify(&i).0, Level::Degraded);
        let mut i = inputs();
        i.load_gate = Some("frozen".into());
        assert_eq!(classify(&i).0, Level::Degraded);
        // open/slow and a fresh idle-while-held stay healthy.
        let mut i = inputs();
        i.inflight = 1;
        i.idle_min = Some(5);
        assert_eq!(classify(&i).0, Level::Healthy);
        let mut i = inputs();
        i.load_gate = Some("open".into());
        assert_eq!(classify(&i).0, Level::Healthy);
        let mut i = inputs();
        i.load_gate = Some("slow".into());
        assert_eq!(classify(&i).0, Level::Healthy);
    }

    #[test]
    fn queue_only_seat_without_signals_is_not_dead() {
        // A remote claim this serve cannot see into: no presence at all.
        let mut i = inputs();
        i.session_alive = None;
        i.presence_state = None;
        i.idle_min = None;
        i.presence_age_secs = None;
        i.inflight = 1;
        assert_eq!(classify(&i).0, Level::Healthy);
        // But once its task goes overdue it reads stale.
        i.task_overdue = true;
        assert_eq!(classify(&i).0, Level::Stale);
    }

    fn db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        c
    }

    fn seed_queue_row(c: &rusqlite::Connection, id: &str, seat: &str, status: &str) {
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, status, claimed_by, created_at)
             VALUES (?1, ?2, '/tmp/x.md', ?3, ?2, 1)",
            rusqlite::params![id, seat, status],
        )
        .unwrap();
    }

    #[test]
    fn health_rows_joins_presence_queue_mirror_and_alerts() {
        let c = db();
        let now = store::loadsample::now_secs();
        c.execute(
            "INSERT INTO presence (seat, state, last_output_ts, blocked_todos, open_todos, updated_at)
             VALUES ('kode', 'active', ?1, 2, 5, ?2), ('falcon', 'dead', NULL, 0, 0, ?2)",
            rusqlite::params![now - 120, now],
        )
        .unwrap();
        seed_queue_row(&c, "j1", "kode", "delivered");
        seed_queue_row(&c, "j2", "rillane", "claimed"); // queue-only seat
                                                        // rillane's mirror overdue: heartbeat far past 2x eta.
        c.execute(
            "INSERT INTO seat_queue (seat, task_id, state, progress, eta_seconds, heartbeat_at, updated_at)
             VALUES ('rillane', 'j2', 'running', 50, 600, ?1, ?1)",
            [now - 4000],
        )
        .unwrap();
        // kode's mirror fresh.
        c.execute(
            "INSERT INTO seat_queue (seat, task_id, state, progress, eta_seconds, heartbeat_at, updated_at)
             VALUES ('kode', 'j1', 'running', 10, 1800, ?1, ?1)",
            [now - 30],
        )
        .unwrap();
        // Gate red: a review row parked past the horizon.
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, status, claimed_by, created_at, review_at)
             VALUES ('j3', 'r', '/tmp/x.md', 'review', 'kode', ?1, ?1)",
            [now - REVIEW_STUCK_SECS - 60],
        )
        .unwrap();

        let (rows, alerts) = health_rows(&c, "coding", now).unwrap();
        let kode = rows.iter().find(|r| r.seat == "kode").unwrap();
        assert_eq!(kode.host, "coding");
        assert_eq!(kode.level, Level::Degraded, "blocked todos: {kode:?}");
        // j1 (delivered) + j3 (review): the review hold still counts as the
        // seat's in-flight work, same as /v1/fleet.
        assert_eq!(kode.inflight, 2);
        assert_eq!(kode.blocked, 2);
        let task = kode.task.as_ref().unwrap();
        assert_eq!(task.id, "j1");
        assert_eq!(task.progress, 10);

        let falcon = rows.iter().find(|r| r.seat == "falcon").unwrap();
        assert_eq!(falcon.level, Level::Dead);

        let rillane = rows.iter().find(|r| r.seat == "rillane").unwrap();
        assert_eq!(rillane.host, "-", "queue-only seat has no host fact");
        assert_eq!(rillane.level, Level::Stale, "overdue mirror: {rillane:?}");
        assert_eq!(rillane.task.as_ref().unwrap().progress, 50);

        // Worst first: dead/stale lead the array.
        assert!(rows[0].level == Level::Dead || rows[0].level == Level::Stale);
        assert!(alerts
            .iter()
            .any(|a| a.kind == "seat.dead" && a.seat == "falcon"));
        assert!(alerts
            .iter()
            .any(|a| a.kind == "seat.stale" && a.seat == "rillane"));
        assert!(alerts
            .iter()
            .any(|a| a.kind == "review.stuck" && a.seat == "kode"));
    }

    #[test]
    fn seat_detail_carries_mirror_task_text_and_evidence() {
        let c = db();
        let now = store::loadsample::now_secs();
        seed_queue_row(&c, "j1", "kode", "delivered");
        c.execute(
            "UPDATE task_queue SET task_brief='[fleetd-job] id=j1\nDo the thing' WHERE id='j1'",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO seat_queue (seat, task_id, state, progress, eta_seconds, heartbeat_at, updated_at)
             VALUES ('kode', 'j1', 'running', 25, 900, ?1, ?1)",
            [now - 5],
        )
        .unwrap();

        let body: serde_json::Value =
            serde_json::from_str(&seat_detail_body(&c, "kode", now).unwrap()).unwrap();
        assert_eq!(body["seat"], "kode");
        assert_eq!(body["task"]["id"], "j1");
        assert_eq!(body["task"]["progress"], 25);
        assert_eq!(body["task"]["heartbeat_age_secs"], 5);
        assert!(
            body["task_text"].as_str().unwrap().contains("Do the thing"),
            "{body}"
        );
        // No pane to capture for a seat that does not exist, no evidence
        // until the job reports done — both render null, never an error.
        assert!(body["snapshot"].is_null());
        assert!(body["evidence"].is_null());

        // A seat with no mirror row: an honest empty detail, not a failure.
        let empty: serde_json::Value =
            serde_json::from_str(&seat_detail_body(&c, "ghost", now).unwrap()).unwrap();
        assert_eq!(empty["seat"], "ghost");
        assert!(empty["task"].is_null());
    }
}
