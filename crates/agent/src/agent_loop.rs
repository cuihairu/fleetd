// `fleetd agent` — ship-side heartbeat loop (relay F2 client face).
//
// Ships behind NAT/unstable networks run this loop instead of relying on
// flagship→ship inbound SSH. Every cycle:
//   1. POST heartbeat {seat, head, dirty, ready} to the flagship (outbound
//      only); `ready` is false while the agent binary cannot be located, so
//      the flagship holds this seat's pull-dispatches
//   2. if the response carries a pull-dispatch → write task file, launch
//      headless claude through core::launch (no shell: a missing binary or a
//      death inside the grace window is an error, reported to the flagship on
//      the next beat as `launch_failed` instead of a `dispatched` task with
//      no agent), and keep heartbeating (state lands on the flagship via the
//      next beat's head/dirty fields; the run artifacts stay on disk)
//   3. sleep and repeat; failures never kill the loop
//
// Also serves as the ALWAYS-ON channel for every ship (user ruling
// 2026-11-27: all ships run the agent so a ZT/network outage never orphans
// them) — SSH-capable ships simply keep SSH as the faster path.

use anyhow::{Context, Result};
use fleetd_core::launch;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use vault::file::FileProvider;
use vault::seal::ShipKey;

/// Persist agent identity so the loop survives restarts.
const AGENT_CONF: &str = ".fleetd/agent.toml";

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AgentConfig {
    #[serde(alias = "hub")]
    pub flagship: String,
    pub token: String,
    pub seat: String,
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
}

fn default_interval() -> u64 {
    30
}

pub fn load_or_init(
    flagship: Option<&str>,
    token: Option<&str>,
    seat: Option<&str>,
) -> Result<AgentConfig> {
    let home = store::ledger::home_dir();
    let conf_path = std::path::Path::new(&home).join(AGENT_CONF);
    load_from(&conf_path, flagship, token, seat)
}

/// Conf-path injected variant (tests use a tempdir; keeps HOME untouched).
pub fn load_from(
    conf_path: &std::path::Path,
    flagship: Option<&str>,
    token: Option<&str>,
    seat: Option<&str>,
) -> Result<AgentConfig> {
    let flagship_field: Option<String> = flagship.map(String::from);
    let saved: Option<AgentConfig> = std::fs::read_to_string(conf_path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok());
    let cfg = AgentConfig {
        flagship: flagship_field
            .or_else(|| saved.as_ref().map(|c| c.flagship.clone()))
            .context(
                "flagship url required (first run): fleetd agent --flagship http://<flagship>:<port>",
            )?,
        token: token
            .map(String::from)
            .or_else(|| saved.as_ref().map(|c| c.token.clone()))
            .unwrap_or_default(),
        seat: seat
            .map(String::from)
            .or_else(|| saved.as_ref().map(|c| c.seat.clone()))
            .unwrap_or_else(|| {
                std::process::Command::new("hostname")
                    .output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_else(|| "ship".into())
            }),
        interval_secs: 30,
    };
    // Persist on first run so later beats don't need flags.
    if saved.is_none() {
        if let Some(dir) = conf_path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        std::fs::write(
            conf_path,
            format!(
                "flagship = \"{}\"\ntoken = \"{}\"\nseat = \"{}\"\n",
                cfg.flagship, cfg.token, cfg.seat
            ),
        )
        .ok();
    }
    Ok(cfg)
}

