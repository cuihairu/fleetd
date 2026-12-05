//! Container seat executor (EXECUTOR-003 design face): the interface draft
//! for `Executor::Container`, plus the parts that can stand without a
//! container daemon — the argv builders and the default image matrix.
//!
//! Architecture (chosen so the transcript and stop-event chains stay
//! byte-identical to the stream face, SEAT-CHANNEL-STREAM): the host
//! orchestrates every turn. fleetd runs one
//! `<runtime> run --rm -i … <image> claude -p --output-format stream-json`
//! per turn and reads the JSONL from the pipe exactly like
//! `scheduler::seatstream::run_one_turn` does for a bare process. The
//! container is a sandbox around the agent process, not a second daemon —
//! so the transcript is still written host-side from the stream, the stop
//! event is still synthesized host-side after the process exits, and the
//! channel dir only needs a bind mount to prove the "volume chain".
//!
//! What is deliberately NOT here yet (the live-fire half of EXECUTOR-003):
//! daemon calls. Every method that would talk to docker/podman returns the
//! same explicit not-wired error until the pilot ticket flips
//! `route_executor` — this module cannot half-open a container face by
//! accident.

use crate::executor::SeatExecutor;
use anyhow::{anyhow, Error, Result};
use std::path::{Path, PathBuf};

/// The container CLI family the pilot may target. `docker` first (seep and
/// fishpond both have it); podman kept as a spelled-out option so the
/// rootless story stays reachable without a redesign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRuntime {
    pub binary: String,
}

impl Default for ContainerRuntime {
    fn default() -> Self {
        Self { binary: "docker".to_string() }
    }
}

/// Repo language families the image matrix covers. The task's EnvSpec
/// (`env-runtime: container@<image>`, D-14) carries the authoritative image
/// when declared; this matrix is the fallback so an undeclared container
/// seat still resolves to something pinned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKind {
    Rust,
    Go,
    Node,
    Python,
}

impl RepoKind {
    pub fn from_str(s: &str) -> Option<RepoKind> {
        match s {
            "rust" => Some(RepoKind::Rust),
            "go" => Some(RepoKind::Go),
            "node" | "ts" => Some(RepoKind::Node),
            "python" => Some(RepoKind::Python),
            _ => None,
        }
    }
}

/// Default seat images by repo family. Placeholders by design: the pilot
/// builds and tags them (`fleetd/seat-<kind>:<tag>`, claude CLI baked in);
/// the tags land with the live-fire half. Pinned, never `latest` — D-14
/// requires reproducible tooling for container runtimes.
pub fn default_image(kind: RepoKind) -> &'static str {
    match kind {
        RepoKind::Rust => "fleetd/seat-rust:pilot",
        RepoKind::Go => "fleetd/seat-go:pilot",
        RepoKind::Node => "fleetd/seat-node:pilot",
        RepoKind::Python => "fleetd/seat-python:pilot",
    }
}

/// Image precedence: task-declared (EnvSpec) wins, seat-registered second,
/// matrix fallback last. `seat_image` is None until the seat registration
/// face grows the column (pilot ticket).
pub fn resolve_image(
    task_image: Option<&str>,
    seat_image: Option<&str>,
    kind: RepoKind,
) -> String {
    task_image
        .filter(|s| !s.trim().is_empty())
        .or(seat_image.filter(|s| !s.trim().is_empty()))
        .map(str::to_string)
        .unwrap_or_else(|| default_image(kind).to_string())
}

/// One container seat's mount plan. Container paths are fixed by convention
/// so the agent-side faces (channel tools, stop hook chain) need no config:
/// `/workspace` = the repo checkout (rw), `/channel` = the seat channel dir
/// (rw — the transcript lands host-side, but the mount proves the volume
/// chain the acceptance names), credentials read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    pub seat: String,
    pub image: String,
    /// Host path of the repo checkout the seat works in.
    pub workdir: PathBuf,
    /// Host path of the seat's channel dir (`~/.fleetd/channels/<seat>`).
    pub channel: PathBuf,
    /// Host paths mounted read-only (claude config, credentials).
    pub creds: Vec<PathBuf>,
    /// Extra env for the agent process (FLEETD_SELF_HOST …).
    pub env: Vec<(String, String)>,
}

