//! Seat stream channel IO (SEAT-CHANNEL-STREAM slice 1): the runner and
//! channel files behind the `stream` executor. The pure faces (line facts,
//! render, argv, presence classification) live in
//! `fleetd_core::seatstream`; this module owns the process spawning, the
//! channel directory and the ledger writes.
//!
//! Channel layout under `<fleetd_home>/seats/<seat>/`:
//!   stream.jsonl   raw stream-json lines, every turn appended in full
//!   transcript.txt human digest (assistant text / tools / result lines)
//!   session-id     the last claude session id (--resume power-cycle face)
//!   state.json     runner heartbeat: phase, pid, exit, result facts
//!   inbox          text queued by `seat send` while a turn runs
//!   turn.md        the prompt for the next turn (fire / idle-send write it)
//!   stderr.log     claude's stderr (current turn)
//!   runner.log     the runner process's own stdout/stderr (per fire)
//!
//! The runner is a detached `fleetd seat stream-run <seat>` process: it
//! loops turns (turn.md first, then inbox) until both are exhausted. Each
//! finished turn reports the same `stop` SeatEvent the tmux Stop hook
//! posts — ingested in-process (`events::ingest_and_dispatch`), so the
//! verdict, gate, callbacks and auto-continue ride the established path
//! with no HTTP hop. No tmux anywhere in this file.

use crate::events;
use anyhow::{bail, Context, Result};
use fleetd_core::launch;
use fleetd_core::seatstream as core_stream;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The channel directory for one seat.
pub fn channel_dir(seat: &str) -> PathBuf {
    channel_dir_under(&fleetd_core::paths::fleetd_home(), seat)
}

/// The same, with the fleetd home injected (tests never touch the real
/// `~/.fleetd`).
pub fn channel_dir_under(home: &Path, seat: &str) -> PathBuf {
    home.join("seats").join(seat)
}

/// Which agent binary drives a seat's turns (SEAT-CHANNEL-STREAM ④: codex
/// seats ride the same channel, events and faces as claude seats). Stored
/// as a channel-local one-word file so a kind change never touches the
/// ledger schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    Claude,
    Codex,
}

impl AgentKind {
    /// The PATH name of the agent binary.
    pub fn binary(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }

    /// The stream-parse face for one line of the agent's event output.
    pub fn line_fact(
        self,
        line: &str,
    ) -> Result<Option<fleetd_core::seatstream::LineFact>, serde_json::Error> {
        match self {
            AgentKind::Claude => fleetd_core::seatstream::line_fact(line),
            AgentKind::Codex => fleetd_core::seatstream::codex_line_fact(line),
        }
    }

    /// The spawn face: one turn's argv (the prompt rides stdin for both).
    pub fn spawn_argv(self, resume: Option<&str>) -> Vec<String> {
        match self {
            AgentKind::Claude => fleetd_core::seatstream::spawn_argv(resume),
            AgentKind::Codex => fleetd_core::seatstream::codex_spawn_argv(resume),
        }
    }
}

/// Read a channel's agent kind; claude unless the file says `codex` (a
/// missing file = a pre-existing claude channel, no migration).
pub fn agent_kind(dir: &Path) -> AgentKind {
    match std::fs::read_to_string(dir.join("agent")) {
        Ok(s) if s.trim().eq_ignore_ascii_case("codex") => AgentKind::Codex,
        _ => AgentKind::Claude,
    }
}

/// Persist a channel's agent kind (the `seat bootstrap --agent` face).
pub fn set_agent_kind(dir: &Path, kind: AgentKind) -> Result<()> {
    std::fs::write(dir.join("agent"), format!("{}\n", kind.binary()))
        .with_context(|| format!("write {}", dir.join("agent").display()))
}

/// Runner heartbeat persisted each phase change (atomic rename: the
/// reconciler may read concurrently).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RunState {
    /// "running" (a claude process is alive under this runner) | "exited".
    pub phase: String,
    /// The runner's pid (the claude child shares its process group — one
    /// group signal takes the turn down).
    pub pid: u32,
    pub exit_code: Option<i32>,
    /// The claude session id of the last turn.
    pub session_id: Option<String>,
    /// The last result subtype ("success", "error_max_turns", …).
    pub result: Option<String>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    /// Turns this runner has completed.
    pub turn: u64,
    /// Epoch seconds of the last write.
    pub updated_at: u64,
}

impl RunState {
    pub fn running(pid: u32, turn: u64) -> RunState {
        RunState {
            phase: "running".into(),
            pid,
            turn,
            updated_at: now_secs(),
            ..Default::default()
        }
    }

    pub fn write(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join("state.json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_string(self).context("serialize run state")?,
        )
        .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, dir.join("state.json"))
            .with_context(|| format!("rename into {}", dir.join("state.json").display()))?;
        Ok(())
    }
}

