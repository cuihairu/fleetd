// Headless dispatch: spawn one non-interactive agent process per task on the
// target host, persist its JSONL event stream, and derive delivery + final
// outcome from protocol events instead of screen scraping.
//
// Design (2026-11-27, user-approved direction): tmux is demoted to a debug
// surface. Unattended dispatch = one headless process per task. The event
// file on disk is the single source of truth. Scope (user ruling): claude /
// codex / opencode — the three CLIs actually in use; pi and others are out
// of scope until needed.
//
// Sessions outlive the launching SSH connection: the remote side uses
// setsid + nohup so the process survives disconnects, and `fleetd watch`
// tails the file afterwards from any machine.

use anyhow::{bail, Context, Result};
use fleetd_core::launch;
use std::path::Path;
use std::process::Command;

/// Where run artifacts live on the target host.
pub const RUN_DIR: &str = "/tmp/fleetd-runs";

/// Per-agent headless contract: how to spawn, which stream lines mean
/// "started" and "finished". Verified against the real CLIs on 2026-11-27:
///   claude:   --bg (attachable via `claude attach <id>`); the session id
///             is printed into session-id; state via `claude agents --json`
///   codex:    exec --json; init = "thread.started"; failure = "turn.failed";
///             success has no explicit event — inferred by quiescence
///   opencode: run --format json; init = "step_start"; no done event —
///             success inferred by quiescence (file stops growing)
pub struct HeadlessSpec {
    pub kind: &'static str,
    /// argv between the program and the task text; `{pm}` = permission mode.
    pub args: &'static [&'static str],
    /// File in the run dir that receives the agent's stdout.
    pub out_file: &'static str,
    /// Stream marker proving the agent accepted the task (delivery ack);
    /// empty = the stdout artifact appearing is the ack.
    pub start_marker: &'static str,
    /// Stream marker for a definite failure (empty = none).
    pub fail_marker: &'static str,
    /// Stream marker for a definite success (empty = infer from quiescence).
    pub ok_marker: &'static str,
}

pub const SPECS: &[HeadlessSpec] = &[
    HeadlessSpec {
        kind: "claude",
        args: &["--bg", "--permission-mode", "{pm}"],
        out_file: "session-id",
        start_marker: "",
        fail_marker: "",
        ok_marker: "",
    },
    HeadlessSpec {
        kind: "codex",
        args: &["exec", "--json"],
        out_file: "stream.jsonl",
        start_marker: "\"thread.started\"",
        fail_marker: "\"turn.failed\"",
        ok_marker: "",
    },
    HeadlessSpec {
        kind: "opencode",
        args: &["run", "--format", "json"],
        out_file: "stream.jsonl",
        start_marker: "\"step_start\"",
        fail_marker: "",
        ok_marker: "",
    },
];

pub fn spec_for(kind: &str) -> Option<&'static HeadlessSpec> {
    SPECS.iter().find(|s| s.kind == kind)
}

/// Escape a string for safe inclusion inside a single-quoted shell argument.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The agent's argv: the spec's args with `{pm}` filled in, then the task
/// text as ONE argument.
pub fn argv(spec: &HeadlessSpec, permission_mode: &str, text: &str) -> Vec<String> {
    spec.args
        .iter()
        .map(|a| a.replace("{pm}", permission_mode))
        .chain([text.to_string()])
        .collect()
}

/// Where a run's files live on its host.
pub fn run_dir(run_id: &str) -> String {
    format!("{RUN_DIR}/{run_id}")
}

