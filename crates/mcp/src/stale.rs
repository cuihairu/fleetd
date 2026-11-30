//! `fleetd mcp stale` — the running `fleetd mcp` servers older than the
//! ledger (MCP-SCHEMA-STALE).
//!
//! A schema bump cannot reach a server that is already running: its binary
//! was frozen at start and `migrate` refuses the newer ledger. Such a server
//! keeps answering "ledger error" to every seat holding one, and nothing
//! says so. This face gives a schema bump a known blast radius: every
//! `fleetd mcp` process, the binary it runs (the kernel marks a replaced
//! file `(deleted)`), the schema that binary supports, and a verdict
//! against the ledger. Reading only — nothing here signals a process.

use std::time::Duration;

/// One running `fleetd mcp` server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleServer {
    pub pid: u32,
    /// `/proc/<pid>/exe` target as the kernel reports it — a replaced
    /// binary shows up as `…/fleetd (deleted)`.
    pub exe: String,
    pub age_secs: u64,
    pub cwd: String,
    /// `<version>+g<hash>` from the binary's own `--version`, when it answers.
    pub version: Option<String>,
    /// From the binary's own `schema` subcommand; `None` means the binary
    /// predates it (MCP-SCHEMA-STALE itself), so its schema is unknown.
    pub schema: Option<i64>,
}

/// `STALE` when the binary's schema is below the ledger's, `current` when
/// it matches or exceeds it, `unknown` when the binary cannot say.
pub fn verdict(schema: Option<i64>, ledger: i64) -> &'static str {
    match schema {
        Some(s) if s < ledger => "STALE",
        Some(_) => "current",
        None => "unknown",
    }
}

pub fn has_stale(rows: &[StaleServer], ledger: i64) -> bool {
    rows.iter().any(|r| verdict(r.schema, ledger) == "STALE")
}

/// Parse a `--version` answer: `fleetd 0.1.0+g8e4d93d` → `0.1.0+g8e4d93d`.
pub fn parse_version(out: &str) -> Option<String> {
    out.lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("fleetd "))
        .map(str::to_string)
}

/// Parse a `schema` answer: a bare integer.
pub fn parse_schema(out: &str) -> Option<i64> {
    out.trim().parse().ok()
}

/// Pick the processes that are `fleetd mcp` servers: argv[0] basename
/// `fleetd` and argv[1] `mcp`. `self_pid` is the scanning CLI itself.
pub fn is_mcp_server(cmdline: &[u8], self_pid: u32, pid: u32) -> bool {
    if pid == self_pid {
        return false;
    }
    let mut args = cmdline.split(|b| *b == 0).map(|a| a.to_vec());
    let Some(exe) = args.next() else {
        return false;
    };
    let name = std::path::Path::new(String::from_utf8_lossy(&exe).as_ref())
        .file_name()
        .map(|n| n == "fleetd")
        .unwrap_or(false);
    name && args.next().as_deref() == Some(b"mcp")
}

/// The table `fleetd mcp stale` prints.
pub fn render(rows: &[StaleServer], ledger: i64, self_version: &str) -> String {
    let mut out = format!(
        "ledger schema v{ledger}, this binary {self_version}, {} fleetd mcp server(s) running\n",
        rows.len()
    );
    out.push_str(&format!(
        "{:>8}  {:<7} {:<22} {:>9}  {:<8} {}  {}\n",
        "PID", "SCHEMA", "VERSION", "AGE", "VERDICT", "CWD", "EXE"
    ));
    for r in rows.iter().filter(|r| verdict(r.schema, ledger) == "STALE") {
        out.push_str(&render_row(r, ledger));
    }
    for r in rows.iter().filter(|r| verdict(r.schema, ledger) == "unknown") {
        out.push_str(&render_row(r, ledger));
    }
    for r in rows.iter().filter(|r| verdict(r.schema, ledger) == "current") {
        out.push_str(&render_row(r, ledger));
    }
    let stale = rows.iter().filter(|r| verdict(r.schema, ledger) == "STALE").count();
    let unknown = rows.iter().filter(|r| verdict(r.schema, ledger) == "unknown").count();
    out.push_str(&format!(
        "{stale} stale, {unknown} unknown (built before `fleetd schema`; date them with `/proc/<pid>/exe --version`), exit {}\n",
        if stale > 0 { 1 } else { 0 }
    ));
    out
}

fn render_row(r: &StaleServer, ledger: i64) -> String {
    let age = if r.age_secs >= 3600 {
        format!("{}h", r.age_secs / 3600)
    } else {
        format!("{}m", r.age_secs / 60)
    };
    format!(
        "{:>8}  {:<7} {:<22} {:>9}  {:<8} {}  {}\n",
        r.pid,
        r.schema.map(|s| s.to_string()).unwrap_or_else(|| "?".into()),
        r.version.as_deref().unwrap_or("?"),
        age,
        verdict(r.schema, ledger),
        r.cwd,
        r.exe
    )
}