/// Read the runner state; None when the seat never ran (no state file).
pub fn state_read(dir: &Path) -> Option<RunState> {
    let raw = std::fs::read_to_string(dir.join("state.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Check the runner rather than guessing from age of the transcript.
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        // A nonblocking wait distinguishes an exited process from a live
        // runner without starting a subprocess or asking for kill rights.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let result = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            result == WAIT_TIMEOUT
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn file_age(path: &Path, now: f64) -> Option<f64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let stamp = modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    Some((now - stamp).max(0.0))
}

fn stream_presence(dir: &Path, now: f64) -> fleetd_core::presence::State {
    use core_stream::StreamPhase;
    let state = state_read(dir);
    if let Some(running) = state.as_ref().filter(|s| s.phase == "running" && pid_alive(s.pid)) {
        let turn_age = (now - running.updated_at as f64).max(0.0);
        let output_age = file_age(&dir.join("stream.jsonl"), now).filter(|age| *age <= turn_age);
        return core_stream::classify_stream(StreamPhase::Running, output_age);
    }
    let phase = match file_age(&dir.join("turn.md"), now) {
        Some(age) if age < fleetd_core::presence::IDLE_AFTER_SECS => StreamPhase::Queued,
        Some(_) => StreamPhase::Failed,
        None if state.is_none_or(|s| s.phase == "exited" && s.result.is_some()) => StreamPhase::Idle,
        None => StreamPhase::Failed,
    };
    core_stream::classify_stream(phase, None)
}

/// A prompt already handed to a launching runner occupies the seat as well.
pub fn busy(dir: &Path) -> bool {
    use fleetd_core::presence::State;
    matches!(
        stream_presence(dir, now_secs() as f64),
        State::Queued | State::Active | State::Thinking
    )
}

/// Append one raw line to the seat's stream.jsonl and its digest (when it
/// renders one) to transcript.txt. Returns the captured session id, if the
/// line carried one.
fn record_line(
    line: &str,
    kind: AgentKind,
    stream: &mut std::fs::File,
    transcript: &mut std::fs::File,
) -> Option<String> {
    let _ = writeln!(stream, "{line}");
    let fact = match kind.line_fact(line) {
        Ok(f) => f,
        Err(_) => return None,
    };
    let sid = fact.as_ref().and_then(|f| f.session_id.clone());
    if let Some(f) = fact {
        if let Some(text) = core_stream::render_fact(&f) {
            let _ = writeln!(transcript, "{text}");
        }
    }
    sid
}

/// One turn: spawn the agent, stream its stdout into the channel files,
/// wait, return what the stream said. `report` is the stop-event face —
/// the runner passes the real ledger ingest, tests pass a recorder.
pub struct TurnOutcome {
    pub session_id: Option<String>,
    pub result_subtype: Option<String>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    pub exit_code: i32,
}

pub fn run_one_turn(
    dir: &Path,
    workdir: &Path,
    prompt: &str,
    resume: Option<&str>,
    kind: AgentKind,
    agent_bin: &Path,
    report: &dyn Fn(&str) -> String,
) -> Result<TurnOutcome> {
    let argv = kind.spawn_argv(resume);
    let prompt_full = format!(
        "{}\n(fleetd stream seat turn, {})",
        prompt,
        chrono::Utc::now().format("%Y-%m-%d")
    );
    let err_file = std::fs::File::create(dir.join("stderr.log"))
        .with_context(|| format!("create {}", dir.join("stderr.log").display()))?;
    let mut child = Command::new(agent_bin)
        .args(&argv)
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(err_file))
        .spawn()
        .with_context(|| format!("spawn {} turn in {}", kind.binary(), workdir.display()))?;
    // The prompt is stdin (never argv — a leading-dash prompt reads as an
    // option flag; caught live 2026-12-04). The pipe buffer holds a turn
    // book, so the write cannot deadlock; dropping closes stdin and claude
    // proceeds.
    if let Some(mut sin) = child.stdin.take() {
        use std::io::Write;
        let _ = sin.write_all(prompt_full.as_bytes());
    }
    let mut stream = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("stream.jsonl"))
        .context("open stream.jsonl")?;
    let mut transcript = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("transcript.txt"))
        .context("open transcript.txt")?;
    let mut session_id: Option<String> = None;
    let mut result: Option<(String, Option<f64>, Option<u64>)> = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            let sid = record_line(&line, kind, &mut stream, &mut transcript);
            if sid.is_some() {
                session_id = sid;
            }
            if let Ok(Some(f)) = kind.line_fact(&line) {
                if f.is_result {
                    result = Some((
                        f.subtype.unwrap_or_else(|| "unknown".into()),
                        f.cost_usd,
                        f.duration_ms,
                    ));
                }
            }
        }
    }
    let status = child.wait().context("wait for the agent turn")?;
    let exit_code = status.code().unwrap_or(-1);
    let (subtype, cost, dur) = match result {
        Some((s, c, d)) => (Some(s), c, d),
        None => (None, None, None),
    };
    let outcome = TurnOutcome {
        session_id,
        result_subtype: subtype,
        cost_usd: cost,
        duration_ms: dur,
        exit_code,
    };
    // The stop event face: same payload the tmux Stop hook posts, judged
    // against the seat's workspace the same way.
    let ev = stop_event(workdir, attempt_of(dir));
    let _verdict = report(&ev);
    Ok(outcome)
}

/// DISPATCH-ATTEMPT-001: the channel's one-word `attempt` file — the
/// dispatch row the current turn belongs to, written whenever a row is
/// recorded (fire / auto-feed). The runner stamps it on the stop event so
/// a late or replayed stop attributes to its own attempt, never to
/// whatever happens to be in flight now.
fn set_attempt(dir: &Path, id: i64) -> Result<()> {
    std::fs::write(dir.join("attempt"), id.to_string()).context("write attempt")
}

fn attempt_of(dir: &Path) -> Option<i64> {
    std::fs::read_to_string(dir.join("attempt"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn sid_short(sid: &Option<String>) -> String {
    match sid {
        Some(s) => s.chars().take(8).collect(),
        None => "-".into(),
    }
}

/// The `stop` SeatEvent JSON for a finished stream turn: git facts from the
/// seat workspace, todo counts from the seat dir — byte-compatible with
/// what the tmux Stop hook posts.
fn stop_event(workdir: &Path, attempt: Option<i64>) -> String {
    let seat = workdir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let head = git_head(workdir);
    let dirty = git_dirty(workdir);
    // Count the todo of the workdir the turn actually ran in (slice 2 fix:
    // the seat-convention path read 0/0 for scratch workspaces and starved
    // the feed — the stop event's open/blocked drive the continuation).
    let (open, blocked) = fleetd_core::presence::todo_counts_at(workdir);
    serde_json::json!({
        "seat": seat,
        "head": head,
        "open": open,
        "blocked": blocked,
        "dirty": dirty,
        "kind": "stop",
        "attempt": attempt,
    })
    .to_string()
}

fn git_out(workdir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(args)
        .output()
        .ok()?;
    let ok = out.status.success();
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    ok.then_some(text).filter(|t| !t.is_empty())
}

fn git_head(workdir: &Path) -> Option<String> {
    git_out(workdir, &["rev-parse", "--short", "HEAD"])
}

fn git_dirty(workdir: &Path) -> i64 {
    git_out(workdir, &["status", "--porcelain"])
        .map(|s| s.lines().count() as i64)
        .unwrap_or(0)
}

/// The runner main loop core (`fleetd seat stream-run <seat>`): turn.md
/// first, then inbox, until both are exhausted. Each turn resumes the
/// seat's prior claude session when one is on record (the --resume
/// power-cycle face). `report` defaults to the real ledger ingest; tests
/// inject a recorder and explicit dirs.
pub fn run_turns_in(
    dir: &Path,
    workdir: &Path,
    report: &dyn Fn(&str) -> String,
    agent_bin: &Path,
    kind: AgentKind,
) -> Result<()> {
    let mut turn_no: u64 = state_read(dir).map(|s| s.turn).unwrap_or(0);
    loop {
        let prompt = match take_prompt(dir) {
            Some(p) => p,
            None => return Ok(()),
        };
        turn_no += 1;
        let resume = read_session_id(dir);
        let mut st = RunState::running(std::process::id(), turn_no);
        st.session_id = resume.clone();
        st.write(dir)?;
        {
            let mut t = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("transcript.txt"))
                .context("open transcript.txt")?;
            let _ = writeln!(
                t,
                "--- turn {} ({}) resume={} ---",
                turn_no,
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                resume.as_deref().unwrap_or("fresh")
            );
            let _ = writeln!(t, "» {}", prompt.replace(['\r', '\n'], " "));
        }
        let outcome =
            run_one_turn(dir, workdir, &prompt, resume.as_deref(), kind, agent_bin, report);
        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => {
                // Claude missing / spawn refused: the state says exited with
                // no result — presence reads dead, honest about the cause.
                let mut t = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("transcript.txt"))
                    .context("open transcript.txt")?;
                let _ = writeln!(t, "■ turn failed: {e:#}");
                let mut st = RunState::running(std::process::id(), turn_no);
                st.phase = "exited".into();
                st.exit_code = Some(-1);
                st.turn = turn_no;
                st.write(dir)?;
                bail!("turn failed: {e:#}");
            }
        };
        if let Some(sid) = &outcome.session_id {
            let _ = std::fs::write(dir.join("session-id"), format!("{sid}\n"));
        }
        let mut st = RunState::running(std::process::id(), turn_no);
        st.phase = "exited".into();
        st.exit_code = Some(outcome.exit_code);
        st.session_id = outcome.session_id.clone();
        st.result = outcome.result_subtype.clone();
        st.cost_usd = outcome.cost_usd;
        st.duration_ms = outcome.duration_ms;
        st.turn = turn_no;
        st.write(dir)?;
        println!(
            "turn {} exit={} result={} session={} (reported)",
            turn_no,
            outcome.exit_code,
            outcome.result_subtype.as_deref().unwrap_or("none"),
            sid_short(&outcome.session_id)
        );
    }
}