/// Build the remote command line that launches one headless run.
///
/// Layout on the host:
///   <run_dir>/<run_id>/stream.jsonl   event stream (source of truth)
///   <run_dir>/<run_id>/task.md        the task text as sent
///   <run_dir>/<run_id>/stderr.log     agent stderr
///
/// The agent is located in the FOREGROUND of the remote shell (PATH, then
/// ~/.local/bin) before anything is backgrounded: a missing binary comes
/// back as the ssh exit status (127), not as a line in a log nobody reads.
/// setsid + nohup detach the run from the SSH session; the whole redirect
/// goes to background as one job. Terminal state comes from the event
/// stream (see poll_state), not from a process exit code — the spawner
/// returns immediately.
pub fn remote_launch_cmd(
    kind: &str,
    run_id: &str,
    task_file: &str,
    permission_mode: &str,
) -> String {
    let spec = spec_for(kind).unwrap_or_else(|| &SPECS[0]);
    launch_cmd(spec, run_id, task_file, permission_mode)
}

/// `remote_launch_cmd` for one spec: the program is `spec.kind`.
fn launch_cmd(spec: &HeadlessSpec, run_id: &str, task_file: &str, permission_mode: &str) -> String {
    let kind = spec.kind;
    let dir = run_dir(run_id);
    let mut words: Vec<String> = spec
        .args
        .iter()
        .map(|a| match *a {
            "{pm}" => sh_quote(permission_mode),
            other => other.to_string(),
        })
        .collect();
    words.push(format!("\"$(cat '{dir}/task.md')\""));
    format!(
        "mkdir -p '{dir}' && cp {tf} '{dir}/task.md' && {{ bin=$(command -v {kind} || echo \"$HOME/.local/bin/{kind}\"); \
         [ -x \"$bin\" ] || {{ echo '{kind} not found on PATH or in ~/.local/bin' >&2; exit 127; }}; \
         setsid nohup \"$bin\" {args} > '{dir}/{out}' 2> '{dir}/stderr.log' & }} && echo done",
        dir = dir,
        tf = sh_quote(task_file),
        kind = kind,
        args = words.join(" "),
        out = spec.out_file,
    )
}

