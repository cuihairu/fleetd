//! Seat executor dimension (FLEETD-EXECUTOR-001, design note D6) plus the
//! libtmux integration pilot (design note D5).
//!
//! Every seat record carries an `executor`: which environment actually runs
//! the agent process. `tmux` is the default (every seat today); container /
//! native / vm are registered facts — the dispatch router knows how to route
//! them, the delivery paths land with the container pilot ticket.
//!
//! libtmux (pin =0.1.2, D5 survey): the typed API is now production for the
//! read faces (LIBTMUX-PROD-001, 2026-12-03): `tmux_session_names`,
//! `tmux_session_alive`, `tmux_pane_capture` serve presence reconcile, attach
//! routing/snapshot and the CLI capture helper. Local agent dispatch also
//! uses typed line input and exact session teardown. Remaining CLI faces:
//! - paste-buffer workflows and remote tmux over SSH;
//! - presence `tmux_seats_checked` — its "no server running" → zero
//!   sessions special case is load-bearing for the dead-seat sweep
//!   (DEAD-SEAT-001) and libtmux does not surface that distinct exit;
//! - presence `pane_death` (`display-message #{pane_dead_status}`) —
//!   libtmux decodes that field as u8, which would mangle signal exit
//!   codes (e.g. -15) the classifier preserves.
//! Control-mode is NOT compiled in: the local daemon (3.6a) predates the 3.7
//! requirement, so the `control-mode` feature stays off — the basic
//! subprocess object model is what ships.

use anyhow::{Context, Result};

/// Which environment a seat's agent process runs in. Wire names are the
/// lowercase forms (`tmux` / `container` / `native` / `vm` / `stream`);
/// `tmux` is the default for every seat that never registered an explicit
/// environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Executor {
    /// tmux session pane (today's every seat).
    #[default]
    Tmux,
    /// docker / podman container.
    Container,
    /// bare process, no tmux wrapper.
    Native,
    /// virtual machine.
    Vm,
    /// SEAT-CHANNEL-STREAM: fleetd spawns `claude -p --output-format
    /// stream-json` per turn and reads the JSONL event stream — no tmux
    /// anywhere (also the Windows-node face, item ⑤).
    Stream,
}

impl Executor {
    pub fn as_str(&self) -> &'static str {
        match self {
            Executor::Tmux => "tmux",
            Executor::Container => "container",
            Executor::Native => "native",
            Executor::Vm => "vm",
            Executor::Stream => "stream",
        }
    }

    pub fn from_str(s: &str) -> Option<Executor> {
        match s {
            "tmux" => Some(Executor::Tmux),
            "container" => Some(Executor::Container),
            "native" => Some(Executor::Native),
            "vm" => Some(Executor::Vm),
            "stream" => Some(Executor::Stream),
            _ => None,
        }
    }
}

/// Shared setup for the typed faces: server handle + single-threaded
/// blocking runtime (one runtime per call — these are short one-shot
/// queries, not long-lived control-mode sessions).
#[cfg(unix)]
fn tmux_server(
    socket_name: Option<&str>,
) -> Result<(libtmux::Server, libtmux::blocking::Runtime)> {
    let mut builder = libtmux::Server::builder();
    if let Some(name) = socket_name {
        builder = builder.socket_name(name);
    }
    let server = builder.build().context("build libtmux server handle")?;
    let runtime = libtmux::blocking::Runtime::new().context("start libtmux blocking runtime")?;
    Ok((server, runtime))
}

/// The per-environment seat face (EXECUTOR-003 design draft): the operations
/// the seat IO faces actually consume today, so a second environment slots
/// in behind the existing callers instead of beside them.
///
/// Scope, deliberately narrow: `alive` / `capture` / `feed` are the three
/// operations every current call site shares (presence probes, attach
/// snapshots, the send/paste write face). Turn start (`fire`) and the
/// three-layer stop stay on their per-face paths for now — their signatures
/// carry ledger/report plumbing a core trait cannot honestly absorb yet;
/// the container pilot wires them per environment when it lands (the
/// mapping is in docs/design/container-executor.md).
///
/// Implants: [`TmuxExecutor`] (delegates to the free functions above),
/// [`crate::container::ContainerExecutor`] (argv builders + explicit
/// not-wired errors, EXECUTOR-003), [`UnimplementedExecutor`] (registered
/// fact only: native / vm / stream until their pilots land), and
/// [`StubExecutor`], a recording test double for anything that wants to
/// assert against seat IO without a live environment.
pub trait SeatExecutor: Send + Sync {
    fn kind(&self) -> Executor;