/// The runner's CLI entry (`fleetd seat stream-run <seat>`): resolves the
/// channel dir and workspace from the ledger, reports through the real
/// ledger ingest (verdict + gate + callbacks + auto-continue, the exact
/// path a tmux Stop hook's POST takes), and locates the seat's agent
/// binary (claude by default; `agent` file says codex → codex) on PATH.
pub fn run_turns_with(seat: &str) -> Result<()> {
    let dir = channel_dir(seat);
    let workdir = seat_workdir(seat);
    let kind = agent_kind(&dir);
    let bin = launch::locate(kind.binary()).with_context(|| {
        format!(
            "{} not found on PATH or in ~/.local/bin (stream seat needs it)",
            kind.binary()
        )
    })?;
    run_turns_in(&dir, &workdir, &ledger_report, &bin, kind)
}

/// The runner's stop-event face: the real ledger ingest.
pub fn ledger_report(raw: &str) -> String {
    match events::ingest_and_dispatch(raw, true) {
        Ok((verdict, summary)) => format!("{verdict} {summary}"),
        Err(e) => format!("ingest failed: {e:#}"),
    }
}

/// The seat workspace: the seats row's `cwd` when recorded, else the
/// fleet-wide seat=workspace-dir convention.
pub fn seat_workdir(seat: &str) -> PathBuf {
    if let Ok(c) = store::ledger::open() {
        if let Ok(cwd) =
            c.query_row("SELECT cwd FROM seats WHERE seat = ?1", [seat], |r| {
                r.get::<_, String>(0)
            })
        {
            if !cwd.is_empty() && Path::new(&cwd).is_dir() {
                return PathBuf::from(cwd);
            }
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("workspaces")
        .join(seat)
}

/// Claim the next prompt: turn.md (a fire / idle-send) wins over the inbox
/// (texts queued while a turn ran). The inbox is claimed by rename so a
/// crash mid-turn cannot double-deliver.
fn take_prompt(dir: &Path) -> Option<String> {
    let turn = dir.join("turn.md");
    if turn.is_file() {
        let body = std::fs::read_to_string(&turn).ok()?;
        let _ = std::fs::remove_file(&turn);
        return Some(body.trim().to_string()).filter(|s| !s.is_empty());
    }
    let inbox = dir.join("inbox");
    if inbox.is_file() {
        let claimed = dir.join("inbox.claimed");
        std::fs::rename(&inbox, &claimed).ok()?;
        let body = std::fs::read_to_string(&claimed).ok()?;
        let _ = std::fs::remove_file(&claimed);
        return Some(body.trim().to_string()).filter(|s| !s.is_empty());
    }
    None
}

fn read_session_id(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("session-id"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Spawn one detached runner for `seat` after placing `prompt` in turn.md.
/// `record` controls whether a dispatch row is written (fire records the
/// raw task as the tag; an idle-send does not — parity with the tmux seat
/// send).
fn spawn_runner(
    c: Option<&rusqlite::Connection>,
    seat: &str,
    task_tag: &str,
    prompt: &str,
    dir: &Path,
) -> Result<(Option<i64>, launch::Started)> {
    // The dispatch row IS the attempt identity: recorded here (fire) and
    // on the inbox feed below, stamped into the channel file so the
    // runner's stop event carries it.
    let id = match c {
        Some(c) => {
            let id = store::ledger::record_dispatch(c, seat, task_tag, None)?;
            set_attempt(dir, id)?;
            Some(id)
        }
        None => None,
    };
    std::fs::write(dir.join("turn.md"), prompt).context("write turn.md")?;
    Ok((id, start_runner(seat, dir)?))
}

fn start_runner(seat: &str, dir: &Path) -> Result<launch::Started> {
    let self_exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "fleetd".to_string());
    let workdir = seat_workdir(seat);
    launch::start_split(
        &self_exe,
        ["seat".to_string(), "stream-run".to_string(), seat.to_string()].as_slice(),
        &workdir,
        &dir.join("runner.log"),
        &dir.join("runner.log"),
        launch::DEFAULT_GRACE,
    )
    .with_context(|| format!("spawn stream runner for {seat}"))
}

/// Fire a task at a stream seat: busy check, dispatch row, task file,
/// detached runner. The caller (seat_fire) has already gated. The KB quick
/// sheet rides in front of the task, same as tmux fire (SEATKB-001).
pub fn fire(c: &rusqlite::Connection, seat: &str, task: &str, callback: Option<&str>) -> Result<()> {
    let _launch = fleetd_core::singleinstance::acquire(&format!("stream-fire-{seat}"))
        .map_err(anyhow::Error::msg)?;
    let dir = channel_dir(seat);
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;
    if busy(&dir) {
        bail!(
            "{seat}: TURN-IN-FLIGHT (stream seat runs one turn at a time; use `fleetd seat send {seat} \"<text>\"` to queue a follow-up)"
        );
    }
    // FLEET-FLEETVIEW-001: a turn spawned here runs on this machine — keep
    // the seat's machine attribution fresh for the fleet map (no-op when
    // the seat has no ledger row yet).
    store::ledger::set_machine(c, seat, &fleetd_core::topology::hostname())?;
    let kb = store::kb::read_kb(seat).unwrap_or_default();
    let prompt = format!(
        "{kb}\n执行 {task} (dispatch {})",
        chrono::Local::now().format("%Y-%m-%d")
    );
    if let Some(url) = callback {
        let r = crate::callback::register(seat, url, "seat fire", Some(task))?;
        println!("CALLBACK {seat} -> {} (fires on the turn's stop event)", r.url);
    }
    let (id, started) = spawn_runner(Some(c), seat, task, &prompt, &dir)?;
    println!(
        "{seat} | DELIVERED stream runner {} (dispatch {} dir {})",
        started.describe(),
        id.map(|i| i.to_string()).unwrap_or_else(|| "-".into()),
        dir.display()
    );
    Ok(())
}

/// Hand off a queue claim and record its dispatch before the runner can
/// report a result. Fast turns and the checker both observe the same attempt.
pub fn fire_queued(
    c: &rusqlite::Connection,
    job: &store::queue::QueueRow,
    task_tag: &str,
    prompt: &str,
) -> Result<()> {
    let seat = &job.repo;
    let dir = channel_dir(seat);
    let _launch = fleetd_core::singleinstance::acquire(&format!("stream-fire-{seat}"))
        .map_err(anyhow::Error::msg)?;
    std::fs::create_dir_all(&dir)?;
    anyhow::ensure!(!busy(&dir), "{seat}: turn in flight");
    anyhow::ensure!(
        launch::locate(agent_kind(&dir).binary()).is_some(),
        "{seat}: stream agent is unavailable"
    );
    // FLEET-FLEETVIEW-001: same machine stamp as `fire` — the turn runs here.
    store::ledger::set_machine(c, seat, &fleetd_core::topology::hostname())?;
    let tx = c.unchecked_transaction()?;
    let claim = store::queue::get_row(&tx, &job.id)?;
    anyhow::ensure!(
        claim.status == "claimed"
            && claim.claimed_by.as_deref() == Some(store::queue::DISPATCHER)
            && claim.attempt == job.attempt,
        "{}: queue claim has changed",
        job.id
    );
    let attempt = store::ledger::record_dispatch(&tx, seat, task_tag, None)?;
    store::queue::mark_delivered(&tx, &job.id, seat)?;
    let launch = (|| {
        set_attempt(&dir, attempt)?;
        std::fs::write(dir.join("turn.md"), prompt).context("write turn.md")?;
        tx.commit()?;
        start_runner(seat, &dir)
    })();
    match launch {
        Ok(started) => {
            println!("{seat} | DELIVERED stream runner {} (dispatch {attempt})", started.describe());
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(dir.join("turn.md"));
            let _ = std::fs::remove_file(dir.join("attempt"));
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "UPDATE dispatches SET state='done', outcome='launch_failed', finished_at=?2
                 WHERE id=?1 AND finished_at IS NULL",
                rusqlite::params![attempt, now_secs() as i64],
            )?;
            if tx.execute(
                "UPDATE task_queue SET status='claimed', claimed_by=?1
                 WHERE id=?2 AND attempt=?3 AND status='delivered' AND claimed_by=?4",
                rusqlite::params![store::queue::DISPATCHER, job.id, job.attempt, seat],
            )? == 1 {
                store::seatqueue::finish_task(&tx, &job.id, "expired")?;
            }
            tx.commit()?;
            Err(error)
        }
    }
}

/// Two-way intervention face: a busy seat takes the text into its inbox
/// (the running runner picks it up as the next resume turn); an idle seat
/// gets it as a fresh turn (no dispatch row — parity with the tmux seat
/// send, which records nothing).
pub fn send(seat: &str, text: &str) -> Result<String> {
    let dir = channel_dir(seat);
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;
    if busy(&dir) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("inbox"))
            .context("open inbox")?;
        writeln!(f, "{text}").context("append inbox")?;
        return Ok(format!(
            "{seat} | QUEUED (turn in flight; runs as the next resume turn)"
        ));
    }
    let (_, started) = spawn_runner(None, seat, text, text, &dir)?;
    Ok(format!("{seat} | SENT (fresh turn, runner {})", started.describe()))
}