/// Spawn the headless run on `host` (locally when host == "local", else over
/// SSH). A run that cannot start is an Err BEFORE the caller writes a ledger
/// row (DISPATCH-SPAWN-002): locally the binary is located and started by
/// this process (`core::launch`, no shell) and held for a grace window, so
/// a missing agent or one that dies at once is an error carrying stderr;
/// remotely the lookup runs in the foreground of the ssh command.
pub fn launch(
    host: &str,
    kind: &str,
    run_id: &str,
    task_file: &str,
    permission_mode: &str,
) -> Result<()> {
    let spec = spec_for(kind).with_context(|| format!("unknown agent kind {kind}"))?;
    if host == "local" {
        // Located before anything is created: a run that cannot start
        // leaves no half-built run dir behind.
        let binary = launch::locate(spec.kind)
            .with_context(|| format!("{kind} not found on PATH or in ~/.local/bin"))?;
        return launch_local(spec, run_id, task_file, permission_mode, &binary);
    }
    let cmd = remote_launch_cmd(kind, run_id, task_file, permission_mode);
    let out = Command::new("ssh")
        .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
        .arg(&cmd)
        .output()
        .with_context(|| format!("ssh launch on {host}"))?;
    let status = out.status;
    if !status.success() {
        bail!(
            "remote launch on {host} failed ({status}; {kind} must be on the host's PATH or in ~/.local/bin): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// The local half of `launch` with the binary already located: run dir,
/// task copy, then `core::launch` holding the agent for its grace window.
fn launch_local(
    spec: &HeadlessSpec,
    run_id: &str,
    task_file: &str,
    permission_mode: &str,
    binary: &Path,
) -> Result<()> {
    let dir = run_dir(run_id);
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {dir}"))?;
    std::fs::copy(task_file, format!("{dir}/task.md"))
        .with_context(|| format!("copy task {task_file}"))?;
    let text = launch::task_text(Path::new(task_file))?;
    launch::start_split(
        &binary.display().to_string(),
        &argv(spec, permission_mode, &text),
        Path::new(&dir),
        &Path::new(&dir).join(spec.out_file),
        &Path::new(&dir).join("stderr.log"),
        launch::DEFAULT_GRACE,
    )
    .with_context(|| format!("local launch of {} run {run_id}", spec.kind))?;
    Ok(())
}

/// Read the head of a file on the host (local or over SSH).
fn file_head(host: &str, path: &str, bytes: usize) -> String {
    let out = if host == "local" {
        Command::new("head")
            .args(["-c", &bytes.to_string(), path])
            .output()
    } else {
        Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
            .arg(format!("head -c {bytes} {} 2>/dev/null", sh_quote(path)))
            .output()
    };
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(_) => String::new(),
    }
}

/// Read the run's stream file head (local or over SSH).
fn stream_head(host: &str, run_id: &str, bytes: usize) -> String {
    file_head(host, &format!("{}/{run_id}/stream.jsonl", RUN_DIR), bytes)
}

/// Delivery ack: the agent's start marker appeared in the stream — or, for
/// an agent whose stdout is its artifact (claude --bg prints the session
/// id), that artifact is no longer empty. An empty marker used to match
/// the empty stream of a run that never wrote one.
pub fn confirm_start(host: &str, kind: &str, run_id: &str) -> bool {
    let Some(spec) = spec_for(kind) else {
        return false;
    };
    if spec.start_marker.is_empty() {
        return !file_head(
            host,
            &format!("{}/{run_id}/{}", RUN_DIR, spec.out_file),
            4096,
        )
        .trim()
        .is_empty();
    }
    stream_head(host, run_id, 65536).contains(spec.start_marker)
}

/// Terminal state of a run, read from the event stream. Agents with an
/// explicit success marker (claude) report exact success/error; codex
/// reports error on turn.failed; agents without explicit markers
/// (opencode, codex success) infer completion from a quiescence window.
pub enum RunState {
    /// start marker present, no terminal event yet — still running.
    Working,
    /// Terminal state: "success" | "error" | "done"(quiescence-inferred).
    Finished(String),
    /// No stream content yet — launch may have failed before creating it.
    NotStarted,
}

pub fn poll_state(host: &str, kind: &str, run_id: &str) -> RunState {
    poll_state_quiet(host, kind, run_id, 3)
}

/// `quiet_secs` = quiescence window for agents without an explicit done
/// event (0 = skip the wait; tests and fast callers pass 0).
pub fn poll_state_quiet(host: &str, kind: &str, run_id: &str, quiet_secs: u64) -> RunState {
    let spec = match spec_for(kind) {
        Some(s) => s,
        None => return RunState::NotStarted,
    };
    let text = stream_head(host, run_id, 1_048_576);
    if text.is_empty() {
        return RunState::NotStarted;
    }
    let mut saw_start = false;
    for line in text.lines() {
        if line.contains(spec.start_marker) {
            saw_start = true;
        }
        if !spec.fail_marker.is_empty() && line.contains(spec.fail_marker) {
            return RunState::Finished("error".into());
        }
        if !spec.ok_marker.is_empty() && line.contains(spec.ok_marker) {
            let sub = if line.contains("\"subtype\":\"success\"") {
                "success"
            } else {
                "error"
            };
            return RunState::Finished(sub.into());
        }
    }
    if !saw_start {
        return RunState::NotStarted;
    }
    // No explicit ok marker (codex success / opencode): completion is
    // inferred from quiescence — file size unchanged across a short window.
    if spec.ok_marker.is_empty() {
        let size_now = stream_head(host, run_id, usize::MAX).len();
        if quiet_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(quiet_secs));
        }
        let size_after = stream_head(host, run_id, usize::MAX).len();
        if size_now == size_after && size_now > 0 {
            return RunState::Finished("done".into());
        }
    }
    RunState::Working
}

