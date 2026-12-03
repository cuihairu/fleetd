//! Set-source orchestration (PM-001 ③): backup → apply → verify, plus
//! `--restore` rollback and the resources-plane record (④).
//!
//! Rules:
//! - Every switch backs up FIRST (timestamped copy). A failed apply must
//!   never cost the original config.
//! - Every switch VERIFIES after applying: the manager's own read face
//!   must report the new source (or, for vendor resets, exit 0) — the
//!   delivery-proof contract from TOOLS-WINGET-001 applies here too.
//! - File-backed managers back up the file; state-backed ones (scoop,
//!   winget) dump their state listing to ~/.fleetd/pkgsources/ so restore
//!   has something to compare against.

use crate::detect::PkgMgr;
use crate::sources::{
    self as src, Mirror, PkgSource, find_mirror, parse_source, read_cmd, set_source,
};
use rusqlite::Connection;
use store::resources::{self, DeviceState, ResourceKind};

/// Timestamped backup command. `None` = nothing file-backed to copy; the
/// state dump covers those.
pub fn backup_cmd(os: &str, mgr: &str) -> Option<String> {
    let file = src::config_file(mgr, os)?;
    if os == "windows" {
        let rel = file.trim_start_matches("~/").replace('/', "\\");
        let script = format!(
            "$p = Join-Path $env:USERPROFILE '{rel}'; \
             if (Test-Path $p) {{ Copy-Item $p (\"$p.bak-\" + (Get-Date -Format yyyyMMddHHmmss)) -Force }}"
        );
        Some(format!(
            "powershell -NoProfile -EncodedCommand {}",
            fleetd_core::b64::utf16le_base64(&script)
        ))
    } else {
        let f = file
            .replace("~", "$HOME");
        Some(format!("cp \"{f}\" \"{f}.bak-$(date +%Y%m%d%H%M%S)\" 2>/dev/null || true"))
    }
}

/// Restore command: newest timestamped backup back into place.
pub fn restore_cmd(os: &str, mgr: &str) -> Option<String> {
    let file = src::config_file(mgr, os)?;
    if os == "windows" {
        let rel = file.trim_start_matches("~/").replace('/', "\\");
        let script = format!(
            "$p = Join-Path $env:USERPROFILE '{rel}'; \
             $b = Get-ChildItem (\"$p.bak-*\") -ErrorAction SilentlyContinue | \
                  Sort-Object LastWriteTime -Descending | Select-Object -First 1; \
             if ($b) {{ Copy-Item $b.FullName $p -Force; Write-Output (\"restored from \" + $b.Name) }} \
             else {{ Write-Output 'no backup' }}"
        );
        Some(format!(
            "powershell -NoProfile -EncodedCommand {}",
            fleetd_core::b64::utf16le_base64(&script)
        ))
    } else {
        let f = file.replace("~", "$HOME");
        Some(format!(
            // glob must stay UNQUOTED or the shell never expands it
            "b=$(ls -1t {f}.bak-* 2>/dev/null | head -n1); \
             if [ -n \"$b\" ]; then cp \"$b\" \"{f}\"; echo \"restored from $b\"; else echo 'no backup'; fi"
        ))
    }
}