/// The standing continuation order (2026-12-03 user order — the same
/// discipline every fleet seat runs under): the seat keeps its own todo.md
/// moving, closing out the previous unit first when the tree is dirty.
pub const CONTINUE_PROMPT: &str = "继续 todo.md 的下一单(自动续派令):若 git status 有未提交面=上单未收口,先按门禁收口(测试+提交+推送+勾行)再开新单;完成一单立即取下一单,全程不问不等;被阻塞的单标 blocked 并取下一个未阻塞单;完成=commit+push 落地远端。";

/// The event-driven continuation feed (SEAT-CHANNEL-STREAM slice 2, the
/// trigger half of AUTO-DISPATCH-001): the seat's own stop event carried
/// actionable todo, so the seat continues through its channel. The runner
/// ingests its own stop event in-process, so in practice the prompt lands
/// in the inbox of the very runner that reported it and is eaten between
/// turns — one feed per completed turn, the turn boundary is the throttle
/// (the STALL backoff lands with AUTO-DISPATCH-001). The noauto contract
/// carries over from the tmux side unchanged.
/// `Ok(None)` = gated (noauto), `Some(how)` = fed via `how`.
pub fn feed(c: &rusqlite::Connection, seat: &str) -> Result<Option<String>> {
    if fleetd_core::paths::noauto_flag_set("ALL") || fleetd_core::paths::noauto_flag_set(seat) {
        return Ok(None);
    }
    feed_in(&channel_dir(seat), Some(c), seat)
}

/// The conventional-workdir face: discovery reads the seat's own
/// `~/workspaces/<seat>/todo.md` (the same resolution the stop-event todo
/// counts use).
fn feed_in(
    dir: &Path,
    c: Option<&rusqlite::Connection>,
    seat: &str,
) -> Result<Option<String>> {
    let workdir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("workspaces")
        .join(seat);
    feed_in_at(dir, c, seat, &workdir)
}

/// Dir-injected body: a busy seat takes the prompt into its inbox; an idle
/// seat gets a fresh runner turn recorded as `auto-feed` (this is an
/// automatic dispatch, unlike the human `send` face, which records nothing).
fn feed_in_at(
    dir: &Path,
    c: Option<&rusqlite::Connection>,
    seat: &str,
    workdir: &Path,
) -> Result<Option<String>> {
    std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    // AUTO-DISPATCH-001 ② pointed discovery: name the seat's first open
    // P0/P1 unit instead of only nudging "continue" — finding the next
    // unit is the fleet's job; picking how to run it stays the seat's.
    // No P0/P1 candidate -> the generic order alone (still correct).
    let pointer = fleetd_core::presence::next_task_at(workdir);
    let prompt = match &pointer {
        Some(t) => format!("{CONTINUE_PROMPT}\n(自动指派)下一单: {t}"),
        None => CONTINUE_PROMPT.to_string(),
    };
    if busy(dir) {
        // The inbox turn still counts as a dispatch: its stop event needs a
        // baseline to classify against, or it reads untracked and the
        // continuation chain dies after one fed turn (caught live
        // 2026-12-04: the scratch loop went stalled -> completed ->
        // untracked, and a third todo item would have starved there).
        if let Some(c) = c {
            let id = store::ledger::record_dispatch(c, seat, "auto-feed", None)?;
            set_attempt(dir, id)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("inbox"))
            .context("open inbox")?;
        writeln!(f, "{prompt}").context("append inbox")?;
        feed_event(c, seat, "inbox", pointer.as_deref())?;
        return Ok(Some("inbox".into()));
    }
    spawn_runner(c, seat, "auto-feed", &prompt, dir)?;
    feed_event(c, seat, "turn", pointer.as_deref())?;
    Ok(Some("turn".into()))
}

