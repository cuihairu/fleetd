//! dispatch_io: the IO half of dispatching (user-approved layering).
//! fleetd_core::dispatcher keeps the pure decision functions; this module owns the
//! side effects — agent delivery, ledger writes, cooldown queries.

use fleetd_core::agent::{self, agent_for};
use fleetd_core::dispatcher::{decide, execute, gates_pass, task_text, Decision};
use fleetd_core::verdict::Verdict;

/// Full dispatch cycle: gates → decision → agent delivery → ledger record.
/// This is the only function that can actually send a task to a seat.
pub fn run(
    seat: &str,
    host: &str,
    agent_spec: &str,
    verdict: Verdict,
    open: i64,
    blocked: i64,
    dirty: i64,
    queued_tag: Option<String>,
    auto: bool,
) -> Result<String, String> {
    let kind = agent_for(agent_spec);
    let agent = fleetd_core::agent::registry(kind);

    // 0) executor routing (FLEETD-EXECUTOR-001): the seat's registered
    // environment decides the delivery path — before any tmux probe, so a
    // container/vm/native seat never gets tmux IO aimed at it.
    let executor = crate::ledger::open()
        .and_then(|c| crate::ledger::executor_of(&c, seat))
        .unwrap_or_else(|_| {
            fleetd_core::executor::Executor::default()
                .as_str()
                .to_string()
        });
    route_executor(&executor)?;

    // 1) safety flags — ~/.fleetd/noauto-nudge/ first, the legacy ~/.hermes
    // directory second (the hermes-side scripts still create the flag there)
    let global_flag = fleetd_core::paths::noauto_flag_set("ALL");
    let seat_flag = fleetd_core::paths::noauto_flag_set(seat);

    // 2) live busy check (never stack on a working seat)
    let pane = fleetd_core::agent::tmux_run(host, &["capture-pane", "-p", "-t", seat])
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let agent_busy = matches!(agent.classify(&pane), fleetd_core::agent::Busy::Working);

    // 3) cooldown: refuse if this seat was dispatched < 90s ago
    let cooldown_ok = cooldown_ok(seat, 90);

    gates_pass(global_flag, seat_flag, agent_busy, cooldown_ok)?;

    let decision = decide(
        verdict, open, blocked, queued_tag, dirty, auto, true, agent_busy,
    );
    if let Decision::Noop { reason } = &decision {
        return Ok(format!("noop: {reason}"));
    }

    let outcome = execute(&decision, seat, host, agent_spec)?;

    // record the new dispatch so the next event has a fresh baseline
    if let Ok(c) = crate::ledger::open() {
        let head = fleetd_core::agent::tmux_run(
            host,
            &["display-message", "-p", "-t", seat, "#{session_name}"],
        )
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
        let _ = head; // seat liveness only; baseline comes from git
        let tag = match &decision {
            Decision::DispatchQueued { tag } => tag.clone(),
            Decision::NudgeTodo { .. } => "auto-todo".to_string(),
            Decision::Resume { .. } => "auto-resume".to_string(),
            Decision::Noop { .. } => "auto-noop".to_string(),
        };
        let _ = crate::ledger::record_dispatch(&c, seat, &tag, None);
    }
    Ok(outcome)
}

/// Executor routing (FLEETD-EXECUTOR-001): which delivery path a seat's
/// dispatch may take, by its registered environment. tmux is implemented
/// (the agent::tmux_run face); container / native / vm are registered facts
/// with an explicit placeholder — the container pilot ticket fills them in.
/// The routing structure stands either way: callers branch on this verdict,
/// not on tmux assumptions.
pub fn route_executor(executor: &str) -> Result<(), String> {
    match fleetd_core::executor::Executor::from_str(executor) {
        Some(fleetd_core::executor::Executor::Tmux) => Ok(()),
        Some(fleetd_core::executor::Executor::Stream) => Err(format!(
            "executor 'stream' has no pane for this IO face (SEAT-CHANNEL-STREAM): continuation feeds run event-driven through the seat channel; manual dispatch is `fleetd seat fire {executor}`"
        )),
        Some(other) => Err(format!(
            "executor '{}' not implemented yet (seat environment registered as {}; delivery lands with the container pilot)",
            other.as_str(),
            other.as_str()
        )),
        None => Err(format!("unknown executor: {executor}")),
    }
}

/// Cooldown check: true when no dispatch for this seat in the last `secs`.
fn cooldown_ok(seat: &str, secs: i64) -> bool {
    let Ok(c) = crate::ledger::open() else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let last: Option<i64> = c
        .query_row(
            "SELECT MAX(fired_at) FROM dispatches WHERE seat=?1",
            rusqlite::params![seat],
            |r| r.get(0),
        )
        .unwrap_or(None);
    match last {
        Some(ts) => now - ts >= secs,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::route_executor;

    #[test]
    fn tmux_routes_through() {
        assert_eq!(route_executor("tmux"), Ok(()));
    }

    #[test]
    fn unimplemented_environments_fail_with_explicit_error() {
        for ex in ["container", "native", "vm"] {
            let err = route_executor(ex).unwrap_err();
            assert!(
                err.contains("not implemented yet"),
                "{ex} must say so plainly, got: {err}"
            );
            assert!(err.contains(ex), "{ex} named in the error, got: {err}");
        }
    }

    /// SEAT-CHANNEL-STREAM: the stream channel exists (bootstrap, fire,
    /// presence, event-driven feed) but this IO face still has no stream
    /// delivery — the refusal names the honest state instead of falling
    /// into tmux IO aimed at a seat that has no pane.
    #[test]
    fn stream_executor_refuses_the_auto_nudge_face_with_direction() {
        let err = route_executor("stream").unwrap_err();
        assert!(err.contains("stream"), "{err}");
        assert!(err.contains("seat fire"), "{err}");
    }

    #[test]
    fn unknown_executor_names_are_rejected() {
        assert!(route_executor("docker").is_err());
        assert!(route_executor("").is_err());
    }
}
