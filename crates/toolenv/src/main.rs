//! TOOLENV-001 binary: scan a host's toolchain and record it in the ledger.
//!
//! Subcommands:
//!   list [HOST]           show recorded toolchains (all hosts, or one)
//!   scan HOST [--probe]   scan one host now and store it (--probe = just run
//!                         the scanner and print output without storing)
//!
//! The scan travels the `host ps1` / `host run` face: `scan-toolenv.ps1` for
//! Windows nodes, `scan-toolenv.sh` for Unix ones. A failed probe never
//! poisons a previous good scan, so the stored row is only replaced when a
//! probe actually returned something.

use anyhow::{bail, Context, Result};
use fleetd_core::config::{FleetConfig, Host};
use fleetd_core::hostexec::{put, run};
use rusqlite::Connection;
use store::toolenv::{list_host, parse_scan_output, store_scan};

const PS1: &str = "crates/toolenv/scripts/scan-toolenv.ps1";
const SH: &str = "crates/toolenv/scripts/scan-toolenv.sh";

fn open_ledger() -> Result<Connection> {
    store::ledger::open().context("opening ledger")
}

fn config() -> Result<FleetConfig> {
    FleetConfig::load(None).context("loading fleet config")
}

fn host_by_name(cfg: &FleetConfig, name: &str) -> Result<Host> {
    cfg.hosts
        .iter()
        .find(|h| h.name == name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("host {name} not in fleet.toml"))
}

/// Upload the right scanner for the host OS and run it, returning stdout.
fn probe(host: &Host) -> Result<String> {
    let scanner = if host.os.eq_ignore_ascii_case("windows") {
        PS1
    } else {
        SH
    };
    if !std::path::Path::new(scanner).exists() {
        bail!("scanner script missing: {scanner} (run from the repo root)");
    }
    let remote = if host.os.eq_ignore_ascii_case("windows") {
        format!(
            r"{}scan-toolenv.ps1",
            host.scratch_dir().replace('/', "\\")
        )
    } else {
        format!("{}/scan-toolenv.sh", host.workdir_or_home())
    };
    let local = std::path::PathBuf::from(scanner);
    let landed = put(host, &local, Some(remote.as_str()))?;
    let cmd = if host.os.eq_ignore_ascii_case("windows") {
        format!(
            "powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {landed}"
        )
    } else {
        format!("bash {landed}")
    };
    let out = run(host, cmd.as_str(), 120)?;
    if !out.ok() {
        bail!(
            "scanner exited {:?}:\n{}",
            out.exit_code,
            out.stdout.trim()
        );
    }
    let tools = parse_scan_output(&out.stdout);
    if tools.is_empty() {
        bail!("scan returned no tools:\n{}", out.stdout.trim());
    }
    Ok(out.stdout)
}

fn run_scan(host: &Host, dry: bool) -> Result<usize> {
    let out = probe(host)?;
    let tools = parse_scan_output(&out);
    if !dry {
        let mut c = open_ledger()?;
        store_scan(&mut c, &host.name, &tools)?;
    }
    for t in &tools {
        let v = if t.version.is_empty() { "absent".to_string() } else { t.version.clone() };
        let p = if t.path.is_empty() { "-".to_string() } else { t.path.clone() };
        println!("{}\t{:<14} {:<12} {}", host.name, t.tool, v, p);
    }
    Ok(tools.len())
}

fn run_list(host_filter: Option<&str>) -> Result<()> {
    let c = open_ledger()?;
    let sql = "SELECT DISTINCT host FROM tool_env ORDER BY host";
    let mut st = c.prepare(sql)?;
    let hosts: Vec<String> = st
        .query_map([], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if hosts.is_empty() {
        println!("no tool_env rows yet (run: fleetd-toolenv scan <HOST>)");
        return Ok(());
    }
    let mut any = false;
    for h in hosts {
        if let Some(want) = host_filter {
            if !h.eq_ignore_ascii_case(want) {
                continue;
            }
        }
        let rows = list_host(&c, &h)?;
        if rows.is_empty() {
            continue;
        }
        any = true;
        println!("=== {h} (scanned {} tools) ===", rows.len());
        for (scanned, t) in rows {
            let when = chrono::DateTime::from_timestamp(scanned, 0)
                .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default();
            let v = if t.version.is_empty() { "absent" } else { t.version.as_str() };
            println!("  {:<14} {:<12} {}", t.tool, v, when);
        }
    }
    if !any {
        println!("host {host_filter:?} has no recorded scan");
    }
    Ok(())
}

fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    match argv.get(1).map(String::as_str) {
        Some("list") => run_list(argv.get(2).map(String::as_str))?,
        Some("scan") => {
            let host_name = argv
                .get(2)
                .context("usage: fleetd-toolenv scan <HOST> [--probe]")?;
            let dry = argv.iter().any(|a| a == "--probe");
            let cfg = config()?;
            let host = host_by_name(&cfg, host_name)?;
            let n = run_scan(&host, dry)?;
            println!("{}: {} tool(s)", if dry { "probed" } else { "scanned" }, n);
        }
        _ => bail!(
            "fleetd-toolenv list [HOST] | scan <HOST> [--probe]\n\
             (TOOLENV-001) records toolchain facts per host into tool_env; \
             the OS comes from the fleet.toml [[hosts]] entry"
        ),
    }
    Ok(())
}