/// AUTO-DISPATCH-001 ⑥: every feed leaves one seat_feed row on the same
/// events chain the stop hooks write, so `fleetd seat-feed list` shows
/// what the auto-feeder did and which unit it pointed at — the shell
/// watcher kept no such trail.
fn feed_event(
    c: Option<&rusqlite::Connection>,
    seat: &str,
    how: &str,
    pointer: Option<&str>,
) -> Result<()> {
    if let Some(c) = c {
        let note = format!("{how} {}", pointer.unwrap_or("(none)"));
        store::ledger::record_event(c, seat, "seat_feed", None, Some(&note))?;
    }
    Ok(())
}

/// Stop a stream seat (hard): one signal to the runner's process group
/// takes the runner and its claude child down, then the gate closes.
/// Returns a human line; best effort on a missing/stale pid.
pub fn stop(seat: &str, hard: bool) -> Result<String> {
    let dir = channel_dir(seat);
    let mut line = String::from("no runner recorded");
    if let Some(mut st) = state_read(&dir) {
        if st.pid > 0 {
            #[cfg(unix)]
            {
                // Negative pid = the whole process group (runner + claude).
                let _ = Command::new("kill")
                    .args(["-TERM", &format!("-{}", st.pid)])
                    .output();
                if hard {
                    let _ = Command::new("kill")
                        .args(["-KILL", &format!("-{}", st.pid)])
                        .output();
                }
            }
            line = format!("signaled group -{}", st.pid);
        }
        // The state lies now (no runner left to update it) — mark exited so
        // presence stops reading a phantom busy.
        st.phase = "exited".into();
        st.pid = 0;
        let _ = st.write(&dir);
    }
    Ok(format!("{seat} | STOPPED {line} (gate handled by caller)"))
}

/// Complete lines appended to `path` since `*offset` (SEAT-CHANNEL-STREAM
/// slice 3, the SSE increment face): advances `*offset` past the last
/// newline seen; a trailing partial line waits for its newline. A
/// truncated/rewritten file resets the offset so the stream re-reads from
/// the top instead of silently skipping. Byte offsets, lossy at line
/// boundaries only — a mid-character cut can never strand the offset.
pub fn new_lines_since(path: &Path, offset: &mut u64) -> Vec<String> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let len = meta.len();
    if len < *offset {
        *offset = 0;
    }
    if len == *offset {
        return Vec::new();
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    use std::io::{Read as _, Seek as _, SeekFrom};
    if f.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let Some(pos) = bytes.iter().rposition(|b| *b == b'\n') else {
        return Vec::new();
    };
    *offset += (pos + 1) as u64;
    String::from_utf8_lossy(&bytes[..=pos])
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect()
}

/// Human attach face: the transcript tail, optionally following. Returns
/// Err when the seat has no channel yet.
pub fn attach(seat: &str, lines: usize, follow: bool, stop: &dyn Fn() -> bool) -> Result<String> {
    attach_under(&fleetd_core::paths::fleetd_home(), seat, lines, follow, stop)
}

/// The same with the fleetd home injected (tests never touch the real
/// `~/.fleetd`).
pub fn attach_under(
    home: &Path,
    seat: &str,
    lines: usize,
    follow: bool,
    stop: &dyn Fn() -> bool,
) -> Result<String> {
    let path = channel_dir_under(home, seat).join("transcript.txt");
    if !path.is_file() {
        bail!(
            "{seat}: NO-STREAM (no channel transcript at {}; is the seat executor=stream and has it fired a turn?)",
            path.display()
        );
    }
    let out = tail_file(&path, lines);
    if !follow {
        return Ok(out);
    }
    // Poll-follow: print new bytes as they land until the caller says stop.
    print!("{out}");
    let _ = std::io::stdout().flush();
    let mut offset = std::fs::metadata(&path)?.len();
    loop {
        if stop() {
            return Ok(String::new());
        }
        std::thread::sleep(std::time::Duration::from_millis(800));
        let len = match std::fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(_) => continue,
        };
        if len <= offset {
            continue;
        }
        let mut f = std::fs::File::open(&path)?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        offset = len;
        print!("{}", String::from_utf8_lossy(&buf));
        let _ = std::io::stdout().flush();
    }
}

/// Last `lines` lines of one file, newline-terminated (the attach and SSE
/// faces share the tail).
pub fn tail_file(path: &Path, lines: usize) -> String {
    let core_lines = fleetd_core::presence::tail_lines(path).unwrap_or_default();
    let start = core_lines.len().saturating_sub(lines);
    core_lines[start..].join("\n") + "\n"
}