impl ContainerSpec {
    /// The bind-mount argv fragment: `-v host:container[:ro]` per mount,
    /// workdir first, channel second, creds after (order-stable so tests
    /// and logs read deterministically).
    pub fn mount_args(&self) -> Vec<String> {
        let mut args = vec![
            "-v".to_string(),
            format!("{}:/workspace", self.workdir.display()),
            "-v".to_string(),
            format!("{}:/channel", self.channel.display()),
        ];
        for cred in &self.creds {
            args.push("-v".to_string());
            args.push(format!("{}:/creds/{}:ro", cred.display(), file_name_of(cred)));
        }
        args
    }
}

fn file_name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mount".to_string())
}

/// The full `run` argv for one turn: `--rm` (no graveyard), `-i` (the
/// prompt rides stdin — NEVER argv, the leading-dash rule caught live
/// 2026-12-04), no `-t` (we read the JSONL stream from the pipe, a tty
/// would corrupt it), fixed container paths, env lines, then the agent
/// command. Pure — builds the vector, never executes it.
pub fn run_argv(runtime: &ContainerRuntime, spec: &ContainerSpec, turn_cmd: &[&str]) -> Vec<String> {
    let mut argv = vec![
        runtime.binary.clone(),
        "run".to_string(),
        "--rm".to_string(),
        "-i".to_string(),
        "--name".to_string(),
        spec.seat.clone(),
        "--workdir".to_string(),
        "/workspace".to_string(),
    ];
    argv.extend(spec.mount_args());
    for (k, v) in &spec.env {
        argv.push("-e".to_string());
        argv.push(format!("{k}={v}"));
    }
    argv.push(spec.image.clone());
    argv.extend(turn_cmd.iter().map(|s| s.to_string()));
    argv
}

/// One-shot exec argv (diagnostics inside a live seat container).
pub fn exec_argv(runtime: &ContainerRuntime, seat: &str, cmd: &[&str]) -> Vec<String> {
    let mut argv = vec![runtime.binary.clone(), "exec".to_string(), "-i".to_string(), seat.to_string()];
    argv.extend(cmd.iter().map(|s| s.to_string()));
    argv
}

/// Liveness probe argv: `inspect -f` on the seat-named container, answer
/// parsed from stdout (`true`/`false`), NOT from exit code (a missing
/// container and a daemon-down must not read as the same fact).
pub fn inspect_argv(runtime: &ContainerRuntime, seat: &str) -> Vec<String> {
    vec![
        runtime.binary.clone(),
        "inspect".to_string(),
        "-f".to_string(),
        "{{.State.Running}}".to_string(),
        seat.to_string(),
    ]
}

/// Stop argv for the container face of the three-layer stop: a graceful
/// `stop` (SIGTERM, agent turn winds down) then, for `hard`, `kill`
/// (SIGKILL). The name is the seat — one container per seat, by convention.
pub fn stop_argv(runtime: &ContainerRuntime, seat: &str, hard: bool) -> Vec<String> {
    vec![
        runtime.binary.clone(),
        if hard { "kill".to_string() } else { "stop".to_string() },
        seat.to_string(),
    ]
}

/// The Executor::Container seat executor. Daemon-touching faces return the
/// explicit not-wired error until the pilot ticket wires them — see the
/// module doc for why that is a hard bail and not a best-effort probe.
pub struct ContainerExecutor {
    pub runtime: ContainerRuntime,
}

impl Default for ContainerExecutor {
    fn default() -> Self {
        Self { runtime: ContainerRuntime::default() }
    }
}

fn not_wired(what: &str) -> Error {
    anyhow!(
        "container executor {what} not wired yet (EXECUTOR-003 pilot pending: \
         image build + route_executor flip + one-seat live fire)"
    )
}

impl SeatExecutor for ContainerExecutor {
    fn kind(&self) -> crate::executor::Executor {
        crate::executor::Executor::Container
    }

    fn alive(&self, seat: &str) -> Result<bool> {
        Err(not_wired(&format!("liveness probe (argv shape: {:?})", inspect_argv(&self.runtime, seat))))
    }

    fn capture(&self, seat: &str, lines: Option<usize>) -> Result<String> {
        let _ = (seat, lines);
        Err(not_wired("capture (reads the channel transcript host-side, not docker logs)"))
    }