/// Fetch the last N lines of the event stream (the `fleetd watch` face).
pub fn tail(host: &str, run_id: &str, n: usize) -> String {
    let path = format!("{RUN_DIR}/{run_id}/stream.jsonl");
    let out = if host == "local" {
        Command::new("tail")
            .args(["-n", &n.to_string(), &path])
            .output()
    } else {
        Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
            .arg(format!("tail -n {} {} 2>/dev/null", n, sh_quote(&path)))
            .output()
    };
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(e) => format!("watch failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_cover_three_agents() {
        assert!(spec_for("claude").is_some());
        assert!(spec_for("codex").is_some());
        assert!(spec_for("opencode").is_some());
        assert!(spec_for("pi").is_none()); // out of scope by user ruling
    }

    #[test]
    fn claude_cmd_quotes_task_file() {
        let cmd = remote_launch_cmd("claude", "r1", "/tmp/my task.md", "acceptEdits");
        assert!(cmd.contains("'/tmp/my task.md'"));
        assert!(cmd.contains("--permission-mode 'acceptEdits'"));
        // --bg mode: session id lands in session-id (attachable face), no
        // stream.jsonl — state comes from `claude agents --json`.
        assert!(cmd.contains("session-id"));
        assert!(cmd.contains("\"$bin\" --bg --permission-mode 'acceptEdits'"));
        assert!(cmd.contains("setsid nohup"));
    }

    #[test]
    fn codex_cmd_uses_exec_json() {
        let cmd = remote_launch_cmd("codex", "r2", "/tmp/t.md", "unused");
        assert!(cmd.contains("command -v codex"));
        assert!(cmd.contains("\"$bin\" exec --json"));
        assert!(!cmd.contains("--permission-mode"));
        assert!(cmd.contains("stream.jsonl"));
    }

    #[test]
    fn opencode_cmd_uses_format_json() {
        let cmd = remote_launch_cmd("opencode", "r3", "/tmp/t.md", "unused");
        assert!(cmd.contains("command -v opencode"));
        assert!(cmd.contains("\"$bin\" run --format json"));
    }

    #[test]
    fn claude_cmd_uses_setsid_detach() {
        let cmd = remote_launch_cmd("claude", "r4", "/tmp/t.md", "bypassPermissions");
        assert!(cmd.contains("setsid"));
        assert!(cmd.contains("& }")); // format! renders }} as single }
        assert!(cmd.contains("echo done"));
    }

    /// DISPATCH-SPAWN-002: the lookup and its guard run in the foreground
    /// of the remote shell; only the setsid/nohup job is backgrounded.
    #[test]
    fn remote_cmd_looks_up_in_the_foreground_and_backgrounds_only_the_agent() {
        let cmd = remote_launch_cmd("claude", "r5", "/tmp/t.md", "bypassPermissions");
        let lookup = cmd
            .find("bin=$(command -v claude || echo \"$HOME/.local/bin/claude\")")
            .expect("lookup");
        let guard = cmd
            .find("[ -x \"$bin\" ] || { echo 'claude not found on PATH or in ~/.local/bin' >&2; exit 127; }")
            .expect("guard");
        let nohup = cmd.find("setsid nohup").expect("nohup");
        assert!(lookup < guard && guard < nohup, "{cmd}");
        assert!(cmd.starts_with("mkdir -p '/tmp/fleetd-runs/r5' && cp '/tmp/t.md'"));
        // The task text is the shell substitution, quoted, as one argument.
        assert!(cmd.contains(
            "\"$(cat '/tmp/fleetd-runs/r5/task.md')\" > '/tmp/fleetd-runs/r5/session-id'"
        ));
        assert_eq!(cmd.matches(" & }").count(), 1, "{cmd}");
        assert!(cmd.ends_with("& } && echo done"));
    }

    fn fake_spec() -> HeadlessSpec {
        HeadlessSpec {
            kind: "fleetd-fake-agent-x",
            args: &["exec", "--json"],
            out_file: "stream.jsonl",
            start_marker: "\"thread.started\"",
            fail_marker: "",
            ok_marker: "",
        }
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-headless-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn chmod(p: impl AsRef<Path>, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Process-group id of `pid` (unix): `ps -o pgid= -p <pid>`.
    #[cfg(unix)]
    fn pid_to_pgid(pid: i32) -> i32 {
        let out = Command::new("ps")
            .args(["-o", "pgid=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(-1)
    }

    #[test]
    fn launch_refuses_an_unknown_kind_before_touching_anything() {
        let dir = temp("kind");
        let task = dir.join("t.md");
        std::fs::write(&task, "say hi\n").unwrap();
        let err = launch(
            "local",
            "pi",
            "fleetd-headless-kind-x",
            task.to_str().unwrap(),
            "bypassPermissions",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown agent kind pi"), "{err}");
        assert!(!Path::new(&run_dir("fleetd-headless-kind-x")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A binary that does not exist is an Err before any spawn: no stream
    /// file, no stderr log. (`launch` itself locates the kind before it even
    /// creates the run dir; this is the local half with the path injected.)
    #[test]
    fn launch_local_refuses_a_missing_binary_without_spawning() {
        let dir = temp("missing");
        let task = dir.join("t.md");
        std::fs::write(&task, "say hi\n").unwrap();
        let run_id = "fleetd-headless-missing-x";
        let spec = fake_spec();
        let err = format!(
            "{:#}",
            launch_local(
                &spec,
                run_id,
                task.to_str().unwrap(),
                "bypassPermissions",
                Path::new("/nonexistent/fleetd-fake-agent-x")
            )
            .unwrap_err()
        );
        assert!(
            err.contains("not found on PATH or in ~/.local/bin"),
            "{err}"
        );
        let run = std::path::PathBuf::from(run_dir(run_id));
        assert!(!run.join("stream.jsonl").exists());
        assert!(!run.join("stderr.log").exists());
        let _ = std::fs::remove_dir_all(&run);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An agent that dies at once is an Err quoting stderr — the
    /// `claude --bg` disclaimer refusal is exactly this shape.
    #[cfg(unix)]
    #[test]
    fn launch_local_turns_an_early_death_into_an_error_with_stderr() {
        let dir = temp("dies");
        let task = dir.join("t.md");
        std::fs::write(&task, "say hi\n").unwrap();
        let agent = dir.join("fleetd-fake-agent-x");
        std::fs::write(
            &agent,
            "#!/bin/sh\necho 'refusing: disclaimer not accepted' >&2\nexit 1\n",
        )
        .unwrap();
        chmod(&agent, 0o755);
        let run_id = "fleetd-headless-dies-x";
        let err = format!(
            "{:#}",
            launch_local(
                &fake_spec(),
                run_id,
                task.to_str().unwrap(),
                "bypassPermissions",
                &agent
            )
            .unwrap_err()
        );
        assert!(err.contains("status: 1"), "{err}");
        assert!(err.contains("refusing: disclaimer not accepted"), "{err}");
        let _ = std::fs::remove_dir_all(Path::new(&run_dir(run_id)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A running agent: the task copy and the stream artifact exist, the
    /// argv is the spec's args plus the task text as ONE argument, stderr
    /// stays out of the stream, and the agent leads its own process group.
    #[cfg(unix)]
    #[test]
    fn launch_local_starts_the_agent_with_the_spec_argv() {
        let dir = temp("starts");
        let task = dir.join("t.md");
        std::fs::write(&task, "say hi\n\n").unwrap();
        let agent = dir.join("fleetd-fake-agent-x");
        std::fs::write(
            &agent,
            "#!/bin/sh\nprintf '{\"type\":\"thread.started\"}\\n'\nprintf 'argc=%s\\n' \"$#\"\nprintf 'arg=%s\\n' \"$@\"\necho noise >&2\necho $$ > agent.pid\nsleep 30\n",
        )
        .unwrap();
        chmod(&agent, 0o755);
        let run_id = "fleetd-headless-starts-x";
        launch_local(
            &fake_spec(),
            run_id,
            task.to_str().unwrap(),
            "bypassPermissions",
            &agent,
        )
        .unwrap();
        let run = std::path::PathBuf::from(run_dir(run_id));
        assert_eq!(
            std::fs::read_to_string(run.join("task.md")).unwrap(),
            "say hi\n\n"
        );
        let mut stream = std::fs::read_to_string(run.join("stream.jsonl")).unwrap();
        assert!(stream.contains("thread.started"), "{stream}");
        for _ in 0..50 {
            if stream.contains("argc=") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            stream = std::fs::read_to_string(run.join("stream.jsonl")).unwrap();
        }
        assert!(stream.contains("argc=3"), "{stream}"); // exec --json <text>
        assert!(stream.contains("arg=say hi"), "{stream}");
        assert!(
            !stream.contains("noise"),
            "stderr leaked into the stream: {stream}"
        );
        assert!(std::fs::read_to_string(run.join("stderr.log"))
            .unwrap()
            .contains("noise"));
        // Own process group: the agent's pid leads a group that holds its
        // `sleep` child too — one signal to the group takes the run down.
        let pid: i32 = std::fs::read_to_string(run.join("agent.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let group = pid_to_pgid(pid);
        assert_eq!(group, pid, "agent is not a process-group leader");
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .status();
        let _ = std::fs::remove_dir_all(&run);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `confirm_start` for an agent whose stdout IS the artifact (claude
    /// --bg prints the session id): the ack is a non-empty file, not an
    /// empty marker matching an empty stream.
    #[test]
    fn confirm_start_for_an_artifact_agent_needs_a_non_empty_artifact() {
        let run_id = "fleetd-headless-ack-x";
        let run = std::path::PathBuf::from(run_dir(run_id));
        let _ = std::fs::remove_dir_all(&run);
        std::fs::create_dir_all(&run).unwrap();
        assert!(!confirm_start("local", "claude", run_id));
        std::fs::write(run.join("session-id"), "  \n").unwrap();
        assert!(!confirm_start("local", "claude", run_id));
        std::fs::write(run.join("session-id"), "abc-123\n").unwrap();
        assert!(confirm_start("local", "claude", run_id));
        let _ = std::fs::remove_dir_all(&run);
    }

    /// The remote command, run through a real shell with a HOME that has
    /// no agent: the guard speaks and exits 127, nothing is backgrounded.
    #[cfg(unix)]
    #[test]
    fn remote_cmd_exits_127_without_the_agent_and_zero_with_the_fallback() {
        use std::process::Stdio;
        let dir = temp("remote");
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let run_id = "fleetd-headless-remote-x";
        let run = std::path::PathBuf::from(run_dir(run_id));
        let _ = std::fs::remove_dir_all(&run);
        let task = dir.join("t.md");
        std::fs::write(&task, "say hi\n").unwrap();
        let run_cmd = |program_home: &Path| {
            Command::new("bash")
                .arg("-c")
                .arg(launch_cmd(
                    &fake_spec(),
                    run_id,
                    task.to_str().unwrap(),
                    "unused",
                ))
                .env("HOME", program_home)
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };
        // Nothing on PATH, nothing in the fallback.
        let out = run_cmd(&home);
        assert_eq!(
            out.status.code(),
            Some(127),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("fleetd-fake-agent-x not found"));
        assert!(!run.join("stream.jsonl").exists());
        // The ~/.local/bin fallback: an agent that records its arguments.
        let fake = home.join(".local/bin/fleetd-fake-agent-x");
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf 'argc=%s\\n' \"$#\"\nprintf 'arg=%s\\n' \"$@\"\n",
        )
        .unwrap();
        chmod(&fake, 0o755);
        let out = run_cmd(&home);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stream_path = run.join("stream.jsonl");
        for _ in 0..50 {
            if std::fs::read_to_string(&stream_path)
                .map(|s| s.contains("argc="))
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let logged = std::fs::read_to_string(&stream_path).unwrap();
        assert!(logged.contains("argc=3"), "{logged}"); // exec --json <text>
        assert!(logged.contains("arg=say hi"), "{logged}");
        let _ = std::fs::remove_dir_all(&run);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