    /// Is this seat's environment up? An unreachable environment is Err —
    /// never a false "down" (callers reconcile on this).
    fn alive(&self, seat: &str) -> Result<bool>;

    /// Read the seat's visible surface: the tmux pane capture, the stream
    /// transcript tail, a container's rendered surface. `lines` bounds the
    /// scrollback (None = the executor's default span).
    fn capture(&self, seat: &str, lines: Option<usize>) -> Result<String>;

    /// Put one prompt in front of the agent: tmux paste-buffer, a channel
    /// write, or the next turn's stdin. Multi-line-safe by contract — the
    /// impl owns however its environment submits without per-line fires.
    fn feed(&self, seat: &str, text: &str) -> Result<()>;
}

/// The default environment's implant: a thin delegate onto the free
/// functions (one code path per operation, no second truth).
pub struct TmuxExecutor;

impl SeatExecutor for TmuxExecutor {
    fn kind(&self) -> Executor {
        Executor::Tmux
    }
    fn alive(&self, seat: &str) -> Result<bool> {
        tmux_session_alive(None, seat)
    }
    fn capture(&self, seat: &str, lines: Option<usize>) -> Result<String> {
        tmux_pane_capture(None, seat, lines)
    }
    fn feed(&self, seat: &str, text: &str) -> Result<()> {
        tmux_paste_buffer(None, seat, text)
    }
}

/// Placeholder implant for environments registered as facts without a
/// delivery path yet (EXECUTOR-001's routing table made the slot, the
/// pilots fill it). Same explicit-error contract as `route_executor`:
/// a not-implemented environment must never answer as a working one.
pub struct UnimplementedExecutor(pub Executor);

impl SeatExecutor for UnimplementedExecutor {
    fn kind(&self) -> Executor {
        self.0
    }
    fn alive(&self, _seat: &str) -> Result<bool> {
        anyhow::bail!("executor '{}' is a registered fact only (no delivery yet)", self.0.as_str())
    }
    fn capture(&self, _seat: &str, _lines: Option<usize>) -> Result<String> {
        anyhow::bail!("executor '{}' is a registered fact only (no delivery yet)", self.0.as_str())
    }
    fn feed(&self, _seat: &str, _text: &str) -> Result<()> {
        anyhow::bail!("executor '{}' is a registered fact only (no delivery yet)", self.0.as_str())
    }
}

/// Recording test double (EXECUTOR-003 test stub): answers canned values
/// and keeps every call in order, so tests can assert what a caller asked
/// for without a tmux server or a container daemon.
#[derive(Default)]
pub struct StubExecutor {
    pub alive_answer: bool,
    pub capture_answer: String,
    pub calls: std::sync::Mutex<Vec<String>>,
}