    fn feed(&self, seat: &str, text: &str) -> Result<()> {
        let _ = (seat, text);
        Err(not_wired("feed (prompt rides the turn's stdin via run_argv)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ContainerSpec {
        ContainerSpec {
            seat: "seep".to_string(),
            image: resolve_image(None, None, RepoKind::Rust),
            workdir: PathBuf::from("/home/cui/workspaces/seep"),
            channel: PathBuf::from("/home/cui/.fleetd/channels/seep"),
            creds: vec![PathBuf::from("/home/cui/.claude.json")],
            env: vec![("FLEETD_SELF_HOST".to_string(), "seep".to_string())],
        }
    }

    #[test]
    fn default_image_matrix_is_pinned_per_family() {
        assert_eq!(default_image(RepoKind::Rust), "fleetd/seat-rust:pilot");
        assert_eq!(default_image(RepoKind::Go), "fleetd/seat-go:pilot");
        assert_eq!(default_image(RepoKind::Node), "fleetd/seat-node:pilot");
        assert_eq!(default_image(RepoKind::Python), "fleetd/seat-python:pilot");
        for kind in [RepoKind::Rust, RepoKind::Go, RepoKind::Node, RepoKind::Python] {
            assert!(!default_image(kind).ends_with(":latest"), "matrix must be pinned");
        }
        assert_eq!(RepoKind::from_str("ts"), Some(RepoKind::Node));
        assert_eq!(RepoKind::from_str("ruby"), None);
    }

    #[test]
    fn image_precedence_task_beats_seat_beats_matrix() {
        assert_eq!(resolve_image(Some("repo/img:9"), Some("seat/img:1"), RepoKind::Go), "repo/img:9");
        assert_eq!(resolve_image(None, Some("seat/img:1"), RepoKind::Go), "seat/img:1");
        assert_eq!(resolve_image(Some("  "), None, RepoKind::Go), default_image(RepoKind::Go));
        assert_eq!(resolve_image(None, None, RepoKind::Node), default_image(RepoKind::Node));
    }

    #[test]
    fn run_argv_mounts_fixed_container_paths_and_keeps_prompt_off_argv() {
        let argv = run_argv(&ContainerRuntime::default(), &spec(), &["claude", "-p", "--output-format", "stream-json"]);
        assert_eq!(argv[0], "docker");
        assert_eq!(&argv[1..4], &["run".to_string(), "--rm".to_string(), "-i".to_string()]);
        // no tty: the JSONL stream rides the pipe
        assert!(!argv.iter().any(|a| a == "-t"), "tty would corrupt the stream: {argv:?}");
        // container name = seat, fixed container paths
        let name_at = argv.iter().position(|a| a == "--name").unwrap();
        assert_eq!(argv[name_at + 1], "seep");
        assert!(argv.windows(2).any(|w| w[0] == "-v" && w[1] == "/home/cui/workspaces/seep:/workspace"));
        assert!(argv.windows(2).any(|w| w[0] == "-v" && w[1] == "/home/cui/.fleetd/channels/seep:/channel"));
        // credentials read-only, under /creds
        assert!(argv.windows(2).any(|w| w[0] == "-v" && w[1] == "/home/cui/.claude.json:/creds/.claude.json:ro"));
        // env lines ride -e, image last before the command
        assert!(argv.windows(2).any(|w| w[0] == "-e" && w[1] == "FLEETD_SELF_HOST=seep"));
        let img_at = argv.iter().position(|a| a == "fleetd/seat-rust:pilot").unwrap();
        assert_eq!(&argv[img_at + 1..], &["claude".to_string(), "-p".to_string(), "--output-format".to_string(), "stream-json".to_string()]);
        // the prompt is never in the argv (stdin-only rule)
        assert!(!argv.iter().any(|a| a.contains("fleetd stream seat turn")));
    }

    #[test]
    fn exec_inspect_stop_argv_shapes() {
        let rt = ContainerRuntime { binary: "podman".to_string() };
        assert_eq!(
            exec_argv(&rt, "seep", &["git", "status"]),
            vec!["podman", "exec", "-i", "seep", "git", "status"]
        );
        assert_eq!(
            inspect_argv(&rt, "seep"),
            vec!["podman", "inspect", "-f", "{{.State.Running}}", "seep"]
        );
        assert_eq!(stop_argv(&rt, "seep", false), vec!["podman", "stop", "seep"]);
        assert_eq!(stop_argv(&rt, "seep", true), vec!["podman", "kill", "seep"]);
    }

    #[test]
    fn daemon_faces_stay_explicitly_unwired() {
        let ex = ContainerExecutor::default();
        let err = ex.alive("seep").unwrap_err().to_string();
        assert!(err.contains("not wired"), "{err}");
        assert!(err.contains("inspect"), "the error should carry the argv shape: {err}");
        assert!(ex.capture("seep", Some(3)).is_err());
        assert!(ex.feed("seep", "hi").is_err());
    }
}