/// How long a probe binary gets to answer before it is killed. Old builds
/// fall through an unknown subcommand to `fleetd status`, which needs a
/// fleet.toml — the probe gives them none (see `probe_env`), so they bail
/// at once; the deadline is for the binary that does not answer at all.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(3);

/// Run `fleetd mcp stale` and print the table. Returns the exit code: 1
/// when at least one running server is older than the ledger.
/// `self_version` is the scanning binary's own `<version>+g<hash>` (the
/// build hash is embedded by the bin crate's build script, so the caller
/// passes it in).
#[cfg(target_os = "linux")]
pub fn run_report(self_version: &str) -> anyhow::Result<i32> {
    // Raw connection, no migrate: the ledger being newer than this binary
    // is exactly the state the report must still describe.
    let c = rusqlite::Connection::open(store::ledger::db_path())?;
    let ledger = store::ledger::db_schema_info(&c)?.db_version;
    let rows = scan(PROBE_DEADLINE)?;
    print!("{}", render(&rows, ledger, self_version));
    Ok(if has_stale(&rows, ledger) { 1 } else { 0 })
}

#[cfg(not(target_os = "linux"))]
pub fn run_report(_self_version: &str) -> anyhow::Result<i32> {
    anyhow::bail!("fleetd mcp stale reads /proc: linux only")
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{is_mcp_server, parse_schema, parse_version, StaleServer};
    use std::io::Read;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// Clock ticks of `/proc/<pid>/stat` are USER_HZ (100) on every Linux.
    const USER_HZ: f64 = 100.0;

    pub fn scan(deadline: Duration) -> anyhow::Result<Vec<StaleServer>> {
        let self_pid = std::process::id();
        let uptime = uptime_secs()? as f64;
        let mut rows = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid) = name.to_string_lossy().parse::<u32>().ok() else {
                continue;
            };
            let base = entry.path();
            let Ok(cmdline) = std::fs::read(base.join("cmdline")) else {
                continue;
            };
            if !is_mcp_server(&cmdline, self_pid, pid) {
                continue;
            }
            // The kernel appends " (deleted)" to a replaced binary's link
            // target; the file still execs through /proc/<pid>/exe.
            let exe = std::fs::read_link(base.join("exe"))
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "?".into());
            let age_secs = age_secs(&base, uptime).unwrap_or(0);
            let cwd = std::fs::read_link(base.join("cwd"))
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "?".into());
            let exe_path = format!("/proc/{pid}/exe");
            let version = probe(Path::new(&exe_path), "--version", deadline).and_then(|o| parse_version(&o));
            let schema = probe(Path::new(&exe_path), "schema", deadline).and_then(|o| parse_schema(&o));
            rows.push(StaleServer {
                pid,
                exe,
                age_secs,
                cwd,
                version,
                schema,
            });
        }
        rows.sort_by_key(|r| r.pid);
        Ok(rows)
    }

    fn uptime_secs() -> anyhow::Result<u64> {
        let s = std::fs::read_to_string("/proc/uptime")?;
        let first = s
            .split_whitespace()
            .next()
            .unwrap_or("0")
            .parse::<f64>()
            .unwrap_or(0.0);
        Ok(first as u64)
    }

    /// Seconds since the process started, from field 22 of `/proc/<pid>/stat`
    /// (starttime in clock ticks since boot). The comm field can contain
    /// spaces and parentheses, so cut after the last ')'.
    fn age_secs(base: &Path, uptime: f64) -> Option<u64> {
        let stat = std::fs::read_to_string(base.join("stat")).ok()?;
        let after = &stat[stat.rfind(')')? + 2..];
        let starttime = after.split_whitespace().nth(19)?.parse::<f64>().ok()?;
        Some((uptime - starttime / USER_HZ).max(0.0) as u64)
    }

    /// Run a probe binary with nothing of this environment: an empty HOME
    /// (no fleet.toml, so an old build's unknown-subcommand fallback — usage
    /// plus `fleetd status` — bails with "config required" before touching a
    /// host), an empty cwd, no stdin, a deadline after which it is killed.
    fn probe(exe: &Path, arg: &str, deadline: Duration) -> Option<String> {
        let empty = std::env::temp_dir().join("fleetd-mcp-stale-probe");
        std::fs::create_dir_all(&empty).ok()?;
        let mut child = Command::new(exe)
            .arg(arg)
            .env_clear()
            .env("HOME", &empty)
            .current_dir(&empty)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
            if started.elapsed() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut out = String::new();
        if let Some(mut s) = child.stdout.take() {
            let _ = s.read_to_string(&mut out);
        }
        Some(out)
    }
}