fn git_head(workdir: &str) -> Option<String> {
    Command::new("git")
        .args(["-C", workdir, "rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn count_dirty(workdir: &str) -> i64 {
    Command::new("git")
        .args(["-C", workdir, "status", "--porcelain"])
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .count()
                .try_into()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// One pull-dispatch as the flagship hands it out.
#[derive(Debug)]
struct Pull {
    id: String,
    task_text: String,
    repo: String,
    /// AGENT-F2: set for exec dispatches — run the bounded command and
    /// answer with structured JSON instead of launching claude.
    exec: Option<relay::ExecRequest>,
    /// VAULT-002: set for secret syncs — open the sealed items under this
    /// ship's key and land them in the file vault, answer a SecretResult.
    secret: Option<relay::SecretDeliver>,
}

/// What one heartbeat came back with: `answered` = the flagship took the
/// beat (and with it any launch-failure report); `pull` = a task to start.
struct Beat {
    answered: bool,
    pull: Option<Pull>,
}

/// The JSON body of one heartbeat. `failed` is the launch that did not
/// start last time (resent until a beat gets through); `ready` says whether
/// this ship can start its agent at all; `launched` lists dispatch ids the
/// ship actually started (RELAY-PULL-ACK-001) so the flagship stops
/// treating them as outstanding.
fn beat_body(
    seat: &str,
    head: Option<String>,
    dirty: i64,
    ready: bool,
    failed: Option<&relay::LaunchFailure>,
    launched: &[String],
    exec_results: &[relay::ExecResult],
    secret_results: &[relay::SecretResult],
    pubkey: Option<&str>,
) -> serde_json::Value {
    let mut body = json!({ "seat": seat, "head": head, "dirty": dirty, "ready": ready });
    if let Some(f) = failed {
        body["launch_failed"] = json!({ "id": f.id, "error": f.error });
    }
    if !launched.is_empty() {
        body["launched"] = json!(launched);
    }
    if !exec_results.is_empty() {
        body["exec_results"] = json!(exec_results);
    }
    if !secret_results.is_empty() {
        body["secret_results"] = json!(secret_results);
    }
    // VAULT-002: the public half rides every beat — the flagship's TOFU
    // registration (and rotation audit) reads it; the private half never
    // leaves the ship.
    if let Some(pk) = pubkey {
        body["pubkey"] = json!(pk);
    }
    body
}

/// POST one heartbeat. A flagship that does not answer (curl error, non-2xx:
/// `-f` leaves no body, unparseable body) is "not answered": the loop keeps
/// whatever it was reporting and tries again next tick.
fn beat(
    cfg: &AgentConfig,
    workdir: &str,
    failed: Option<&relay::LaunchFailure>,
    ready: bool,
    launched: &[String],
    exec_results: &[relay::ExecResult],
    secret_results: &[relay::SecretResult],
    pubkey: Option<&str>,
) -> Beat {
    let body = beat_body(
        &cfg.seat,
        git_head(workdir),
        count_dirty(workdir),
        ready,
        failed,
        launched,
        exec_results,
        secret_results,
        pubkey,
    );
    let unanswered = Beat {
        answered: false,
        pull: None,
    };
    let Ok(out) = Command::new("curl")
        .args([
            "-sf",
            "--max-time",
            "15",
            "-X",
            "POST",
            &format!("{}/v1/agent/heartbeat", cfg.flagship.trim_end_matches('/')),
            "-H",
            &format!("Authorization: Bearer {}", cfg.token),
            "-H",
            "Content-Type: application/json",
            "-d",
            &body.to_string(),
        ])
        .output()
    else {
        return unanswered;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return unanswered;
    };
    let pull = v.get("dispatch").and_then(|d| {
        Some(Pull {
            id: d.get("id")?.as_str()?.to_string(),
            task_text: d.get("task_text")?.as_str()?.to_string(),
            repo: d.get("repo")?.as_str()?.to_string(),
            exec: d
                .get("exec")
                .and_then(|e| serde_json::from_value(e.clone()).ok()),
            secret: d
                .get("secret")
                .and_then(|s| serde_json::from_value(s.clone()).ok()),
        })
    });
    Beat {
        answered: true,
        pull,
    }
}

/// Path-safe form of a dispatch id (it becomes a directory name).
fn safe_name(id: &str) -> String {
    let name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() {
        "pull".to_string()
    } else {
        name
    }
}

/// Start one pull-dispatch's headless claude (`--bg`, attachable). Run dir:
/// task.md, session-id (stdout), stderr.log. The start goes through
/// `core::launch` — no shell — so a missing binary, an empty task or a
/// death inside the grace window is an Err BEFORE anything counts as
/// launched, and the loop reports it instead of leaving the flagship's
/// `dispatched` row with no agent behind it.
fn launch_pull(
    runs_dir: &Path,
    pull: &Pull,
    workdir: &Path,
    permission_mode: &str,
    binary: &Path,
) -> Result<(PathBuf, launch::Started)> {
    let dir = runs_dir.join(safe_name(&pull.id));
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;
    let task_file = dir.join("task.md");
    std::fs::write(&task_file, &pull.task_text)
        .with_context(|| format!("write {}", task_file.display()))?;
    let args = vec![
        "--bg".to_string(),
        "--permission-mode".to_string(),
        permission_mode.to_string(),
        launch::task_text(&task_file)?,
    ];
    let started = launch::start_split(
        &binary.display().to_string(),
        &args,
        workdir,
        &dir.join("session-id"),
        &dir.join("stderr.log"),
        launch::DEFAULT_GRACE,
    )
    .with_context(|| format!("launch {} for dispatch {}", binary.display(), pull.id))?;
    Ok((dir, started))
}

/// Run one exec request (AGENT-F2). Output goes to files in the run dir
/// (never pipes — a full pipe deadlocks the poll loop), the wait is
/// bounded by the request's timeout (the child is killed past it), tails
/// cap at 4 KiB, and every failure shape — spawn error, timeout, wait
/// error — becomes a structured answer, never an Err the loop would drop.
fn run_exec(
    runs_dir: &Path,
    pull_id: &str,
    req: &relay::ExecRequest,
    default_workdir: &str,
) -> relay::ExecResult {
    let started = Instant::now();
    let dir = runs_dir.join(safe_name(pull_id));
    let dur = || started.elapsed().as_millis() as u64;
    let bare = |error: Option<String>| relay::ExecResult {
        id: pull_id.to_string(),
        exit: None,
        error,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        dur_ms: dur(),
        bundle_path: None,
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return bare(Some(format!("mkdir run dir failed: {e}")));
    }
    let out_path = dir.join("stdout.log");
    let err_path = dir.join("stderr.log");
    let workdir = if !req.workdir.is_empty() && Path::new(&req.workdir).is_dir() {
        PathBuf::from(&req.workdir)
    } else {
        PathBuf::from(default_workdir)
    };
    let out_file = match std::fs::File::create(&out_path) {
        Ok(f) => f,
        Err(e) => return bare(Some(format!("create stdout log failed: {e}"))),
    };
    let err_file = match std::fs::File::create(&err_path) {
        Ok(f) => f,
        Err(e) => return bare(Some(format!("create stderr log failed: {e}"))),
    };
    let mut child = match Command::new("bash")
        .args(["-lc", &req.cmd])
        .current_dir(&workdir)
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return bare(Some(format!("spawn failed: {e}"))),
    };
    let deadline = started + Duration::from_secs(req.timeout_secs.max(1));
    let mut exit: Option<i32> = None;
    let mut error: Option<String> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit = status.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    error = Some(format!("timeout after {}s", req.timeout_secs));
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                error = Some(format!("wait failed: {e}"));
                break;
            }
        }
    }
    let stdout_tail = read_tail(&out_path, 4000);
    let stderr_tail = read_tail(&err_path, 4000);
    let bundle_path = if req.collect.is_empty() {
        None
    } else {
        make_bundle(&dir, &workdir, &req.collect)
    };
    relay::ExecResult {
        id: pull_id.to_string(),
        exit,
        error,
        stdout_tail,
        stderr_tail,
        dur_ms: dur(),
        bundle_path,
    }
}

