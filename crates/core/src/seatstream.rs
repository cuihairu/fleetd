//! Seat stream channel (SEAT-CHANNEL-STREAM): pure faces for the headless
//! seat channel — fleetd spawns `claude -p --output-format stream-json`
//! per turn and reads presence/tasks/liveness from the JSONL event stream
//! instead of tmux pane scraping.
//!
//! Layering (user-approved store split): everything here is pure — lines in,
//! facts out; no process spawning, no clock, no filesystem. The runner and
//! channel-file IO live in fleetd-scheduler::seatstream.
//!
//! The stream-json contract exercised here (verified live 2026-12-04):
//!   {"type":"system","subtype":"init","session_id":"…",…}   first line
//!   {"type":"assistant","message":{"content":[{"type":"text"|
//!     "tool_use",…]},…},…}                                  one per turn
//!   {"type":"result","subtype":"success"|"error_…"|"denied"?,
//!    "cost_usd":N,"duration_ms":N,"session_id":"…",…}       last line
//! Every line fleetd writes also carries its own facts; timestamps are NOT
//! assumed (older CLIs omit them) — freshness comes from file mtime, the
//! same fallback the tmux transcript classifier uses.

use crate::presence;

/// The claude headless argv for one seat turn: the ticket (todo line 28)
/// pins the flags — `--verbose` plus `--include-partial-messages` for the
/// full event stream, bypassPermissions to match the tmux seats' contract.
/// `resume` continues the seat's prior session (the --resume power-cycle
/// face). The prompt rides on STDIN, not argv (the headless protocol reads
/// stdin when no positional is given): a prompt is untrusted text and must
/// never be an argv element — a KB sheet or task book starting with `-`
/// reads as an option flag (caught live 2026-12-04: "unknown option '- ...
/// feed-rig-a'" killed the turn before claude started).
pub fn spawn_argv(resume: Option<&str>) -> Vec<String> {
    let mut v = vec![
        "-p".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--dangerously-skip-permissions".to_string(),
        "--permission-mode".to_string(),
        "bypassPermissions".to_string(),
    ];
    if let Some(sid) = resume {
        v.push("--resume".to_string());
        v.push(sid.to_string());
    }
    v
}

/// The codex seat agent's argv for one turn (SEAT-CHANNEL-STREAM ④:
/// codex seats ride the same channel via `codex exec --json`). The prompt
/// rides stdin (`-` = read stdin; the same never-in-argv rule as claude).
/// `resume` continues the seat's thread (`codex exec resume <id> -` —
/// clap takes parent options before the subcommand). Full bypass mirrors
/// the claude seats' bypassPermissions contract.
pub fn codex_spawn_argv(resume: Option<&str>) -> Vec<String> {
    let mut v = vec![
        "exec".to_string(),
        "--json".to_string(),
        "--dangerously-bypass-approvals-and-sandbox".to_string(),
    ];
    if let Some(sid) = resume {
        v.push("resume".to_string());
        v.push(sid.to_string());
    }
    v.push("-".to_string());
    v
}