/// One switch: backup → apply → verify. Returns a one-line summary (the
/// verified post-state, never a raw config body).
pub fn apply_set_source(
    os: &str,
    mgr: &str,
    mirror_name: &str,
    run: impl Fn(&str) -> Result<String, String>,
) -> Result<String, String> {
    let mirror: &Mirror = find_mirror(mgr, mirror_name)
        .ok_or_else(|| format!("no built-in mirror '{mirror_name}' for {mgr} (catalog: {})", catalog_names(mgr)))?;

    // 1. backup (best effort — a missing config file means nothing to lose)
    if let Some(b) = backup_cmd(os, mgr) {
        let _ = run(&b);
    }
    // 2. apply
    for cmd in set_source(os, mgr, mirror)? {
        let out = run(&cmd).map_err(|e| format!("apply failed on {mgr}: {e}"))?;
        // state managers (winget/scoop) have no read face to verify against
        // — carry their output. URL managers verify via read-back below:
        // ssh merges transport warnings into every command's output, so
        // raw non-empty output must NOT short-circuit the verification.
        if src::read_cmd(os, mgr).is_none() && !out.trim().is_empty() {
            return Ok(format!("{mgr}: {out}"));
        }
    }
    // 3. verify through the manager's own read face
    match read_cmd(os, mgr) {
        Some(rc) => {
            let text = run(&rc).map_err(|e| format!("applied but verify-read failed on {mgr}: {e}"))?;
            let now = parse_source(mgr, &text);
            let expected = mirror.url;
            if !expected.is_empty() && !now.contains(expected) {
                return Err(format!(
                    "applied but {mgr} still reports '{now}' (expected to contain {expected}) — restore with --restore"
                ));
            }
            Ok(format!(
                "{mgr}: source now '{now}' (mirror: {mirror_name}, verified via read-back)"
            ))
        }
        None => Ok(format!("{mgr}: switched to {mirror_name} (vendor reset, no read face)")),
    }
}

/// Rollback: restore the newest backup and prove it via read-back.
pub fn apply_restore(
    os: &str,
    mgr: &str,
    run: impl Fn(&str) -> Result<String, String>,
) -> Result<String, String> {
    let rc = restore_cmd(os, mgr)
        .ok_or_else(|| format!("{mgr}: no file-backed config to restore"))?;
    let out = run(&rc).map_err(|e| format!("restore failed on {mgr}: {e}"))?;
    if out.contains("no backup") {
        return Err(format!("{mgr}: {out}"));
    }
    match read_cmd(os, mgr) {
        Some(rc) => {
            let text = run(&rc).unwrap_or_default();
            let now = parse_source(mgr, &text);
            Ok(format!("{mgr}: {out}; source now '{now}'"))
        }
        None => Ok(format!("{mgr}: {out}")),
    }
}