/// Last `cap` characters of a file (output tails stay bounded no matter
/// how loud the command was).
fn read_tail(path: &Path, cap: usize) -> String {
    let Ok(f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0) as u64;
    let skip = len.saturating_sub(cap as u64);
    let mut f = f;
    use std::io::{Read, Seek, SeekFrom};
    if f.seek(SeekFrom::Start(skip)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

/// Tar the collect paths (relative to the workdir) into the run dir.
/// Best effort: a missed path or a tar failure leaves no bundle and the
/// answer's `bundle_path` stays unset — the structured answer still lands.
fn make_bundle(dir: &Path, workdir: &Path, collect: &[String]) -> Option<String> {
    let bundle = dir.join("bundle.tgz");
    let out = Command::new("tar")
        .arg("-czf")
        .arg(&bundle)
        .arg("-C")
        .arg(workdir)
        .args(collect)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(bundle.display().to_string())
}

/// POST the exec bundle to the flagship (AGENT-F2). Best effort: a failed
/// push leaves the ship-side copy, which the answer's `bundle_path`
/// records either way.
fn push_bundle(cfg: &AgentConfig, id: &str, path: &Path) {
    let _ = Command::new("curl")
        .args([
            "-sf",
            "--max-time",
            "60",
            "-X",
            "POST",
            &format!(
                "{}/v1/agent/bundle/{}",
                cfg.flagship.trim_end_matches('/'),
                id
            ),
            "-H",
            &format!("Authorization: Bearer {}", cfg.token),
            "--data-binary",
            &format!("@{}", path.display()),
        ])
        .output();
}

/// The loop. Runs forever: beat → maybe launch → sleep. Callers never see
/// an Err from individual beats (they are logged and skipped); a launch that
/// fails is logged and reported to the flagship on the following beats.
pub fn run_loop(cfg: AgentConfig, workdir: &str, permission_mode: &str) -> Result<()> {
    let home = store::ledger::home_dir();
    let runs_dir = Path::new(&home).join(".fleetd/agent-runs");
    std::fs::create_dir_all(&runs_dir).ok();
    println!(
        "fleetd agent: seat={} flagship={} interval={}s workdir={}",
        cfg.seat, cfg.flagship, cfg.interval_secs, workdir
    );
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let mut failed: Option<relay::LaunchFailure> = None;
    // RELAY-PULL-ACK-001: dispatch ids started here and not yet acked —
    // carried on every beat until one gets through, then cleared.
    let mut launched_report: Vec<String> = Vec::new();
    // AGENT-F2: structured exec answers not yet taken by the flagship —
    // carried on every beat until one gets through, then cleared.
    let mut exec_report: Vec<relay::ExecResult> = Vec::new();
    // VAULT-002: secret-delivery answers, same carry-until-taken rule.
    let mut secret_report: Vec<relay::SecretResult> = Vec::new();
    // The ship's X25519 half: generated on first use, its pubkey rides
    // every beat. A key that cannot be created (read-only HOME) only
    // disables secret sync — the rest of the loop runs on.
    let ship_key = ShipKey::load_or_init(None).ok();
    let pubkey_hex = ship_key.as_ref().map(|k| k.pubkey_hex());
    // The file-vault root the sync lands into (the `file` backend reads
    // the very same tree — the fill path proves itself by its consumer).
    let secrets_root = FileProvider::from_env().root().clone();
    loop {
        // Cheap every beat (PATH walk + one stat): a ship whose agent binary
        // went away holds its pull-dispatches instead of failing them one
        // per beat.
        let located = launch::locate("claude");
        let beat = beat(
            &cfg,
            workdir,
            failed.as_ref(),
            located.is_some(),
            &launched_report,
            &exec_report,
            &secret_report,
            pubkey_hex.as_deref(),
        );
        if beat.answered {
            failed = None;
            launched_report.clear();
            exec_report.clear();
            secret_report.clear();
        }
        // VAULT-002: secret syncs run here — no claude binary needed. The
        // sealed batch opens under this ship's key and lands in the file
        // vault; the answer rides the next beat. The marker keeps a
        // re-handout from re-opening the same batch (a re-apply would be
        // harmless — same values — but the marker is cheaper and keeps the
        // answer deterministic).
        if let Some(pull) = &beat.pull {
            if let Some(deliver) = &pull.secret {
                let marker = runs_dir.join(format!("{}.secret-done", safe_name(&pull.id)));
                let (applied, errors) = if marker.exists() {
                    let _ = writeln!(
                        lock,
                        "[{}] secret {} already applied here — ack only",
                        now(),
                        pull.id
                    );
                    (deliver.items.len(), Vec::new())
                } else {
                    launched_report.push(pull.id.clone());
                    let _ = writeln!(
                        lock,
                        "[{}] secret {}: {} item(s) (never logged: values)",
                        now(),
                        pull.id,
                        deliver.items.len()
                    );
                    let _ = lock.flush();
                    let mut applied = 0usize;
                    let mut errors = Vec::new();
                    for item in &deliver.items {
                        match ship_key.as_ref() {
                            None => errors.push(format!("{}: no ship key", item.reference)),
                            Some(key) => match vault::sync::apply_one(
                                key,
                                &item.reference,
                                &item.sealed,
                                &secrets_root,
                            ) {
                                Ok(()) => applied += 1,
                                Err(e) => errors.push(e),
                            },
                        }
                    }
                    let _ = std::fs::write(&marker, now());
                    let _ = writeln!(
                        lock,
                        "[{}] secret {} applied={} errors={}",
                        now(),
                        pull.id,
                        applied,
                        errors.len()
                    );
                    (applied, errors)
                };
                secret_report.push(relay::SecretResult {
                    id: pull.id.clone(),
                    applied,
                    errors,
                });
                let _ = lock.flush();
                std::thread::sleep(Duration::from_secs(cfg.interval_secs));
                continue;
            }
        }
        // AGENT-F2: exec dispatches run here — no claude binary needed,
        // the answer rides the next beat, the run-dir marker keeps a
        // re-handout from running the command twice.
        if let Some(pull) = &beat.pull {
            if let Some(req) = &pull.exec {
                let marker = runs_dir.join(format!("{}.exec-done", safe_name(&pull.id)));
                if marker.exists() {
                    let _ = writeln!(
                        lock,
                        "[{}] exec {} already ran here — ack only, no rerun",
                        now(),
                        pull.id
                    );
                    launched_report.push(pull.id.clone());
                } else {
                    // Ack at start: a long-running exec must not look
                    // outstanding to the flagship's stale-reclaim.
                    launched_report.push(pull.id.clone());
                    let _ = writeln!(
                        lock,
                        "[{}] exec {}: {} (timeout {}s, collect {} paths)",
                        now(),
                        pull.id,
                        req.cmd,
                        req.timeout_secs,
                        req.collect.len()
                    );
                    let _ = lock.flush();
                    let res = run_exec(&runs_dir, &pull.id, req, workdir);
                    let _ = std::fs::write(&marker, now());
                    if let Some(bp) = &res.bundle_path {
                        push_bundle(&cfg, &pull.id, Path::new(bp));
                    }
                    let _ = writeln!(
                        lock,
                        "[{}] exec {} done exit={:?} dur={}ms error={:?} bundle={:?}",
                        now(),
                        res.id,
                        res.exit,
                        res.dur_ms,
                        res.error,
                        res.bundle_path
                    );
                    exec_report.push(res);
                }
                let _ = lock.flush();
                std::thread::sleep(Duration::from_secs(cfg.interval_secs));
                continue;
            }
        }
        match (beat.pull, located) {
            (Some(pull), Some(binary)) => {
                let _ = writeln!(
                    lock,
                    "[{}] dispatch {} (repo {}): {} chars",
                    now(),
                    pull.id,
                    pull.repo,
                    pull.task_text.len()
                );
                let _ = lock.flush();
                // Duplicate delivery guard (RELAY-PULL-ACK-001): the
                // flagship re-hands a task whose response was lost; the
                // run-dir marker proves this attempt already started here,
                // so the re-handout is acked WITHOUT starting it again.
                let marker = runs_dir.join(format!("{}.launched", safe_name(&pull.id)));
                if marker.exists() {
                    let _ = writeln!(
                        lock,
                        "[{}] dispatch {} already launched here — ack only, no relaunch",
                        now(),
                        pull.id
                    );
                    launched_report.push(pull.id.clone());
                    let _ = lock.flush();
                    std::thread::sleep(Duration::from_secs(cfg.interval_secs));
                    continue;
                }
                // A task for repo X starts in X's workspace when the ship
                // carries one; the agent's fixed workdir stays the fallback.
                let ws = Path::new(&store::ledger::home_dir())
                    .join("workspaces")
                    .join(&pull.repo);
                let effective_workdir: std::path::PathBuf =
                    if !pull.repo.is_empty() && ws.is_dir() { ws } else { workdir.into() };
                match launch_pull(
                    &runs_dir,
                    &pull,
                    &effective_workdir,
                    permission_mode,
                    &binary,
                ) {
                    Ok((dir, started)) => {
                        let _ = std::fs::write(&marker, now());
                        launched_report.push(pull.id.clone());
                        let _ = writeln!(
                            lock,
                            "[{}] launched: {} (run {}, repo {})",
                            now(),
                            started.describe(),
                            dir.display(),
                            effective_workdir.display()
                        );
                    }
                    Err(e) => {
                        let error: String = format!("{e:#}").chars().take(600).collect();
                        let _ = writeln!(lock, "[{}] launch failed: {error}", now());
                        failed = Some(relay::LaunchFailure {
                            id: pull.id.clone(),
                            error,
                        });
                    }
                }
                let _ = lock.flush();
            }
            (Some(pull), None) => {
                // An older flagship handed the task out regardless; report
                // it back rather than leave a `dispatched` row with no agent.
                let _ = writeln!(
                    lock,
                    "[{}] dispatch {} held: claude not found on PATH or in ~/.local/bin",
                    now(),
                    pull.id
                );
                failed = Some(relay::LaunchFailure {
                    id: pull.id.clone(),
                    error: "claude not found on PATH or in ~/.local/bin".to_string(),
                });
                let _ = lock.flush();
            }
            (None, _) => {
                if beat.answered {
                    let _ = writeln!(lock, "[{}] beat ok (no dispatch)", now());
                } else {
                    let _ = writeln!(lock, "[{}] beat: flagship did not answer", now());
                }
                let _ = lock.flush();
            }
        }
        std::thread::sleep(Duration::from_secs(cfg.interval_secs));
    }
}

fn now() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{n}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_config_persists_on_first_run() {
        let dir = std::env::temp_dir().join(format!("fleetd-agent-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join(".fleetd/agent.toml");
        let cfg = load_from(
            &conf,
            Some("http://flagship:3790"),
            Some("tok"),
            Some("ship-a"),
        )
        .unwrap();
        assert_eq!(cfg.seat, "ship-a");
        let saved = std::fs::read_to_string(&conf).unwrap();
        assert!(saved.contains("http://flagship:3790"));
        // Second load without flags reads the persisted config.
        let again = load_from(&conf, None, None, None).unwrap();
        assert_eq!(again.flagship, "http://flagship:3790");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn beat_body_carries_ready_and_only_a_real_failure() {
        let cfg = AgentConfig {
            flagship: "http://f:3790".into(),
            token: "t".into(),
            seat: "ship-a".into(),
            interval_secs: 30,
        };
        let plain = beat_body(&cfg.seat, Some("abc".into()), 2, true, None, &[], &[], &[], Some("ab12"));
        assert_eq!(plain["ready"], true);
        assert!(plain.get("launch_failed").is_none());
        assert_eq!(plain["seat"], "ship-a");
        assert_eq!(plain["dirty"], 2);
        assert_eq!(plain["pubkey"], "ab12");
        assert!(plain.get("launched").is_none(), "no ack field until there is one");
        assert!(plain.get("exec_results").is_none(), "no exec field until there is one");
        assert!(plain.get("secret_results").is_none(), "no secret field until there is one");
        let failing = beat_body(
            &cfg.seat,
            None,
            0,
            false,
            Some(&relay::LaunchFailure {
                id: "pull-1-2".into(),
                error: "claude not found".into(),
            }),
            &["pull-1-abc".into()],
            &[],
            &[],
            None,
        );
        assert_eq!(failing["ready"], false);
        assert_eq!(failing["launch_failed"]["id"], "pull-1-2");
        assert_eq!(failing["launch_failed"]["error"], "claude not found");
        // RELAY-PULL-ACK-001: started ids ride every beat until acked.
        assert_eq!(failing["launched"], serde_json::json!(["pull-1-abc"]));
        // AGENT-F2: structured exec answers ride every beat until taken.
        let execs = beat_body(
            &cfg.seat,
            None,
            0,
            true,
            None,
            &[],
            &[relay::ExecResult {
                id: "exec-9".into(),
                exit: Some(3),
                error: None,
                stdout_tail: "hi".into(),
                stderr_tail: String::new(),
                dur_ms: 42,
                bundle_path: None,
            }],
            &[relay::SecretResult {
                id: "secret-7".into(),
                applied: 2,
                errors: vec!["llm-automation/nope/api_key: did not open".into()],
            }],
            None,
        );
        assert_eq!(execs["exec_results"][0]["id"], "exec-9");
        assert_eq!(execs["exec_results"][0]["exit"], 3);
        assert_eq!(execs["exec_results"][0]["stdout_tail"], "hi");
        assert_eq!(execs["exec_results"][0]["dur_ms"], 42);
        // VAULT-002: the delivery answer carries counts and failure shapes.
        assert_eq!(execs["secret_results"][0]["id"], "secret-7");
        assert_eq!(execs["secret_results"][0]["applied"], 2);
        assert_eq!(execs["secret_results"][0]["errors"][0], "llm-automation/nope/api_key: did not open");
        assert!(execs.get("pubkey").is_none(), "no key half until there is one");
    }

    #[test]
    fn dispatch_ids_become_safe_directory_names() {
        assert_eq!(safe_name("pull-1796-1f"), "pull-1796-1f");
        assert_eq!(safe_name("../../etc/x y"), ".._.._etc_x_y");
        assert_eq!(safe_name(""), "pull");
    }

    fn pull(text: &str) -> Pull {
        Pull {
            id: "pull-1-abc".into(),
            task_text: text.to_string(),
            repo: "repo".into(),
            exec: None,
            secret: None,
        }
    }

    /// AGENT-F2: a bounded command answers with the exit code and output
    /// tails; a runaway command is killed at the timeout and says so; the
    /// collect paths land in a bundle.
    #[test]
    fn run_exec_answers_structured_and_bounded() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-agent-exec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        let workdir = dir.join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(workdir.join("artifact.txt"), "payload").unwrap();

        // Green run with output tails and a bundle.
        let req = relay::ExecRequest {
            cmd: "printf hi; printf grr >&2".into(),
            workdir: workdir.display().to_string(),
            timeout_secs: 10,
            collect: vec!["artifact.txt".into()],
        };
        let res = run_exec(&runs, "exec-ok", &req, &dir.display().to_string());
        assert_eq!(res.exit, Some(0));
        assert!(res.error.is_none());
        assert!(res.stdout_tail.contains("hi"), "{res:?}");
        assert!(res.stderr_tail.contains("grr"), "{res:?}");
        assert!(res.dur_ms > 0);
        let bundle = res.bundle_path.expect("collect paths bundle");
        assert!(Path::new(&bundle).exists());

        // A runaway command is killed at the timeout, with the tails of
        // whatever it managed to print.
        let slow = relay::ExecRequest {
            cmd: "echo slow-start; sleep 30".into(),
            workdir: String::new(),
            timeout_secs: 1,
            collect: vec![],
        };
        let res = run_exec(&runs, "exec-slow", &slow, &dir.display().to_string());
        assert_eq!(res.exit, None);
        assert!(
            res.error.as_deref().unwrap_or("").contains("timeout"),
            "{res:?}"
        );
        assert!(res.dur_ms < 10_000, "killed near the deadline: {res:?}");

        // A spawn failure is a structured answer, not a panic.
        let bad = relay::ExecRequest {
            cmd: "true".into(),
            workdir: String::new(),
            timeout_secs: 5,
            collect: vec![],
        };
        // (spawn of bash always works here; the bare-error path is pinned
        // by the log-dir failure arm — point runs_dir at a file.)
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let res = run_exec(&blocker, "exec-bad", &bad, "");
        assert!(res.error.is_some(), "{res:?}");
        assert_eq!(res.exit, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn fake_agent(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-claude");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut mode = std::fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        mode.set_mode(0o755);
        std::fs::set_permissions(&path, mode).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn launch_pull_refuses_a_missing_binary_before_anything_runs() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-agent-launch-missing-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let error = launch_pull(
            &dir,
            &pull("say OK"),
            &dir,
            "bypassPermissions",
            &dir.join("no-such-agent"),
        )
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("not found"), "{text}");
        assert!(text.contains("pull-1-abc"), "{text}");
        let run = dir.join("pull-1-abc");
        assert_eq!(
            std::fs::read_to_string(run.join("task.md")).unwrap(),
            "say OK"
        );
        assert!(!run.join("session-id").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn launch_pull_refuses_an_empty_task() {
        let dir =
            std::env::temp_dir().join(format!("fleetd-agent-launch-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = fake_agent(&dir, "sleep 30");
        let error = launch_pull(&dir, &pull(""), &dir, "bypassPermissions", &agent).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("task"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn launch_pull_starts_the_agent_with_the_task_and_keeps_stderr_apart() {
        let dir =
            std::env::temp_dir().join(format!("fleetd-agent-launch-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = fake_agent(
            &dir,
            "printf 'session-fake-%s\\n' \"$4\" > session-id; echo noise >&2; echo $3 > argv.txt; echo $$ > agent.pid; sleep 30",
        );
        // The agent runs in its workdir (the repo, in production); here the
        // run dir so the fake can write its artifacts by relative name.
        let (run, started) = launch_pull(
            &dir,
            &pull("say OK"),
            &dir.join("pull-1-abc"),
            "acceptEdits",
            &agent,
        )
        .unwrap();
        let pid = started.pid.expect("alive after the grace window");
        assert_eq!(
            std::fs::read_to_string(run.join("task.md")).unwrap(),
            "say OK"
        );
        assert_eq!(
            std::fs::read_to_string(run.join("session-id")).unwrap(),
            "session-fake-say OK\n"
        );
        assert_eq!(
            std::fs::read_to_string(run.join("argv.txt")).unwrap(),
            "acceptEdits\n"
        );
        assert_eq!(
            std::fs::read_to_string(run.join("stderr.log")).unwrap(),
            "noise\n"
        );
        let agent_pid: i32 = std::fs::read_to_string(run.join("agent.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(agent_pid, pid as i32);
        // Own process group: the loop can kill the whole run later.
        let pgid = std::process::Command::new("ps")
            .args(["-o", "pgid=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&pgid.stdout).trim(),
            pid.to_string()
        );
        kill_group(pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn launch_pull_turns_an_early_death_into_the_reported_error() {
        let dir =
            std::env::temp_dir().join(format!("fleetd-agent-launch-died-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = fake_agent(&dir, "echo 'refusing: disclaimer' >&2; exit 1");
        let error =
            launch_pull(&dir, &pull("say OK"), &dir, "bypassPermissions", &agent).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("died with exit status: 1"), "{text}");
        assert!(text.contains("refusing: disclaimer"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn kill_group(pid: u32) {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .status();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .status();
    }
}