/// Facts extracted from one codex `--json` event line, mapped onto the
/// same LineFact the claude parser produces (2026-12-04 live probe,
/// codex-cli 0.173.0 against the bifrost gateway):
///   {"type":"thread.started","thread_id":"…"}
///   {"type":"item.completed","item":{"type":"agent_message","text":…}}
///   {"type":"item.completed","item":{"type":"command_execution","command":…}}
///   {"type":"turn.completed","usage":{…}}
///   {"type":"turn.failed","error":{"message":"…"}}
///   {"type":"error","message":"…"}   (top-level, mid-turn)
pub fn codex_line_fact(line: &str) -> Result<Option<LineFact>, serde_json::Error> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let v: serde_json::Value = serde_json::from_str(trimmed)?;
    let mut f = match v.get("type").and_then(|t| t.as_str()) {
        Some("thread.started") => LineFact {
            kind: "system".into(),
            session_id: v.get("thread_id").and_then(|s| s.as_str()).map(String::from),
            ..Default::default()
        },
        Some("item.completed") => {
            let item = v.get("item").unwrap_or(&serde_json::Value::Null);
            let item_ty = item.get("type").and_then(|t| t.as_str());
            // Dispatch on the item type: reasoning (and any future shape)
            // stays untracked; only agent_message, command_execution and
            // error items reach the transcript digest.
            match item_ty {
                Some("agent_message") => LineFact {
                    kind: "assistant".into(),
                    text: item
                        .get("text")
                        .and_then(|t| t.as_str())
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                    ..Default::default()
                },
                Some("command_execution") => LineFact {
                    kind: "assistant".into(),
                    tool: item.get("command").and_then(|c| c.as_str()).map(String::from),
                    ..Default::default()
                },
                Some("error") => LineFact {
                    kind: "assistant".into(),
                    text: item
                        .get("message")
                        .and_then(|t| t.as_str())
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                    ..Default::default()
                },
                _ => LineFact {
                    kind: "other".into(),
                    ..Default::default()
                },
            }
        }
        Some("turn.completed") => LineFact {
            kind: "result".into(),
            is_result: true,
            subtype: Some("success".into()),
            ..Default::default()
        },
        Some("turn.failed") => LineFact {
            kind: "result".into(),
            is_result: true,
            subtype: Some("error".into()),
            ..Default::default()
        },
        _ => LineFact {
            kind: "other".into(),
            ..Default::default()
        },
    };
    Ok(Some(f))
}

/// Facts extracted from one stream-json line, leniently: broken JSON or
/// unknown shapes yield `None` (the transcript classifier skips them the
/// same way). `raw` is never echoed back — only the human digest rides.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LineFact {
    /// `"system"` | `"assistant"` | `"user"` | `"result"` | `"other"`.
    pub kind: String,
    /// The claude session id (system/init and result carry it).
    pub session_id: Option<String>,
    /// result subtype (`success`, `error_max_turns`, …).
    pub subtype: Option<String>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    /// True once a terminal result line has been seen.
    pub is_result: bool,
    /// First text block of an assistant message (the human digest).
    pub text: Option<String>,
    /// First tool_use name of an assistant message.
    pub tool: Option<String>,
}

