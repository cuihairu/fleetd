//! TOOLENV-001: recorded toolchain scans per host.
//!
//! One row per (host, tool): version, path, and a free-form detail string.
//! Written by the `toolenv` binary after running the per-OS scanner over the
//! hostexec face; read by anything that needs to answer "does this node have
//! DevEco/Node/Python and which version" without probing the machine again.

use anyhow::{Context, Result};
use rusqlite::{params, Connection};

/// One tool the scanner found (or recorded as missing with an empty version).
#[derive(Debug, Clone)]
pub struct ToolRecord {
    pub tool: String,
    pub version: String,
    pub path: String,
    pub detail: String,
}

/// Upsert the full scan result for one host in a single transaction: every
/// row for the host is replaced, so a re-scan drops tools that vanished.
pub fn store_scan(c: &Connection, host: &str, tools: &[ToolRecord]) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let tx = c.unchecked_transaction()?;
    tx.execute("DELETE FROM tool_env WHERE host = ?1", params![host])?;
    for t in tools {
        tx.execute(
            "INSERT INTO tool_env (host, tool, version, path, detail, scanned_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![host, t.tool, t.version, t.path, t.detail, now],
        )
        .with_context(|| format!("insert tool_env row for {} / {}", host, t.tool))?;
    }
    tx.commit()?;
    Ok(())
}

/// Read back one host's records, tool name ascending. Empty = never scanned.
pub fn list_host(c: &Connection, host: &str) -> Result<Vec<(i64, ToolRecord)>> {
    let mut st = c.prepare(
        "SELECT scanned_at, tool, version, path, detail
         FROM tool_env WHERE host = ?1 ORDER BY tool",
    )?;
    let rows = st
        .query_map(params![host], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                ToolRecord {
                    tool: r.get(1)?,
                    version: r.get(2)?,
                    path: r.get(3)?,
                    detail: r.get(4)?,
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Parse the scanner's `KEY|version|path|detail` lines into records. Blank
/// lines and anything without three pipes are skipped (the scanner's stderr
/// noise must never become a bogus row).
pub fn parse_scan_output(out: &str) -> Vec<ToolRecord> {
    let mut tools = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 4 || parts[0].trim().is_empty() {
            continue;
        }
        tools.push(ToolRecord {
            tool: parts[0].trim().to_string(),
            version: parts[1].trim().to_string(),
            path: parts[2].trim().to_string(),
            detail: parts[3..].join("|").trim().to_string(),
        });
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pipe_rows_and_skips_noise() {
        let out = "node|v22.1.0|C:\\node\\node.exe|bundled with scoop\n\
                   deveco|6.0.1|D:\\Program Files\\Huawei\\DevEco Studio|hdc 5.0.13\n\
                   \nnoise line without pipes\n|also|bad|shape";
        let rows = parse_scan_output(out);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tool, "node");
        assert_eq!(rows[1].version, "6.0.1");
        assert_eq!(rows[1].detail, "hdc 5.0.13");
    }

    #[test]
    fn detail_may_contain_pipes() {
        let rows = parse_scan_output("t|1|/p|a|b|c");
        assert_eq!(rows[0].detail, "a|b|c");
    }
}