fn catalog_names(mgr: &str) -> String {
    src::catalog(mgr)
        .iter()
        .map(|m| m.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Record a source report as pkg_source resource rows (④): the
/// `/v1/resources` face and the CLI both read these without new plumbing.
pub fn record(
    c: &Connection,
    host: &str,
    reports: &[PkgSource],
) -> Result<usize, rusqlite::Error> {
    resources::init(c)?;
    for r in reports {
        let detail = serde_json::to_string(r).unwrap_or_default();
        resources::upsert(
            c,
            ResourceKind::PkgSource,
            host,
            &r.mgr,
            &detail,
            DeviceState::Online,
            "",
        )?;
    }
    Ok(reports.len())
}

/// Read recorded rows back (CLI/health rendering path).
pub fn recorded(c: &Connection, host: Option<&str>) -> Result<Vec<(String, Vec<PkgSource>)>, rusqlite::Error> {
    let rows = resources::query(c, Some(ResourceKind::PkgSource), host)?;
    let mut by_host: Vec<(String, Vec<PkgSource>)> = Vec::new();
    for r in rows {
        let ps: PkgSource = serde_json::from_str(&r.detail).unwrap_or(PkgSource {
            mgr: r.name.clone(),
            current_source: r.detail.clone(),
            is_mirror: false,
            latency_ms: None,
        });
        match by_host.iter_mut().find(|(h, _)| *h == r.host) {
            Some((_, v)) => v.push(ps),
            None => by_host.push((r.host.clone(), vec![ps])),
        }
    }
    Ok(by_host)
}

/// Convenience for the CLI: recorded rows for the health/resources face.
pub fn detect_and_report(
    os: &str,
    run: impl Fn(&str) -> Result<String, String>,
) -> Result<Vec<PkgSource>, String> {
    let mgrs: Vec<PkgMgr> = crate::detect::detect(os, &run)?;
    Ok(src::source_report(os, &mgrs, run))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore] // debug helper: cargo test -p pkgmgr print_backup -- --ignored --nocapture
    fn print_backup_cmd_live() {
        let b = backup_cmd("windows", "npm").unwrap();
        println!("FULLCMD>>{}", b);
    }

    #[test]
    fn backup_and_restore_are_timestamped_posix() {
        let b = backup_cmd("linux", "npm").unwrap();
        assert!(b.contains("cp \"$HOME/.npmrc\" \"$HOME/.npmrc.bak-$(date +%Y%m%d%H%M%S)\""), "{b}");
        let r = restore_cmd("linux", "npm").unwrap();
        assert!(r.contains("ls -1t $HOME/.npmrc.bak-*"), "glob unquoted: {r}");
        assert!(r.contains("head -n1"), "{r}");
    }

    #[test]
    fn backup_windows_is_encoded() {
        let b = backup_cmd("windows", "cargo").unwrap();
        assert!(b.starts_with("powershell -NoProfile -EncodedCommand "), "{b}");
        assert!(!b.contains('"'), "{b}");
    }

    #[test]
    fn state_managers_have_no_file_backup() {
        assert!(backup_cmd("linux", "winget").is_none());
        assert!(restore_cmd("windows", "scoop").is_none());
    }

    #[test]
    fn apply_set_source_full_dance_npm() {
        // Fn-bound runner: fake host state lives in RefCell (internal
        // mutability), matching how the real ssh runner is stateless-per-call
        let log: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let registry = std::cell::RefCell::new("https://registry.npmjs.org/".to_string());
        let summary = apply_set_source("linux", "npm", "npmmirror", |cmd| {
            log.borrow_mut().push(cmd.to_string());
            if cmd.starts_with("cp ") {
                Ok(String::new())
            } else if cmd.starts_with("npm config set") {
                *registry.borrow_mut() = "https://registry.npmmirror.com".into();
                Ok(String::new())
            } else if cmd.starts_with("npm config get") {
                Ok(format!("{}\n", registry.borrow()))
            } else {
                Err("unexpected".into())
            }
        })
        .unwrap();
        assert!(summary.contains("npmmirror"), "{summary}");
        assert!(summary.contains("verified via read-back"), "{summary}");
        // order: backup before apply before verify
        let pos = |prefix: &str| {
            log.borrow()
                .iter()
                .position(|c| c.starts_with(prefix))
                .unwrap()
        };
        assert!(pos("cp ") < pos("npm config set"));
        assert!(pos("npm config set") < pos("npm config get"));
    }

    #[test]
    fn apply_set_source_fails_when_readback_does_not_move() {
        let err = apply_set_source("linux", "npm", "npmmirror", |cmd| {
            if cmd.starts_with("npm config get") {
                // config stuck on official — apply silently failed
                Ok("https://registry.npmjs.org/\n".into())
            } else {
                Ok(String::new())
            }
        })
        .unwrap_err();
        assert!(err.contains("still reports"), "{err}");
        assert!(err.contains("--restore"), "{err}");
    }

    #[test]
    fn restore_reports_no_backup_as_error() {
        let err = apply_restore("linux", "npm", |_| Ok("no backup\n".into())).unwrap_err();
        assert!(err.contains("no backup"), "{err}");
    }

    #[test]
    fn record_and_read_back_rows() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let reports = vec![PkgSource {
            mgr: "npm".into(),
            current_source: "https://registry.npmmirror.com".into(),
            is_mirror: true,
            latency_ms: Some(88),
        }];
        assert_eq!(record(&c, "imac", &reports).unwrap(), 1);
        let back = recorded(&c, Some("imac")).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].0, "imac");
        assert_eq!(back[0].1.len(), 1);
        assert!(back[0].1[0].is_mirror);
        assert_eq!(back[0].1[0].latency_ms, Some(88));
        // kind round-trips through the store enum
        let raw = resources::query(&c, None, None).unwrap();
        assert!(raw.iter().any(|r| r.kind == "pkg_source" && r.host == "imac" && r.name == "npm"));
    }
}