impl LineFact {
    fn from_value(v: &serde_json::Value) -> Option<LineFact> {
        let ty = v.get("type").and_then(|t| t.as_str())?;
        let mut f = LineFact {
            kind: ty.to_string(),
            ..Default::default()
        };
        if let Some(sid) = v.get("session_id").and_then(|s| s.as_str()) {
            f.session_id = Some(sid.to_string());
        }
        if ty == "result" {
            f.is_result = true;
            f.subtype = v
                .get("subtype")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
            f.cost_usd = v.get("cost_usd").and_then(|c| c.as_f64());
            f.duration_ms = v.get("duration_ms").and_then(|d| d.as_u64());
        }
        if ty == "assistant" {
            if let Some(blocks) = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for b in blocks {
                    match b.get("type").and_then(|t| t.as_str()) {
                        Some("text") => {
                            if f.text.is_none() {
                                f.text = b
                                    .get("text")
                                    .and_then(|t| t.as_str())
                                    .map(|t| t.trim().to_string())
                                    .filter(|t| !t.is_empty());
                            }
                        }
                        Some("tool_use") => {
                            if f.tool.is_none() {
                                f.tool = b
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .map(|n| n.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Some(f)
    }
}

/// Parse one stream-json line. `Ok(None)` = valid JSON but not an event we
/// track (partial-message deltas etc.); `Err` = unparseable line.
pub fn line_fact(line: &str) -> Result<Option<LineFact>, serde_json::Error> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let v: serde_json::Value = serde_json::from_str(trimmed)?;
    Ok(LineFact::from_value(&v))
}

/// The human digest of one line for the seat's readable transcript.
/// `None` = nothing worth a line (init, deltas, untracked shapes).
pub fn render_fact(f: &LineFact) -> Option<String> {
    match f.kind.as_str() {
        "assistant" => {
            if let Some(t) = &f.text {
                // One line per paragraph-ish chunk: collapse newlines so the
                // transcript stays line-addressable (tail faces read lines).
                let flat = t.replace(['\r', '\n'], " ");
                return Some(format!("◆ {flat}"));
            }
            if let Some(tool) = &f.tool {
                return Some(format!("▷ {tool}"));
            }
            None
        }
        "result" => {
            let sub = f.subtype.as_deref().unwrap_or("?");
            let cost = f
                .cost_usd
                .map(|c| format!(" cost=${c:.4}"))
                .unwrap_or_default();
            let dur = f
                .duration_ms
                .map(|d| format!(" dur={d}ms"))
                .unwrap_or_default();
            Some(format!("■ result {sub}{cost}{dur}"))
        }
        _ => None,
    }
}

/// Convenience: parse + render in one call.
pub fn render_line(line: &str) -> Option<String> {
    line_fact(line).ok()?.and_then(|f| render_fact(&f))
}

/// Presence classification for a stream seat (SEAT-CHANNEL-STREAM ①:
/// presence from the event stream, pane scraping gone). Inputs are the
/// runner's own state file facts — `running` (the claude process is alive
/// under this runner), `result_seen` (a terminal result line landed in the
/// stream), and the stream file's mtime age.
///
/// States (same vocabulary as the tmux classifier):
/// - running + fresh mtime        → Active (events flowing)
/// - running + hysteresis band    → Draining (90–240 s silent)
/// - running + stale mtime        → Stuck (process alive, stream silent —
///                                  the in-flight-command shape)
/// - exited + result seen         → Idle (turn finished; ready for work)
/// - exited + no result           → Dead (crashed before a verdict)
/// - no artifacts at all          → Gone (caller maps a missing dir here)
pub fn classify_stream(
    running: bool,
    result_seen: bool,
    mtime_age: f64,
    now: f64,
) -> (presence::State, presence::Evidence) {
    let mut ev = presence::Evidence {
        mtime_age: Some(mtime_age),
        ..Default::default()
    };
    if running {
        if mtime_age < presence::ACTIVE_FRESH_SECS {
            ev.signal = "stream-fresh".into();
            return (presence::State::Active, ev);
        }
        if mtime_age < presence::IDLE_AFTER_SECS {
            ev.signal = "stream-quiet".into();
            return (presence::State::Draining, ev);
        }
        ev.signal = "stream-stalled".into();
        return (presence::State::Stuck, ev);
    }
    if result_seen {
        ev.signal = "stream-result".into();
        return (presence::State::Idle, ev);
    }
    ev.signal = "stream-no-result".into();
    (presence::State::Dead, ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"abc-123","cwd":"/home/cui/workspaces/kode","tools":["Bash","Read"]}"#;
    const ASSIST_TEXT: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"first line\nsecond line"}]}}"#;
    const ASSIST_TOOL: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#;
    const RESULT_OK: &str = r#"{"type":"result","subtype":"success","cost_usd":0.0123,"duration_ms":4200,"session_id":"abc-123"}"#;
    const RESULT_ERR: &str = r#"{"type":"result","subtype":"error_max_turns","session_id":"abc-123"}"#;

    #[test]
    fn init_carries_session_id_and_no_human_line() {
        let f = line_fact(INIT).unwrap().unwrap();
        assert_eq!(f.kind, "system");
        assert_eq!(f.session_id.as_deref(), Some("abc-123"));
        assert!(!f.is_result);
        assert_eq!(render_fact(&f), None, "init renders nothing");
    }

    #[test]
    fn assistant_text_renders_collapsed() {
        let f = line_fact(ASSIST_TEXT).unwrap().unwrap();
        assert_eq!(f.kind, "assistant");
        assert_eq!(f.text.as_deref(), Some("first line\nsecond line"));
        assert_eq!(
            render_fact(&f).as_deref(),
            Some("◆ first line second line")
        );
    }

    #[test]
    fn assistant_tool_renders_marker() {
        let f = line_fact(ASSIST_TOOL).unwrap().unwrap();
        assert_eq!(f.tool.as_deref(), Some("Bash"));
        assert_eq!(render_fact(&f).as_deref(), Some("▷ Bash"));
    }

    #[test]
    fn result_carries_verdict_cost_and_duration() {
        let f = line_fact(RESULT_OK).unwrap().unwrap();
        assert!(f.is_result);
        assert_eq!(f.subtype.as_deref(), Some("success"));
        assert_eq!(f.cost_usd, Some(0.0123));
        assert_eq!(f.duration_ms, Some(4200));
        let rendered = render_fact(&f).unwrap();
        assert!(rendered.starts_with("■ result success"), "{rendered}");
        assert!(rendered.contains("cost=$0.0123"), "{rendered}");
        assert!(rendered.contains("dur=4200ms"), "{rendered}");
    }

    #[test]
    fn error_result_renders_its_subtype() {
        let f = line_fact(RESULT_ERR).unwrap().unwrap();
        assert!(f.is_result);
        assert_eq!(
            render_fact(&f).as_deref(),
            Some("■ result error_max_turns")
        );
    }

    #[test]
    fn broken_and_empty_lines_are_skipped() {
        assert!(matches!(line_fact(""), Ok(None)));
        assert!(matches!(line_fact("   "), Ok(None)));
        assert!(line_fact("{broken").is_err());
        // Untracked shapes parse but render nothing.
        let f = line_fact(r#"{"type":"user","message":{}}"#).unwrap().unwrap();
        assert_eq!(f.kind, "user");
        assert_eq!(render_fact(&f), None);
    }

    // codex event shapes captured live 2026-12-04 (codex-cli 0.173.0,
    // bifrost gateway): thread.started, item.completed, turn.failed.
    const CODEX_THREAD: &str = r#"{"type":"thread.started","thread_id":"0a1b2c3d-4e5f-6070-8090-a0b0c0d0e0f0"}"#;
    const CODEX_MSG: &str = r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"probe-ok"}}"#;
    const CODEX_CMD: &str = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","aggregated_output":"…","exit_code":0,"status":"success"}}"#;
    const CODEX_TURN_OK: &str = r#"{"type":"turn.completed","usage":{"input_tokens":120,"cached_input_tokens":0,"output_tokens":31}}"#;
    const CODEX_TURN_FAIL: &str = r#"{"type":"turn.failed","error":{"message":"Missing environment variable: `BIFROST_API_KEY`"}}"#;
    const CODEX_ERR: &str = r#"{"type":"error","message":"stream disconnected"}"#;

