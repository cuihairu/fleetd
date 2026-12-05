//! launch: starting a headless agent so that "it did not start" reaches
//! the caller (DISPATCH-SPAWN-001, 2026-12-02).
//!
//! The local launch used to be `bash -c "cd … && nohup claude -p … &"`:
//! the backgrounded sub-shell looked the binary up, so a `claude` missing
//! from PATH exited 127 where nobody was waiting, while the foreground
//! `bash -c` returned 0 — and the ledger recorded a dispatch that never
//! ran (2026-12-02 03:57: `/tmp/fleetd/fleetd-fleetd.log` line 1 was
//! `nohup: failed to run command 'claude'`, `tasks` row `1796155047-fleetd`
//! said `dispatched`).
//!
//! The rule: locate the binary and start it as a child of the caller, keep
//! the child until it has provably started (or died), and only then let the
//! caller write the ledger. No shell in between — a shell that backgrounds
//! cannot report what the background did. The ssh (unix ship) variant keeps
//! its shell but moves the lookup into the foreground of the remote command,
//! so a missing agent comes back as the ssh exit status.

use anyhow::{bail, Context, Result};
use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long the caller holds the child before trusting the launch: a binary
/// that is missing, not executable or broken dies inside this window.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(2);
/// One argument is capped at 128 KiB on Linux (MAX_ARG_STRLEN); a task file
/// is a few KiB, so anything near this is a mistake worth refusing.
const MAX_TASK_BYTES: usize = 64 * 1024;
/// Log tail quoted when the agent dies at once.
const TAIL_BYTES: u64 = 1024;

/// Find `binary` the way a shell would (`command -v`), then where the
/// user-level installers put it: `PATH` first, `~/.local/bin/<binary>`
/// second — the systemd and non-interactive-ssh PATH often lack it.
/// HOME-less environments (a Windows ssh session carries USERPROFILE,
/// not HOME) fall back to the platform home dir.
pub fn locate(binary: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| dirs::home_dir().map(|p| p.into_os_string()));
    locate_in(
        binary,
        std::env::var_os("PATH").as_deref(),
        home.as_deref(),
    )
}