/// Presence reconciliation for every registered stream seat (the tmux round
/// walks sessions; this walks the seats table's stream rows). Returns rows
/// written.
pub fn reconcile_round(c: &rusqlite::Connection, now: f64) -> Result<usize> {
    let mut st = c.prepare("SELECT seat FROM seats WHERE executor = 'stream'")?;
    let seats: Vec<String> = st
        .query_map([], |r| r.get(0))
        .and_then(|m| m.collect::<std::result::Result<Vec<_>, _>>())?;
    let mut written = 0;
    for seat in seats {
        let dir = channel_dir(&seat);
        let stream_path = dir.join("stream.jsonl");
        let mtime_age = file_age(&stream_path, now);
        let state = stream_presence(&dir, now);
        let (open, blocked) = fleetd_core::presence::todo_counts(&seat);
        store::ledger::presence_upsert(
            c,
            &seat,
            state.as_str(),
            Some(stream_path.to_string_lossy().as_ref()),
            None,
            mtime_age.map(|a| a as i64),
            false,
            open,
            blocked,
            now as i64,
        )?;
        written += 1;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_presence_distinguishes_queue_live_turn_and_idle() {
        use fleetd_core::presence::State;
        let dir = temp("presence-phases");
        let now = now_secs() as f64;
        assert_eq!(stream_presence(&dir, now), State::Idle);
        std::fs::write(dir.join("turn.md"), "waiting").unwrap();
        assert_eq!(stream_presence(&dir, now), State::Queued);
        assert!(busy(&dir));
        assert_eq!(
            stream_presence(&dir, now + fleetd_core::presence::IDLE_AFTER_SECS + 1.0),
            State::Dead
        );
        std::fs::remove_file(dir.join("turn.md")).unwrap();
        let mut state = RunState::running(std::process::id(), 1);
        state.write(&dir).unwrap();
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
        assert_eq!(stream_presence(&dir, now_secs() as f64), State::Thinking);
        std::fs::write(dir.join("stream.jsonl"), "{}\n").unwrap();
        assert_eq!(stream_presence(&dir, now_secs() as f64), State::Active);
        state.phase = "exited".into();
        state.result = Some("success".into());
        state.write(&dir).unwrap();
        assert_eq!(stream_presence(&dir, now_secs() as f64), State::Idle);
        assert!(!busy(&dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-seatstream-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const FIXTURE: &str = concat!(
        r#"{"type":"system","subtype":"init","session_id":"sess-9"}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working on it"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{}}]}}"#,
        "\n",
        r#"{"type":"result","subtype":"success","cost_usd":0.05,"duration_ms":1500,"session_id":"sess-9"}"#,
        "\n",
    );

    /// A recorded report face: captures the stop-event JSON instead of
    /// touching the real ledger (tests never write the production books).
    fn recorder() -> (impl Fn(&str) -> String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let arc = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let arc2 = arc.clone();
        (move |raw: &str| {
            arc2.lock().unwrap().push(raw.to_string());
            "completed noop: test".into()
        }, arc)
    }

    /// A fake claude: prints the given fixture body then exits. Argv lands
    /// as `prompt_seen=` lines (the --resume proof); stdin lands as one
    /// `stdin_seen=` line (the prompt transport proof).
    fn fake_claude(dir: &Path, body: &str, exit: i32) -> PathBuf {
        let bin = dir.join("fake-claude");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf 'prompt_seen=%s\\n' \"$@\"\nprintf 'stdin_seen=%s\\n' \"$(cat)\"\nprintf '%s\\n' '{body}'\nexit {exit}\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[test]
    fn state_round_trips_through_the_channel_dir() {
        let dir = temp("state");
        let st = RunState::running(4242, 3);
        st.write(&dir).unwrap();
        let back = state_read(&dir).unwrap();
        assert_eq!(back.phase, "running");
        assert_eq!(back.pid, 4242);
        assert_eq!(back.turn, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_is_running_phase_with_a_live_pid_only() {
        let dir = temp("busy");
        // Exited state: never busy.
        let mut st = RunState::running(1, 1);
        st.phase = "exited".into();
        st.write(&dir).unwrap();
        assert!(!busy(&dir));
        // Running with an impossible pid (no such process): not busy — a
        // dead runner must never read as an in-flight turn.
        let st2 = RunState::running(4_000_000_000u64 as u32, 2);
        st2.write(&dir).unwrap();
        assert!(!busy(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_kind_reads_the_channel_file() {
        let dir = temp("agentkind");
        // Missing file: a pre-existing channel stays claude (no migration).
        assert_eq!(agent_kind(&dir), AgentKind::Claude);
        set_agent_kind(&dir, AgentKind::Codex).unwrap();
        assert_eq!(agent_kind(&dir), AgentKind::Codex);
        std::fs::write(dir.join("agent"), "claude\n").unwrap();
        assert_eq!(agent_kind(&dir), AgentKind::Claude);
        // Garbage never promotes a seat to codex.
        std::fs::write(dir.join("agent"), "cortex\n").unwrap();
        assert_eq!(agent_kind(&dir), AgentKind::Claude);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CODEX_FIXTURE: &str = concat!(
        r#"{"type":"thread.started","thread_id":"thrd-42"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"codex at work"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"i1","type":"command_execution","command":"cargo build","status":"success"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"i2","type":"reasoning","text":"hidden thinking"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
        "\n",
    );

    #[test]
    fn a_codex_seat_streams_the_codex_contract() {
        let dir = temp("codex-turn");
        let workdir = temp("codex-ws");
        std::fs::create_dir_all(&workdir).unwrap();
        let (report, events) = recorder();
        let bin = fake_claude(&workdir, CODEX_FIXTURE, 0);
        let outcome = run_one_turn(
            &dir,
            &workdir,
            "codex_marker do things",
            None,
            AgentKind::Codex,
            &bin,
            &report,
        )
        .unwrap();
        // Session id from thread.started (not claude's init).
        assert_eq!(outcome.session_id.as_deref(), Some("thrd-42"));
        // turn.completed is the terminal result.
        assert_eq!(outcome.result_subtype.as_deref(), Some("success"));
        assert_eq!(outcome.exit_code, 0);
        // Human transcript: the codex digest, reasoning items suppressed.
        let t = std::fs::read_to_string(dir.join("transcript.txt")).unwrap();
        assert!(t.contains("◆ codex at work"), "{t}");
        assert!(t.contains("▷ cargo build"), "{t}");
        assert!(t.contains("■ result success"), "{t}");
        assert!(!t.contains("hidden thinking"), "reasoning leaked: {t}");
        assert!(!t.contains("\"type\":\"item"), "raw JSON leaked: {t}");
        // The raw stream keeps everything, byte-faithful.
        let stream = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap();
        assert!(stream.contains("thread.started"), "{stream}");
        assert!(stream.contains("reasoning"), "{stream}");
        // One stop event, tmux-hook shape — the codex seat rides the same
        // verdict/gate/feed path.
        assert_eq!(events.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn a_codex_resume_turn_uses_the_resume_subcommand() {
        let dir = temp("codex-resume");
        let workdir = temp("codex-resume-ws");
        std::fs::create_dir_all(&workdir).unwrap();
        let (report, _events) = recorder();
        // The fake echoes argv, so the resume face lands in the raw stream.
        let bin = fake_claude(&workdir, CODEX_FIXTURE, 0);
        run_one_turn(
            &dir,
            &workdir,
            "next",
            Some("thrd-42"),
            AgentKind::Codex,
            &bin,
            &report,
        )
        .unwrap();
        let stream = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap();
        assert!(
            stream.contains("prompt_seen=resume"),
            "codex resume subcommand: {stream}"
        );
        assert!(stream.contains("prompt_seen=thrd-42"), "{stream}");
        assert!(stream.contains("prompt_seen=-"), "stdin placeholder: {stream}");
        assert!(stream.contains("stdin_seen=next"), "prompt on stdin: {stream}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn feed_to_a_busy_seat_lands_in_the_inbox_append_only() {
        let dir = temp("feedbusy");
        // This test process is alive, so the state reads busy — exactly the
        // in-runner shape: the feed lands in the inbox of the runner that
        // reported the stop event, and the turn loop eats it next round.
        let st = RunState::running(std::process::id(), 1);
        st.write(&dir).unwrap();
        let how = feed_in(&dir, None, "feed-seat").unwrap().unwrap();
        assert_eq!(how, "inbox");
        feed_in(&dir, None, "feed-seat").unwrap().unwrap();
        let inbox = std::fs::read_to_string(dir.join("inbox")).unwrap();
        assert_eq!(inbox.lines().count(), 2, "append-only inbox: {inbox}");
        assert!(
            inbox.contains("todo.md"),
            "the continuation order rides verbatim: {inbox}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn feed_to_a_busy_seat_records_the_dispatch_row() {
        let dir = temp("feedbusyrow");
        let st = RunState::running(std::process::id(), 1);
        st.write(&dir).unwrap();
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
        let how = feed_in(&dir, Some(&c), "feed-seat").unwrap().unwrap();
        assert_eq!(how, "inbox");
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM dispatches WHERE tag='auto-feed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "the inbox turn needs a baseline row");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn feed_points_at_the_first_open_p0p1_and_leaves_the_seat_feed_row() {
        let dir = temp("feedpoint");
        let workdir = temp("feedpoint-ws");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(
            workdir.join("todo.md"),
            "- [x] closed thing\n- [ ] TARGET [P1] pointed unit\n",
        )
        .unwrap();
        let st = RunState::running(std::process::id(), 1);
        st.write(&dir).unwrap();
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
                kind TEXT NOT NULL DEFAULT 'stop', verdict TEXT, note TEXT);",
        )
        .unwrap();
        let how = feed_in_at(&dir, Some(&c), "feed-seat", &workdir)
            .unwrap()
            .unwrap();
        assert_eq!(how, "inbox");
        let inbox = std::fs::read_to_string(dir.join("inbox")).unwrap();
        assert!(
            inbox.contains("(自动指派)下一单: TARGET [P1]"),
            "the fed prompt names the unit: {inbox}"
        );
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind='seat_feed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note, "inbox TARGET [P1]");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn feed_without_a_p0p1_candidate_keeps_the_generic_order() {
        let dir = temp("feednopoint");
        let workdir = temp("feednopoint-ws");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(workdir.join("todo.md"), "- [ ] LATE [P2] p2 only\n").unwrap();
        let st = RunState::running(std::process::id(), 1);
        st.write(&dir).unwrap();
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
                kind TEXT NOT NULL DEFAULT 'stop', verdict TEXT, note TEXT);",
        )
        .unwrap();
        feed_in_at(&dir, Some(&c), "feed-seat", &workdir)
            .unwrap()
            .unwrap();
        let inbox = std::fs::read_to_string(dir.join("inbox")).unwrap();
        assert!(
            !inbox.contains("自动指派"),
            "no pointer without a P0/P1 line: {inbox}"
        );
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind='seat_feed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note, "inbox (none)");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn sse_increment_reads_only_complete_new_lines() {
        let dir = temp("sseinc");
        let p = dir.join("transcript.txt");
        let mut off = 0u64;
        assert!(new_lines_since(&p, &mut off).is_empty(), "missing file");
        std::fs::write(&p, "one\ntwo\npar").unwrap();
        let v = new_lines_since(&p, &mut off);
        assert_eq!(v, vec!["one", "two"], "the partial line waits");
        assert!(off < std::fs::metadata(&p).unwrap().len());
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(b"tial\nthree\n").unwrap();
        }
        let v = new_lines_since(&p, &mut off);
        assert_eq!(v, vec!["partial", "three"]);
        assert_eq!(
            off as usize,
            std::fs::metadata(&p).unwrap().len() as usize,
            "offset rides the file end"
        );
        assert!(new_lines_since(&p, &mut off).is_empty(), "quiet at eof");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sse_increment_rereads_after_truncation() {
        let dir = temp("ssetrunc");
        let p = dir.join("transcript.txt");
        std::fs::write(&p, "a\nb\n").unwrap();
        let mut off = 0u64;
        assert_eq!(new_lines_since(&p, &mut off), vec!["a", "b"]);
        std::fs::write(&p, "x\n").unwrap();
        assert_eq!(
            new_lines_since(&p, &mut off),
            vec!["x"],
            "a shorter file resets the offset"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_md_wins_over_inbox_and_both_are_consumed_once() {
        let dir = temp("prompt");
        std::fs::write(dir.join("turn.md"), "the fired task\n").unwrap();
        std::fs::write(dir.join("inbox"), "queued text\n").unwrap();
        let p = take_prompt(&dir).unwrap();
        assert_eq!(p, "the fired task");
        assert!(!dir.join("turn.md").exists(), "turn.md consumed");
        assert!(dir.join("inbox").is_file(), "inbox untouched this round");
        let p2 = take_prompt(&dir).unwrap();
        assert_eq!(p2, "queued text");
        assert!(!dir.join("inbox").exists());
        assert!(!dir.join("inbox.claimed").exists(), "claim cleaned up");
        assert!(take_prompt(&dir).is_none(), "exhausted channel ends the loop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_stop_event_stamps_the_channel_attempt() {
        let dir = temp("attempt");
        std::fs::write(dir.join("attempt"), "42").unwrap();
        assert_eq!(attempt_of(&dir), Some(42));
        let workdir = temp("attempt-ws");
        let raw = stop_event(&workdir, attempt_of(&dir));
        let ev: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(ev["attempt"], 42, "{raw}");
        // No attempt file (or junk in it) reads as absent: null on the wire.
        let raw = stop_event(&workdir, None);
        let ev: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(ev["attempt"].is_null(), "{raw}");
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&workdir).unwrap();
    }

    #[test]
    fn the_runner_reports_its_attempt_on_the_real_path() {
        let dir = temp("attempt-run");
        let workdir = temp("attempt-run-ws");
        std::fs::write(dir.join("attempt"), "7").unwrap();
        let (report, events) = recorder();
        let bin = fake_claude(&workdir, FIXTURE, 0);
        run_one_turn(
            &dir,
            &workdir,
            "prompt_marker do things",
            None,
            AgentKind::Claude,
            &bin,
            &report,
        )
        .unwrap();
        let evs = events.lock().unwrap();
        assert_eq!(evs.len(), 1, "one stop event");
        let ev: serde_json::Value = serde_json::from_str(&evs[0]).unwrap();
        assert_eq!(ev["attempt"], 7, "{}", evs[0]);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&workdir).unwrap();
    }

    /// The full pipeline against a fake claude: fixture lines land in both
    /// files, the session id is captured for --resume, the result facts are
    /// returned, and exactly one stop event is reported.
    #[test]
    fn one_turn_streams_into_both_files_and_reports_the_stop_event() {
        let dir = temp("turn");
        let workdir = temp("turn-ws");
        let (report, events) = recorder();
        let bin = fake_claude(&workdir, FIXTURE, 0);
        let outcome = run_one_turn(
            &dir,
            &workdir,
            "prompt_marker do things",
            None,
            AgentKind::Claude,
            &bin,
            &report,
        )
        .unwrap();
        assert_eq!(outcome.session_id.as_deref(), Some("sess-9"));
        assert_eq!(outcome.result_subtype.as_deref(), Some("success"));
        assert_eq!(outcome.cost_usd, Some(0.05));
        assert_eq!(outcome.duration_ms, Some(1500));
        assert_eq!(outcome.exit_code, 0);
        // Raw stream: every line (JSON and the fake's own noise alike).
        let stream = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap();
        assert!(stream.contains("\"subtype\":\"init\""), "{stream}");
        assert!(stream.contains("prompt_marker"), "{stream}");
        assert!(stream.contains("\"subtype\":\"success\""), "{stream}");
        // Human transcript: digests only, never raw JSON.
        let t = std::fs::read_to_string(dir.join("transcript.txt")).unwrap();
        assert!(t.contains("◆ working on it"), "{t}");
        assert!(t.contains("▷ Bash"), "{t}");
        assert!(t.contains("■ result success"), "{t}");
        assert!(!t.contains("\"type\":\"assistant\""), "raw JSON leaked: {t}");
        // Exactly one stop event with the tmux-hook shape.
        let evs = events.lock().unwrap();
        assert_eq!(evs.len(), 1, "one stop event per turn");
        let ev: serde_json::Value = serde_json::from_str(&evs[0]).unwrap();
        assert_eq!(ev["kind"], "stop");
        assert_eq!(
            ev["seat"],
            workdir.file_name().unwrap().to_str().unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    /// A claude that dies before any result: exit code carried, no result
    /// facts, the stop event still fires — the verdict itself comes from
    /// git, exactly like the hook path.
    #[test]
    fn a_crashed_turn_reports_exit_code_without_result_facts() {
        let dir = temp("crash");
        let workdir = temp("crash-ws");
        let (report, events) = recorder();
        let bin = fake_claude(
            &workdir,
            r#"{"type":"system","subtype":"init","session_id":"x"}"#,
            3,
        );
        let outcome = run_one_turn(&dir, &workdir, "go", None, AgentKind::Claude, &bin, &report).unwrap();
        assert_eq!(outcome.exit_code, 3);
        assert_eq!(outcome.result_subtype, None);
        assert_eq!(outcome.session_id.as_deref(), Some("x"));
        assert_eq!(events.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn run_turns_loops_inbox_and_persists_session_id_for_resume() {
        let root = temp("loop");
        let dir = root.join("ch");
        let workdir = root.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&workdir).unwrap();
        let (report, _events) = recorder();
        std::fs::write(dir.join("turn.md"), "first\n").unwrap();
        std::fs::write(dir.join("inbox"), "second\n").unwrap();
        let bin = fake_claude(&workdir, FIXTURE, 0);
        run_turns_in(&dir, &workdir, &report, &bin, AgentKind::Claude).unwrap();
        // Both turns ran, session-id persisted for the next fire's --resume,
        // and the channel ended exhausted.
        let t = std::fs::read_to_string(dir.join("transcript.txt")).unwrap();
        assert_eq!(t.matches("--- turn ").count(), 2, "{t}");
        // The prompts rode stdin, one per turn.
        let stream = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap();
        assert!(stream.contains("stdin_seen=first"), "{stream}");
        assert!(stream.contains("stdin_seen=second"), "{stream}");
        assert_eq!(
            std::fs::read_to_string(dir.join("session-id"))
                .unwrap()
                .trim(),
            "sess-9"
        );
        let st = state_read(&dir).unwrap();
        assert_eq!(st.phase, "exited");
        assert_eq!(st.turn, 2);
        assert_eq!(st.result.as_deref(), Some("success"));
        assert!(take_prompt(&dir).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The resume arg rides on the second turn when a session id is on
    /// record — the power-cycle face, proven at the argv level.
    #[test]
    fn second_turn_resumes_the_recorded_session() {
        let root = temp("resume");
        let dir = root.join("ch");
        let workdir = root.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&workdir).unwrap();
        let (report, _events) = recorder();
        std::fs::write(dir.join("turn.md"), "first\n").unwrap();
        let bin = fake_claude(&workdir, FIXTURE, 0);
        run_turns_in(&dir, &workdir, &report, &bin, AgentKind::Claude).unwrap();
        // The first turn was fresh (no --resume on argv 1..n).
        let stream = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap();
        assert!(!stream.contains("prompt_seen=--resume"), "first turn must be fresh");
        std::fs::write(dir.join("inbox"), "follow-up\n").unwrap();
        run_turns_in(&dir, &workdir, &report, &bin, AgentKind::Claude).unwrap();
        let stream = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap();
        // The fake echoes each argv element as `prompt_seen=<arg>`: the
        // second turn carries exactly one --resume flag with the recorded
        // session id.
        assert_eq!(
            stream.matches("prompt_seen=--resume").count(),
            1,
            "second turn must resume: {stream}"
        );
        assert!(stream.contains("prompt_seen=sess-9"), "{stream}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_claude_is_a_failed_turn_with_dead_state() {
        let root = temp("noclaude");
        let dir = root.join("ch");
        let workdir = root.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&workdir).unwrap();
        let (report, _events) = recorder();
        std::fs::write(dir.join("turn.md"), "go\n").unwrap();
        let ghost = workdir.join("no-such-claude-binary");
        let err = run_turns_in(&dir, &workdir, &report, &ghost, AgentKind::Claude)
            .unwrap_err()
            .to_string();
        assert!(err.contains("turn failed"), "{err}");
        let st = state_read(&dir).unwrap();
        assert_eq!(st.phase, "exited");
        assert_eq!(st.exit_code, Some(-1));
        assert!(st.result.is_none(), "no result facts without a turn");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn attach_without_a_channel_is_an_honest_no() {
        let home = temp("attach-home");
        let err = attach_under(&home, "ghost-seat", 10, false, &|| true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("NO-STREAM"), "{err}");
        // With a transcript present the tail face reads it back.
        let ch = channel_dir_under(&home, "attached-seat");
        std::fs::create_dir_all(&ch).unwrap();
        std::fs::write(ch.join("transcript.txt"), "l1\nl2\nl3\n").unwrap();
        let out = attach_under(&home, "attached-seat", 2, false, &|| true).unwrap();
        assert_eq!(out, "l2\nl3\n");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn tail_file_keeps_the_last_lines_only() {
        let root = temp("tail");
        let path = root.join("transcript.txt");
        std::fs::write(&path, "l1\nl2\nl3\nl4\nl5\n").unwrap();
        assert_eq!(tail_file(&path, 2), "l4\nl5\n");
        assert_eq!(tail_file(&path, 10), "l1\nl2\nl3\nl4\nl5\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