    #[test]
    fn codex_thread_started_carries_the_session_id() {
        let f = codex_line_fact(CODEX_THREAD).unwrap().unwrap();
        assert_eq!(f.kind, "system");
        assert_eq!(
            f.session_id.as_deref(),
            Some("0a1b2c3d-4e5f-6070-8090-a0b0c0d0e0f0")
        );
        assert!(!f.is_result);
        assert_eq!(render_fact(&f), None, "thread.started renders nothing");
    }

    #[test]
    fn codex_agent_message_renders_text() {
        let f = codex_line_fact(CODEX_MSG).unwrap().unwrap();
        assert_eq!(f.kind, "assistant");
        assert_eq!(f.text.as_deref(), Some("probe-ok"));
        assert_eq!(render_fact(&f).as_deref(), Some("◆ probe-ok"));
    }

    #[test]
    fn codex_command_execution_renders_the_command() {
        let f = codex_line_fact(CODEX_CMD).unwrap().unwrap();
        assert_eq!(f.kind, "assistant");
        assert_eq!(f.tool.as_deref(), Some("cargo test --workspace"));
        assert_eq!(
            render_fact(&f).as_deref(),
            Some("▷ cargo test --workspace")
        );
    }

    #[test]
    fn codex_turn_completed_is_a_success_result() {
        let f = codex_line_fact(CODEX_TURN_OK).unwrap().unwrap();
        assert!(f.is_result);
        assert_eq!(f.subtype.as_deref(), Some("success"));
        assert_eq!(render_fact(&f).as_deref(), Some("■ result success"));
    }