/// `locate` with the environment passed in (tests must not race on env).
/// Windows installers name binaries `<name>.exe` (`claude.exe`, `codex.exe`),
/// so that suffix is tried beside the bare name — harmless on unix, where
/// such a file is simply never there.
pub fn locate_in(binary: &str, path: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if binary.contains('/') {
        return is_executable(Path::new(binary)).then(|| PathBuf::from(binary));
    }
    let names = [binary.to_string(), format!("{binary}.exe")];
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            for name in &names {
                let cand = dir.join(name);
                if is_executable(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    let home = PathBuf::from(home?);
    for name in &names {
        let cand = home.join(".local/bin").join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = true;
    executable
}

/// The task text the shell's `"$(cat file)"` used to expand: the file
/// minus its trailing newlines, as ONE argument. Empty and oversized files
/// are refused — an agent handed an empty prompt looks busy and does
/// nothing.
pub fn task_text(path: &Path) -> Result<String> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("read task {}", path.display()))?;
    let text = raw.trim_end_matches(['\n', '\r']).to_string();
    if text.is_empty() {
        bail!("task file {} is empty", path.display());
    }
    if text.len() > MAX_TASK_BYTES {
        bail!(
            "task {} is {} bytes; one argument carries at most {}",
            path.display(),
            text.len(),
            MAX_TASK_BYTES
        );
    }
    Ok(text)
}

/// The headless agent invocation: `claude -p <flags> <task text>`.
pub fn headless_args(text: &str) -> Vec<String> {
    [
        "-p",
        "--dangerously-skip-permissions",
        "--permission-mode",
        "bypassPermissions",
        text,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// The ssh (unix ship) launch as one command line. The binary is located
/// in the FOREGROUND of the remote shell — `command -v <binary>`, then
/// `~/.local/bin` — so a missing agent exits 127 through ssh and the
/// caller hears it; only the nohup part backgrounds.
pub fn remote_launch_cmd(
    workdir: &str,
    task_file: &str,
    scratch: &str,
    repo: &str,
    binary: &str,
) -> String {
    format!(
        "cd '{workdir}' || exit 1; bin=$(command -v {binary} || echo \"$HOME/.local/bin/{binary}\"); \
         [ -x \"$bin\" ] || {{ echo '{binary} not found on PATH or in ~/.local/bin' >&2; exit 127; }}; \
         IS_SANDBOX=1 nohup \"$bin\" -p --permission-mode bypassPermissions \
         \"$(cat '{task_file}')\" > '{scratch}/fleetd-{repo}.log' 2>&1 &",
        workdir = workdir,
        binary = binary,
        task_file = task_file,
        scratch = scratch,
        repo = repo,
    )
}

/// Start `binary` detached from the caller's terminal: its own process
/// group (unix), stdin closed, stdout and stderr in `log` (truncated, as
/// the shell's `>` did), running in `cwd`.
pub fn spawn_detached(binary: &Path, args: &[String], cwd: &Path, log: &Path) -> Result<Child> {
    spawn_detached_split(binary, args, cwd, log, log)
}

/// `spawn_detached` with stderr in its own file: an agent whose stdout is
/// a protocol artifact (a session id, a JSONL stream) must not get stderr
/// noise mixed into it.
pub fn spawn_detached_split(
    binary: &Path,
    args: &[String],
    cwd: &Path,
    out_path: &Path,
    err_path: &Path,
) -> Result<Child> {
    for dir in [out_path.parent(), err_path.parent()].into_iter().flatten() {
        std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    }
    let out = std::fs::File::create(out_path)
        .with_context(|| format!("create log {}", out_path.display()))?;
    let err = std::fs::File::create(err_path)
        .with_context(|| format!("create log {}", err_path.display()))?;
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    let mut breakaway = false;
    #[cfg(windows)]
    {
        // Two live-proven kill paths on Windows (2026-12-04, imac): a
        // console-attached child dies when its console closes, and an
        // sshd session job (kill-on-close) claims every child — console
        // detach alone left the runner dead mid-turn twice. DETACHED_
        // PROCESS removes the console; CREATE_BREAKAWAY_FROM_JOB walks
        // out of the session job; CREATE_NEW_PROCESS_GROUP mirrors the
        // unix process_group(0) so one group signal can take a turn down.
        // A job without breakaway-ok refuses the create — the retry below
        // falls back to console-detached only (a failed spawn must not
        // break the launch; the service face never had the job problem).
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        breakaway = true;
        command.creation_flags(
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
        );
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("spawn {} in {}", binary.display(), cwd.display()));
    #[cfg(windows)]
    if child.is_err() && breakaway {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        child = command
            .spawn()
            .with_context(|| format!("spawn {} in {}", binary.display(), cwd.display()));
    }
    child
}

/// What the grace window saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    /// The binary that was started (which PATH entry or fallback won).
    pub binary: PathBuf,
    /// The agent's pid; None when it already exited 0 inside the grace.
    pub pid: Option<u32>,
}

impl Started {
    pub fn describe(&self) -> String {
        match self.pid {
            Some(pid) => format!("pid {pid}"),
            None => "exited 0 inside the grace window".to_string(),
        }
    }
}

/// Locate `binary`, start it detached, and hold it for `grace`: a death
/// inside the window is an error carrying the log tail; survival (or a
/// clean exit 0) is a launch. The child is reaped on a helper thread, so a
/// long-lived caller (serve) never stacks zombies.
pub fn start(
    binary: &str,
    args: &[String],
    cwd: &Path,
    log: &Path,
    grace: Duration,
) -> Result<Started> {
    start_split(binary, args, cwd, log, log, grace)
}

/// `start` with stderr in its own file (see `spawn_detached_split`); an
/// early death quotes stderr first — that is where a CLI says why.
pub fn start_split(
    binary: &str,
    args: &[String],
    cwd: &Path,
    out_path: &Path,
    err_path: &Path,
    grace: Duration,
) -> Result<Started> {
    let bin =
        locate(binary).with_context(|| format!("{binary} not found on PATH or in ~/.local/bin"))?;
    let mut child = spawn_detached_split(&bin, args, cwd, out_path, err_path)?;
    let began = Instant::now();
    loop {
        match child.try_wait().context("wait for the launched agent")? {
            Some(status) if status.success() => {
                return Ok(Started {
                    binary: bin,
                    pid: None,
                })
            }
            Some(status) => bail!(
                "{} died with {status} {} ms after launch — {}",
                bin.display(),
                began.elapsed().as_millis(),
                tail_split(out_path, err_path)
            ),
            None if began.elapsed() >= grace => break,
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let pid = child.id();
    // Best effort: a launch that already started is not undone by a
    // thread the runtime cannot spare.
    let _ = std::thread::Builder::new()
        .name("fleetd-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(Started {
        binary: bin,
        pid: Some(pid),
    })
}

/// Last `TAIL_BYTES` of the log as one line (the error an early death
/// wrote is at the end: `nohup: failed to run command`, a node stack, …).
fn tail(log: &Path) -> String {
    match tail_text(log) {
        Some(text) => format!("log {} tail: {}", log.display(), text.replace('\n', " | ")),
        None => format!("log {} (empty or unreadable)", log.display()),
    }
}

/// The last `TAIL_BYTES` of `log` as text; None when unreadable or empty.
fn tail_text(log: &Path) -> Option<String> {
    let mut f = std::fs::File::open(log).ok()?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text: String = String::from_utf8_lossy(&buf)
        .trim()
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    (!text.is_empty()).then_some(text)
}

/// `tail` over a split stdout/stderr pair: stderr speaks first (a CLI's
/// "why" lands there), stdout only when stderr stayed empty.
fn tail_split(out_path: &Path, err_path: &Path) -> String {
    match tail_text(err_path) {
        Some(text) => format!(
            "log {} tail: {}",
            err_path.display(),
            text.replace('\n', " | ")
        ),
        None => tail(out_path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-launch-{tag}-{}-{}",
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

    // --- locate_in ---

    #[test]
    fn path_entry_wins_and_must_be_executable() {
        let dir = temp("locate");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("fleetd-agent-x"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(bin.join("fleetd-agent-x"), 0o644);
        // Present but not executable: skipped, falls through to the fallback.
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::write(home.join(".local/bin/fleetd-agent-x"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(home.join(".local/bin/fleetd-agent-x"), 0o755);
        let path = std::env::join_paths([&bin, Path::new("/nonexistent")]).unwrap();
        let found = locate_in(
            "fleetd-agent-x",
            Some(path.as_os_str()),
            Some(home.as_os_str()),
        );
        #[cfg(unix)]
        assert_eq!(found, Some(home.join(".local/bin/fleetd-agent-x")));
        #[cfg(not(unix))]
        assert_eq!(found, Some(bin.join("fleetd-agent-x")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_lookup_beats_the_home_fallback() {
        let dir = temp("locate2");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("agent-x"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(bin.join("agent-x"), 0o755);
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::write(home.join(".local/bin/agent-x"), "#!/bin/sh\n").unwrap();
        let path = std::env::join_paths([&bin, Path::new("/nonexistent")]).unwrap();
        assert_eq!(
            locate_in("agent-x", Some(path.as_os_str()), Some(home.as_os_str())),
            Some(bin.join("agent-x"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_exe_suffix_is_a_lookup_candidate() {
        // Windows installers ship claude.exe / codex.exe; the bare-name scan
        // missed them (live 2026-12-04 on imac: "claude not found on PATH"
        // while `where claude` found claude.exe). The suffix candidate rides
        // beside the bare name, in PATH and in the home fallback alike.
        let dir = temp("locate-exe");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("agent-x.exe"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(bin.join("agent-x.exe"), 0o755);
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::write(home.join(".local/bin/agent-x.exe"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(home.join(".local/bin/agent-x.exe"), 0o755);
        let path = std::env::join_paths([&bin, Path::new("/nonexistent")]).unwrap();
        assert_eq!(
            locate_in("agent-x", Some(path.as_os_str()), Some(home.as_os_str())),
            Some(bin.join("agent-x.exe")),
            "PATH scan tries the exe suffix"
        );
        assert_eq!(
            locate_in("agent-x", None, Some(home.as_os_str())),
            Some(home.join(".local/bin/agent-x.exe")),
            "home fallback tries the exe suffix"
        );
        // Bare name still wins when both exist.
        std::fs::write(bin.join("agent-y"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(bin.join("agent-y"), 0o755);
        std::fs::write(bin.join("agent-y.exe"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        chmod(bin.join("agent-y.exe"), 0o755);
        assert_eq!(
            locate_in("agent-y", Some(bin.as_os_str()), None),
            Some(bin.join("agent-y"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_everywhere_is_none_and_a_slashed_name_is_taken_as_is() {
        let dir = temp("locate3");
        let path = std::env::join_paths([dir.join("empty")]).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        assert_eq!(
            locate_in(
                "no-such-agent",
                Some(path.as_os_str()),
                Some(dir.as_os_str())
            ),
            None
        );
        assert_eq!(locate_in("no-such-agent", None, None), None);
        #[cfg(unix)]
        assert_eq!(
            locate_in("/bin/sh", Some(path.as_os_str()), None),
            Some(PathBuf::from("/bin/sh"))
        );
        assert_eq!(locate_in("/no/such/sh", None, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- task_text / headless_args ---

    #[test]
    fn task_text_is_the_shell_substitution_without_trailing_newlines() {
        let dir = temp("task");
        let p = dir.join("task.md");
        std::fs::write(&p, "# task\n\nfix the thing\n\n").unwrap();
        assert_eq!(task_text(&p).unwrap(), "# task\n\nfix the thing");
        std::fs::write(&p, "\n\r\n").unwrap();
        assert!(task_text(&p).unwrap_err().to_string().contains("empty"));
        let big = "x".repeat(MAX_TASK_BYTES + 1);
        std::fs::write(&p, &big).unwrap();
        assert!(task_text(&p)
            .unwrap_err()
            .to_string()
            .contains("one argument carries at most"));
        assert!(task_text(&dir.join("missing.md")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_args_put_the_text_last_as_one_argument() {
        let args = headless_args("do it\nnow");
        assert_eq!(args[0], "-p");
        assert_eq!(args[1], "--dangerously-skip-permissions");
        assert_eq!(args[2], "--permission-mode");
        assert_eq!(args[3], "bypassPermissions");
        assert_eq!(args[4], "do it\nnow");
        assert_eq!(args.len(), 5);
    }

    // --- remote command shape ---

    #[test]
    fn remote_cmd_looks_up_in_the_foreground_and_backgrounds_only_nohup() {
        let cmd = remote_launch_cmd(
            "/home/x/workspaces/kode",
            "/tmp/fleetd/t.md",
            "/tmp/fleetd",
            "kode",
            "claude",
        );
        assert!(cmd.starts_with("cd '/home/x/workspaces/kode' || exit 1; "));
        let lookup = cmd
            .find("bin=$(command -v claude || echo \"$HOME/.local/bin/claude\")")
            .expect("lookup");
        let guard = cmd
            .find("[ -x \"$bin\" ] || { echo 'claude not found on PATH or in ~/.local/bin' >&2; exit 127; }")
            .expect("guard");
        let nohup = cmd
            .find("IS_SANDBOX=1 nohup \"$bin\" -p --permission-mode bypassPermissions")
            .expect("nohup");
        assert!(lookup < guard && guard < nohup, "{cmd}");
        assert!(
            cmd.contains("\"$(cat '/tmp/fleetd/t.md')\" > '/tmp/fleetd/fleetd-kode.log' 2>&1 &")
        );
        // Only the nohup job is backgrounded: the guards stay in the foreground.
        assert_eq!(cmd.matches(" &").count(), 1, "{cmd}");
        assert!(cmd.ends_with('&'));
    }

    #[cfg(unix)]
    #[test]
    fn remote_cmd_exits_127_when_the_agent_is_missing_and_zero_when_found() {
        use std::process::Stdio;
        let dir = temp("remote");
        let task = dir.join("t.md");
        std::fs::write(&task, "say hi\n").unwrap();
        let log = dir.join("fleetd-kode.log");
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let run = |binary: &str| {
            Command::new("bash")
                .arg("-c")
                .arg(remote_launch_cmd(
                    &dir.display().to_string(),
                    &task.display().to_string(),
                    &dir.display().to_string(),
                    "kode",
                    binary,
                ))
                .env("HOME", &home)
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };
        // Nothing on PATH, nothing in the fallback: the guard speaks and exits 127.
        let out = run("fleetd-missing-agent-x");
        assert_eq!(out.status.code(), Some(127));
        assert!(String::from_utf8_lossy(&out.stderr).contains("fleetd-missing-agent-x not found"));
        assert!(!log.exists());
        // The ~/.local/bin fallback: a script that records its arguments.
        let fake = home.join(".local/bin/fleetd-fake-agent-x");
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf 'argc=%s\\n' \"$#\"\nprintf 'arg=%s\\n' \"$@\"\n",
        )
        .unwrap();
        chmod(&fake, 0o755);
        let out = run("fleetd-fake-agent-x");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for _ in 0..50 {
            if log.exists()
                && std::fs::read_to_string(&log)
                    .map(|s| s.contains("argc="))
                    .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let logged = std::fs::read_to_string(&log).unwrap();
        // 2026-12-05 root hosts: --dangerously-skip-permissions dropped (IS_SANDBOX=1 instead),
        // so the agent sees -p --permission-mode bypassPermissions + the task = argc 4.
        assert!(logged.contains("argc=4"), "{logged}");
        assert!(logged.contains("arg=say hi"), "{logged}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- start (unix: sh as the agent) ---

    #[cfg(unix)]
    #[test]
    fn start_reports_a_binary_missing_everywhere() {
        let dir = temp("start-missing");
        let err = start(
            "fleetd-no-such-agent-x",
            &[],
            &dir,
            &dir.join("x.log"),
            Duration::from_millis(100),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("fleetd-no-such-agent-x not found on PATH or in ~/.local/bin"),
            "{err}"
        );
        assert!(!dir.join("x.log").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn start_turns_an_early_death_into_an_error_with_the_log_tail() {
        let dir = temp("start-dies");
        let log = dir.join("x.log");
        let err = start(
            "sh",
            &["-c".into(), "echo boom; exit 3".into()],
            &dir,
            &log,
            Duration::from_millis(500),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("died with exit status: 3"), "{err}");
        assert!(err.contains("log"), "{err}");
        assert!(err.contains("boom"), "{err}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "boom\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn start_passes_a_clean_quick_exit_as_finished() {
        let dir = temp("start-finish");
        let log = dir.join("x.log");
        let started = start(
            "sh",
            &["-c".into(), "cat; echo done".into()],
            &dir,
            &log,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(started.pid, None);
        assert!(started.describe().contains("exited 0"));
        // stdin is closed (cat returned at once) and the log captured stdout.
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "done\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn start_split_keeps_stderr_out_of_the_stream_file_and_quotes_it_on_death() {
        let dir = temp("start-split");
        let out = dir.join("stream.out");
        let err = dir.join("stderr.log");
        let error = start_split(
            "sh",
            &[
                "-c".into(),
                "echo session-123; echo 'refusing: disclaimer' >&2; exit 1".into(),
            ],
            &dir,
            &out,
            &err,
            Duration::from_millis(500),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "session-123\n");
        assert_eq!(
            std::fs::read_to_string(&err).unwrap(),
            "refusing: disclaimer\n"
        );
        assert!(error.contains("status: 1"), "{error}");
        assert!(error.contains("refusing: disclaimer"), "{error}");
        // An empty stderr: the stdout file is quoted instead.
        std::fs::remove_file(&err).unwrap();
        let error = start_split(
            "sh",
            &["-c".into(), "echo only-out; exit 2".into()],
            &dir,
            &out,
            &err,
            Duration::from_millis(500),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("only-out"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn start_returns_the_pid_of_a_running_agent_and_runs_in_the_cwd() {
        let dir = temp("start-running");
        let log = dir.join("x.log");
        let started = start(
            "sh",
            &["-c".into(), "pwd; exec sleep 30".into()],
            &dir,
            &log,
            Duration::from_millis(300),
        )
        .unwrap();
        let pid = started.pid.expect("still running");
        assert!(started.describe().contains(&pid.to_string()));
        std::thread::sleep(Duration::from_millis(100));
        let logged = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            logged.lines().next(),
            Some(dir.canonicalize().unwrap().display().to_string().as_str())
        );
        // Own process group: not the test's.
        assert!(Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .unwrap()
            .success());
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_workdir_is_a_spawn_error_not_a_launch() {
        let dir = temp("start-nodir");
        let err = start(
            "sh",
            &["-c".into(), "true".into()],
            &dir.join("nope"),
            &dir.join("x.log"),
            Duration::from_millis(100),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("spawn"), "{err}");
        assert!(err.contains("nope"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