#[cfg(target_os = "linux")]
pub use linux::scan;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_by_schema_distance() {
        assert_eq!(verdict(Some(12), 13), "STALE");
        assert_eq!(verdict(Some(13), 13), "current");
        assert_eq!(verdict(Some(14), 13), "current");
        assert_eq!(verdict(None, 13), "unknown");
    }

    #[test]
    fn parses_probe_answers() {
        assert_eq!(
            parse_version("fleetd 0.1.0+g8e4d93d\n").as_deref(),
            Some("0.1.0+g8e4d93d")
        );
        assert_eq!(parse_version("fleetd: dispatch <task> | status …\nError: config required"), None);
        assert_eq!(parse_schema("13\n"), Some(13));
        // An old build's unknown-subcommand fallback prints usage + status.
        assert_eq!(parse_schema("fleetd: dispatch …\nHOST RUNNING\nError: config required\n"), None);
    }

    #[test]
    fn mcp_server_processes_are_picked_by_argv_not_by_name_alone() {
        let pid = 4242u32;
        let cmdline = |parts: &[&str]| {
            let mut v = Vec::new();
            for p in parts {
                v.extend_from_slice(p.as_bytes());
                v.push(0);
            }
            v
        };
        assert!(is_mcp_server(&cmdline(&["/home/cui/workspaces/fleetd/target/release/fleetd", "mcp"]), 1, pid));
        assert!(is_mcp_server(&cmdline(&["/home/cui/.fleetd/fleetd", "mcp"]), 1, pid));
        // A serve, another program named similarly, and the scanner itself are not servers.
        assert!(!is_mcp_server(&cmdline(&["/x/fleetd", "serve", "--port", "3790"]), 1, pid));
        assert!(!is_mcp_server(&cmdline(&["/x/fleetd-mcp", "mcp"]), 1, pid));
        assert!(!is_mcp_server(&cmdline(&["/x/fleetd", "mcp"]), pid, pid));
        assert!(!is_mcp_server(&[], 1, pid));
    }

    #[test]
    fn stale_error_text_names_both_schemas_and_the_reconnect() {
        use anyhow::Context as _;
        let e = anyhow::Error::new(store::ledger::SchemaNewer {
            current: 13,
            supported: 12,
        })
        .context("migrate ledger /x/ledger.db");
        let t = crate::mcp_server::ledger_error_text(&e);
        assert!(t.starts_with("migrate ledger /x/ledger.db"), "{t}");
        assert!(t.contains("built for schema v12") && t.contains("cannot read v13"), "{t}");
        assert!(t.contains("reconnect"), "{t}");
        // Any other failure prints as before, no hint.
        assert_eq!(
            crate::mcp_server::ledger_error_text(&anyhow::anyhow!("disk full")),
            "disk full"
        );
    }

    #[test]
    fn render_orders_stale_first_and_names_the_exit_code() {
        let rows = vec![
            StaleServer {
                pid: 3,
                exe: "/a/fleetd (deleted)".into(),
                age_secs: 7_200,
                cwd: "/w/cage".into(),
                version: Some("0.1.0+g1b216f1".into()),
                schema: Some(12),
            },
            StaleServer {
                pid: 4,
                exe: "/a/fleetd".into(),
                age_secs: 30,
                cwd: "/w/kode".into(),
                version: Some("0.1.0+g8e4d93d".into()),
                schema: Some(13),
            },
            StaleServer {
                pid: 5,
                exe: "/a/fleetd (deleted)".into(),
                age_secs: 90,
                cwd: "/w/falcon".into(),
                version: None,
                schema: None,
            },
        ];
        let out = render(&rows, 13, "0.1.0+gdeadbee");
        let stale_pos = out.find("STALE").unwrap();
        let unknown_pos = out.find("unknown  ").unwrap();
        let current_pos = out.rfind("current").unwrap();
        assert!(stale_pos < unknown_pos && unknown_pos < current_pos, "{out}");
        // Column layout: pid 8, schema 7, version 22, age 9, verdict 8.
        let row = |pid: &str, schema: &str, version: &str, age: &str, verdict: &str, cwd: &str| {
            format!(
                "{pid:>8}  {schema:<7} {version:<22} {age:>9}  {verdict:<8} {cwd}  ",
                pid = pid,
                schema = schema,
                version = version,
                age = age,
                verdict = verdict,
                cwd = cwd
            )
        };
        assert!(out.contains(&row("3", "12", "0.1.0+g1b216f1", "2h", "STALE", "/w/cage")), "{out}");
        assert!(out.contains(&format!("{}/a/fleetd (deleted)\n", row("3", "12", "0.1.0+g1b216f1", "2h", "STALE", "/w/cage"))), "{out}");
        assert!(out.contains(&row("5", "?", "?", "1m", "unknown", "/w/falcon")), "{out}");
        assert!(out.contains(&row("4", "13", "0.1.0+g8e4d93d", "0m", "current", "/w/kode")), "{out}");
        assert!(out.contains("1 stale, 1 unknown"), "{out}");
        assert!(out.ends_with("exit 1\n"));
        assert!(has_stale(&rows, 13));
        assert!(!has_stale(&rows[1..], 13));
        let clean = render(&rows[1..], 13, "0.1.0+gdeadbee");
        assert!(clean.ends_with("exit 0\n"), "{clean}");
    }
}