impl StubExecutor {
    pub fn new(alive_answer: bool, capture_answer: &str) -> Self {
        Self {
            alive_answer,
            capture_answer: capture_answer.to_string(),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn record(&self, call: &str) {
        self.calls.lock().expect("stub calls lock").push(call.to_string());
    }

    /// The recorded call sequence, for assertions.
    pub fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("stub calls lock").clone()
    }
}

impl SeatExecutor for StubExecutor {
    fn kind(&self) -> Executor {
        Executor::Native
    }
    fn alive(&self, seat: &str) -> Result<bool> {
        self.record(&format!("alive:{seat}"));
        Ok(self.alive_answer)
    }
    fn capture(&self, seat: &str, lines: Option<usize>) -> Result<String> {
        self.record(&format!("capture:{seat}:{lines:?}"));
        Ok(self.capture_answer.clone())
    }
    fn feed(&self, seat: &str, text: &str) -> Result<()> {
        self.record(&format!("feed:{seat}:{}", text.lines().count()));
        Ok(())
    }
}

/// Implant lookup by registered environment — the dispatch-side entry the
/// IO faces will call instead of naming tmux functions directly. Mirrors
/// `agent::registry`'s plugin shape.
pub fn registry(executor: Executor) -> Box<dyn SeatExecutor> {
    match executor {
        Executor::Tmux => Box::new(TmuxExecutor),
        Executor::Container => Box::new(crate::container::ContainerExecutor::default()),
        other => Box::new(UnimplementedExecutor(other)),
    }
}

/// Typed tmux session names via the libtmux object model (the pilot's real
/// call face). `socket_name` maps to tmux `-L` (None = the default socket).
/// Errors propagate — an unreachable tmux server must never read as "no
/// sessions" to a reconciler.
///
/// Unix-only: the libtmux crate itself refuses to compile on non-unix
/// targets (`compile_error!`), so the dependency is gated in Cargo.toml and
/// this face follows.
#[cfg(unix)]
pub fn tmux_session_names(socket_name: Option<&str>) -> Result<Vec<String>> {
    let (server, runtime) = tmux_server(socket_name)?;
    let sessions = runtime
        .run(server.sessions())
        .context("libtmux list sessions")?;
    Ok(sessions
        .iter()
        .map(|s| s.name().to_string_lossy().into_owned())
        .collect())
}

/// Typed liveness probe (LIBTMUX-PROD-001): true when a session with this
/// exact name exists (tmux targeting is exact — never a prefix match).
/// Errors propagate; callers that want best-effort false map `.ok()` ==
/// `Some(false)` themselves. One query, same cost as `has-session -t`.
#[cfg(unix)]
pub fn tmux_session_alive(socket_name: Option<&str>, seat: &str) -> Result<bool> {
    Ok(tmux_session_names(socket_name)?.iter().any(|n| n == seat))
}

/// Typed pane capture (LIBTMUX-PROD-001): the seat session's active window's
/// active pane — the exact object `capture-pane -p -t <session>` reads —
/// with the visible screen plus `lines` lines of scrollback above it
/// (None = visible screen only, the same span `-S` leaves unset). Lines are
/// newline-terminated like the CLI's stdout. Errors propagate: a gone seat
/// is an Err here, and callers decide whether that reads as None/default.
#[cfg(unix)]
pub fn tmux_pane_capture(
    socket_name: Option<&str>,
    seat: &str,
    lines: Option<usize>,
) -> Result<String> {
    use libtmux::CaptureOptions;

    let (server, runtime) = tmux_server(socket_name)?;
    runtime.run(async {
        let pane = active_pane(&server, seat).await?;
        let options = match lines {
            Some(n) => CaptureOptions::visible().start(-(n as i32)),
            None => CaptureOptions::visible(),
        };
        let texts = pane.capture_with(options).await?;
        let mut out = String::new();
        for text in &texts {
            out.push_str(&text.to_string_lossy());
            out.push('\n');
        }
        Ok(out)
    })
}

#[cfg(unix)]
async fn session_for(server: &libtmux::Server, seat: &str) -> Result<libtmux::Session> {
    server.sessions().await?.into_iter()
        .find(|session| session.name().to_string_lossy() == seat)
        .with_context(|| format!("tmux session {seat:?} not found"))
}

#[cfg(unix)]
async fn active_pane(server: &libtmux::Server, seat: &str) -> Result<libtmux::Pane> {
    let session = session_for(server, seat).await?;
    let window = session.active_window().await?
        .with_context(|| format!("tmux session {seat:?} has no window"))?;
    window.active_pane().await?
        .with_context(|| format!("active window of {seat:?} has no pane"))
}

#[cfg(unix)]
pub fn tmux_send_line(socket_name: Option<&str>, seat: &str, line: &str) -> Result<()> {
    let (server, runtime) = tmux_server(socket_name)?;
    runtime.run(async {
        active_pane(&server, seat).await?.send_line(line).await?;
        Ok(())
    })
}

#[cfg(unix)]
pub fn tmux_kill_session(socket_name: Option<&str>, seat: &str) -> Result<()> {
    let (server, runtime) = tmux_server(socket_name)?;
    runtime.run(async {
        session_for(&server, seat).await?.kill().await?;
        Ok(())
    })
}

/// Paste multi-line text into the seat's composer (SEAT-FEED-TMUX-001: the
/// events consumer's tmux face shares the one channel a human `seat send`
/// uses — one implementation, two callers). Write faces stay tmux CLI per
/// order (reads ride libtmux): load the buffer on stdin, paste bracketed
/// (`-p`, so a multi-line prompt never submits per line), and leave the
/// Enter to the caller after it verified the text landed.
#[cfg(unix)]
pub fn tmux_paste_buffer(socket_name: Option<&str>, seat: &str, text: &str) -> Result<()> {
    let _ = socket_name; // the CLI write face talks to the default server
    let _ = std::process::Command::new("tmux")
        .args(["delete-buffer", "-b", "fleetd-send"])
        .output()?;
    let mut paste = std::process::Command::new("tmux")
        .args(["load-buffer", "-b", "fleetd-send", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = paste.stdin.take() {
        use std::io::Write;
        stdin.write_all(text.as_bytes())?;
    }
    paste.wait()?;
    std::process::Command::new("tmux")
        .args(["paste-buffer", "-b", "fleetd-send", "-t", seat, "-p"])
        .output()?;
    Ok(())
}

/// Windows compile-alikes (windows CI builds `-p fleetd`, which pulls this
/// crate transitively): the same signatures, a clean runtime error instead
/// of a real answer — windows has no tmux server, and today's shell-outs
/// only ever failed there too.
#[cfg(not(unix))]
pub fn tmux_session_alive(_socket_name: Option<&str>, _seat: &str) -> Result<bool> {
    anyhow::bail!("tmux session probe is unix-only")
}

#[cfg(not(unix))]
pub fn tmux_paste_buffer(_socket_name: Option<&str>, _seat: &str, _text: &str) -> Result<()> {
    anyhow::bail!("tmux paste is unix-only")
}

#[cfg(not(unix))]
pub fn tmux_pane_capture(
    _socket_name: Option<&str>,
    _seat: &str,
    _lines: Option<usize>,
) -> Result<String> {
    anyhow::bail!("tmux pane capture is unix-only")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// EXECUTOR-003 trait draft: the registry hands back the right implant
    /// per environment, the stub records calls in order (the test double
    /// future seat-IO tests will drive), and fact-only environments refuse
    /// loudly instead of pretending.
    #[test]
    fn seat_executor_registry_and_stub() {
        assert_eq!(registry(Executor::Tmux).kind(), Executor::Tmux);
        assert_eq!(registry(Executor::Container).kind(), Executor::Container);

        for kind in [Executor::Native, Executor::Vm, Executor::Stream] {
            let ex = registry(kind);
            assert_eq!(ex.kind(), kind);
            let err = ex.alive("probe").unwrap_err().to_string();
            assert!(err.contains(kind.as_str()), "{err}");
            assert!(err.contains("registered fact only"), "{err}");
            assert!(ex.capture("probe", None).is_err());
            assert!(ex.feed("probe", "hi").is_err());
        }

        let stub = StubExecutor::new(true, "pane text");
        assert!(stub.alive("seep").unwrap());
        assert_eq!(stub.capture("seep", Some(3)).unwrap(), "pane text");
        stub.feed("seep", "line one\nline two").unwrap();
        assert_eq!(
            stub.recorded(),
            vec!["alive:seep", "capture:seep:Some(3)", "feed:seep:2"]
        );
    }

    #[test]
    fn executor_wire_names_roundtrip() {
        for name in ["tmux", "container", "native", "vm", "stream"] {
            let e = Executor::from_str(name).unwrap_or_else(|| panic!("{name} parses"));
            assert_eq!(e.as_str(), name);
        }
        assert_eq!(Executor::default(), Executor::Tmux);
        // common near-misses are rejected, not silently aliased
        assert_eq!(Executor::from_str("docker"), None);
        assert_eq!(Executor::from_str(""), None);
        assert_eq!(Executor::from_str("TMUX"), None);
    }

    #[test]
    #[cfg(unix)]
    fn typed_line_input_and_kill_target_the_exact_local_session() {
        use std::process::Command;

        let socket = format!("fleetd-libtmux-write-{}", std::process::id());
        let run = |args: &[&str]| {
            Command::new("tmux").args(["-L", &socket, "-f", "/dev/null"]).args(args).output().unwrap()
        };
        for seat in ["probe", "probe-other"] {
            assert!(run(&["new-session", "-d", "-s", seat, "cat"]).status.success());
        }
        let line = "fleetd literal C-c";
        tmux_send_line(Some(&socket), "probe", line).unwrap();
        let mut captured = String::new();
        for _ in 0..20 {
            captured = tmux_pane_capture(Some(&socket), "probe", None).unwrap();
            if captured.matches(line).count() >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(captured.matches(line).count() >= 2, "{captured}");
        assert!(tmux_kill_session(Some(&socket), "pro").is_err());
        tmux_kill_session(Some(&socket), "probe").unwrap();
        assert!(!tmux_session_alive(Some(&socket), "probe").unwrap());
        assert!(tmux_session_alive(Some(&socket), "probe-other").unwrap());
        let _ = run(&["kill-server"]);
    }

    /// Real libtmux call (acceptance 3): spin an isolated tmux server on its
    /// own `-L` socket, list sessions through the typed API, and align the
    /// result with plain `tmux ls` output. Never touches the live seat
    /// server — zero ledger/hook side effects.
    #[test]
    #[cfg(unix)] // libtmux dep is unix-gated in Cargo.toml (windows ci)
    fn libtmux_session_list_aligns_with_tmux_ls() {
        let sock = "fleetd-libtmux-probe";
        let run = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(["-L", sock])
                .args(args)
                .output()
                .expect("spawn tmux")
        };
        let _ = run(&["kill-server"]); // leftover from a crashed prior run
        let created = run(&[
            "new-session",
            "-d",
            "-s",
            "probe-sess",
            "-x",
            "80",
            "-y",
            "24",
        ]);
        assert!(
            created.status.success(),
            "tmux new-session failed: {created:?}"
        );

        let typed = tmux_session_names(Some(sock)).expect("libtmux typed session list");
        assert!(
            typed.iter().any(|n| n == "probe-sess"),
            "typed list {typed:?} misses the session we just created"
        );

        // ground truth: parse the same server's `tmux ls` lines (name before
        // the first colon) and compare as sets
        let ls = run(&["ls", "-F", "#{session_name}"]);
        let raw = String::from_utf8_lossy(&ls.stdout);
        let mut cli: Vec<String> = raw.lines().map(|l| l.trim().to_string()).collect();
        cli.sort();
        let mut typed_sorted = typed.clone();
        typed_sorted.sort();
        assert_eq!(typed_sorted, cli, "typed API and tmux ls disagree");

        let _ = run(&["kill-server"]);
    }

    /// Same alignment on the DEFAULT socket (the live seat server, when one
    /// is running): the typed names must equal `tmux ls -F` names exactly.
    /// Skips when no default server exists (CI / no seats) — the isolated
    /// probe above is the always-on evidence.
    #[test]
    #[cfg(unix)] // libtmux dep is unix-gated in Cargo.toml (windows ci)
    fn libtmux_default_socket_matches_live_tmux_ls() {
        let ls = std::process::Command::new("tmux")
            .args(["ls", "-F", "#{session_name}"])
            .output()
            .expect("spawn tmux");
        if !ls.status.success() {
            eprintln!("no default tmux server running; skipping live alignment");
            return;
        }
        let raw = String::from_utf8_lossy(&ls.stdout);
        let mut cli: Vec<String> = raw.lines().map(|l| l.trim().to_string()).collect();
        cli.sort();
        let mut typed = tmux_session_names(None).expect("libtmux default-socket list");
        typed.sort();
        assert_eq!(typed, cli, "typed API and live tmux ls disagree");
    }

    /// Typed pane capture + liveness probe against a real isolated server
    /// (LIBTMUX-PROD-001 acceptance): the capture must show the marker the
    /// probe session echoed and match `capture-pane -p -S -12` byte-for-byte
    /// (trimmed), the alive probe must answer true for the session and false
    /// for a ghost, and a ghost capture must be an Err — never a fake empty
    /// answer. The echo needs a moment to land, so the read is bounded-retry.
    #[test]
    #[cfg(unix)] // libtmux dep is unix-gated in Cargo.toml (windows ci)
    fn libtmux_pane_capture_and_alive_probe_on_real_server() {
        let sock = "fleetd-libtmux-capture";
        let run = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(["-L", sock])
                .args(args)
                .output()
                .expect("spawn tmux")
        };
        let _ = run(&["kill-server"]); // leftover from a crashed prior run
        let created = run(&[
            "new-session",
            "-d",
            "-s",
            "cap-probe",
            "-x",
            "80",
            "-y",
            "24",
            "sh -c 'echo libtmux-capture-marker; sleep 30'",
        ]);
        assert!(
            created.status.success(),
            "tmux new-session failed: {created:?}"
        );

        // liveness: exact-name true, ghost false
        assert!(
            tmux_session_alive(Some(sock), "cap-probe").expect("alive probe"),
            "probe session not found by the typed probe"
        );
        assert!(
            !tmux_session_alive(Some(sock), "cap-probe-ghost").expect("ghost probe"),
            "ghost session answered alive"
        );

        // capture: retry until the marker shows (echo lands within ~1s)
        let mut text = String::new();
        for _ in 0..20 {
            text = tmux_pane_capture(Some(sock), "cap-probe", Some(12))
                .expect("typed pane capture");
            if text.contains("libtmux-capture-marker") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        assert!(
            text.contains("libtmux-capture-marker"),
            "typed capture never showed the marker: {text:?}"
        );

        // ground truth: the CLI reading the same span must agree
        let cli = run(&["capture-pane", "-p", "-S", "-12", "-t", "cap-probe"]);
        assert!(cli.status.success(), "cli capture failed: {cli:?}");
        let cli_body = String::from_utf8_lossy(&cli.stdout);
        assert_eq!(
            text.trim(),
            cli_body.trim(),
            "typed capture diverges from capture-pane -p -S -12"
        );

        // a gone seat is an error, never a fake empty capture
        assert!(
            tmux_pane_capture(Some(sock), "cap-probe-ghost", Some(12)).is_err(),
            "ghost capture should have failed"
        );

        let _ = run(&["kill-server"]);
    }
}