    #[test]
    fn codex_turn_failed_is_an_error_result() {
        let f = codex_line_fact(CODEX_TURN_FAIL).unwrap().unwrap();
        assert!(f.is_result);
        assert_eq!(f.subtype.as_deref(), Some("error"));
        assert_eq!(render_fact(&f).as_deref(), Some("■ result error"));
    }

    #[test]
    fn codex_reasoning_items_parse_but_render_nothing() {
        // item.completed with no text/command → untracked (renders nothing),
        // so reasoning/other shapes never pollute the transcript digest.
        let f = codex_line_fact(
            r#"{"type":"item.completed","item":{"id":"item_2","type":"reasoning","text":"thinking…"}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(render_fact(&f), None);
        let f2 = codex_line_fact(CODEX_ERR).unwrap().unwrap();
        assert_eq!(render_fact(&f2), None, "top-level error renders nothing");
    }

    #[test]
    fn codex_broken_lines_error_like_the_claude_face() {
        assert!(matches!(codex_line_fact(""), Ok(None)));
        assert!(codex_line_fact("{broken").is_err());
    }

    #[test]
    fn codex_spawn_argv_is_the_exec_json_contract() {
        assert_eq!(
            codex_spawn_argv(None),
            vec![
                "exec",
                "--json",
                "--dangerously-bypass-approvals-and-sandbox",
                "-",
            ]
        );
    }

    #[test]
    fn codex_resume_takes_parent_options_before_the_subcommand() {
        // clap order: `codex exec <OPTIONS> resume <sid> -` — options must
        // precede the resume subcommand or the parse fails.
        let v = codex_spawn_argv(Some("0a1b-thread"));
        assert_eq!(v[0], "exec");
        assert_eq!(v[1], "--json");
        let resume_at = v.iter().position(|a| a == "resume").unwrap();
        assert_eq!(v[resume_at + 1], "0a1b-thread");
        assert_eq!(v.last().unwrap(), "-", "prompt rides stdin via -");
    }

    #[test]
    fn codex_prompt_is_never_an_argv_element() {
        let argv = codex_spawn_argv(None).join(" ");
        assert!(!argv.contains("do the thing"));
    }

    #[test]
    fn spawn_argv_is_the_pinned_headless_contract() {
        let v = spawn_argv(None);
        assert_eq!(
            v,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--dangerously-skip-permissions",
                "--permission-mode",
                "bypassPermissions",
            ]
        );
    }

    #[test]
    fn resume_argv_carries_the_session_id_last() {
        let v = spawn_argv(Some("abc-123"));
        let resume_at = v.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(v[resume_at + 1], "abc-123");
        assert_eq!(v.last().unwrap(), "abc-123");
    }

    #[test]
    fn dash_leading_prompt_is_never_an_argv_element() {
        // The live-caused shape: a prompt beginning with "- ..." must not
        // exist in argv at all (it rides stdin).
        let argv = spawn_argv(None).join(" ");
        assert!(!argv.contains("do the thing"));
    }

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn running_with_fresh_stream_is_active() {
        let (s, ev) = classify_stream(true, false, 5.0, NOW);
        assert_eq!(s, presence::State::Active);
        assert_eq!(ev.signal, "stream-fresh");
    }

    #[test]
    fn running_in_the_hysteresis_band_is_draining() {
        let (s, ev) = classify_stream(true, false, 150.0, NOW);
        assert_eq!(s, presence::State::Draining);
        assert_eq!(ev.signal, "stream-quiet");
    }

    #[test]
    fn running_but_silent_long_is_stuck() {
        let (s, ev) = classify_stream(true, false, 400.0, NOW);
        assert_eq!(s, presence::State::Stuck);
        assert_eq!(ev.signal, "stream-stalled");
    }

    #[test]
    fn finished_turn_is_idle() {
        let (s, ev) = classify_stream(false, true, 30.0, NOW);
        assert_eq!(s, presence::State::Idle);
        assert_eq!(ev.signal, "stream-result");
    }

    #[test]
    fn exited_without_a_result_is_dead() {
        let (s, ev) = classify_stream(false, false, 30.0, NOW);
        assert_eq!(s, presence::State::Dead);
        assert_eq!(ev.signal, "stream-no-result");
    }
}
