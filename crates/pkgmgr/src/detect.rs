//! Detection layer (PM-001 ①).
//!
//! Reuse first: the probe plane already enumerates `pkg:<mgr>` facts on
//! every host (crates/probe/src/discover.rs DISCOVER_SH/DISCOVER_PS1 sweep
//! `for pkg in apt dnf ...`) and stores them as resource rows
//! (kind=tool, name="pkg:winget", detail=version). `from_rows` reads that
//! face — no remote traffic, same data every other resource consumer sees.
//!
//! The per-OS EXPECTED lists are the task-book catalogs: what a host of
//! this os *would* carry. A manager missing from the probe rows is
//! reported `present=false` so listing every expected item is verifiable
//! against the expected set, not just against what happened to be found.

use serde::{Deserialize, Serialize};

/// Per-OS manager catalog (PM-001 task book, 2026-12-03). Order is the
/// report order.
pub fn expected(os: &str) -> &'static [&'static str] {
    match os {
        "windows" => &[
            "winget", "scoop", "choco", "npm", "pnpm", "cargo", "pip", "uv", "vcpkg",
        ],
        "macos" => &["brew", "npm", "pnpm", "cargo", "pip"],
        // linux and anything unlisted (posix default)
        _ => &["apt", "dnf", "pacman", "pip", "uv", "npm", "pnpm", "cargo"],
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkgMgr {
    pub name: String,
    pub version: String,
    pub present: bool,
}

/// Map probe resource rows (`(name, detail)` with name = "pkg:<mgr>")
/// onto the expected catalog. Managers beyond the catalog the probe found
/// anyway (yarn, gem, snap, ...) are appended sorted — the probe face is
/// the source of truth for what exists; the catalog only fixes the order.
pub fn from_rows(os: &str, rows: &[(String, String)]) -> Vec<PkgMgr> {
    let found = |n: &str| {
        rows.iter()
            .find(|(name, _)| name.trim_start_matches("pkg:") == n)
            .map(|(_, v)| v.clone())
    };
    let mut out: Vec<PkgMgr> = expected(os)
        .iter()
        .map(|n| match found(n) {
            Some(v) => PkgMgr {
                name: (*n).into(),
                version: v,
                present: true,
            },
            None => PkgMgr {
                name: (*n).into(),
                version: String::new(),
                present: false,
            },
        })
        .collect();
    let mut extras: Vec<PkgMgr> = rows
        .iter()
        .filter(|(name, _)| {
            let mgr = name.trim_start_matches("pkg:");
            !expected(os).contains(&mgr)
        })
        .map(|(name, v)| PkgMgr {
            name: name.trim_start_matches("pkg:").to_string(),
            version: v.clone(),
            present: true,
        })
        .collect();
    extras.sort_by(|a, b| a.name.cmp(&b.name));
    extras.dedup_by(|a, b| a.name == b.name);
    out.extend(extras);
    out
}

/// Fresh sweep (one round trip): the probe's own pkg line, re-run alone.
/// Output contract is `PKG\t<name>\t<version>` per present manager — the
/// same `command -v` + `--version` probe::discover uses, so detection can
/// be refreshed without a full profile probe.
pub fn sweep_cmd(os: &str) -> String {
    let list = expected(os).join(" ");
    if os == "windows" {
        let script = format!(
            "foreach ($m in @({})) {{ $c = Get-Command $m -ErrorAction SilentlyContinue; \
             if ($null -ne $c) {{ $v = ''; try {{ $v = (Invoke-Expression ($m + ' --version') 2>$null | Select-Object -First 1 | Out-String).Trim() }} catch {{}}; \
             Write-Output (\"PKG`t$m`t$v\") }} }}",
            expected(os)
                .iter()
                .map(|m| format!("'{m}'"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let _ = list; // names ride the PS array above, not a shell list
        format!(
            "powershell -NoProfile -EncodedCommand {}",
            fleetd_core::b64::utf16le_base64(&script)
        )
    } else {
        format!(
            "for m in {list}; do command -v \"$m\" >/dev/null 2>&1 || continue; \
             v=$(\"$m\" --version 2>/dev/null | head -n1); printf 'PKG\\t%s\\t%s\\n' \"$m\" \"$v\"; done"
        )
    }
}

/// Parse a sweep (or any `PKG\tname\tversion` stream) into PkgMgr rows.
pub fn parse_sweep(os: &str, out: &str) -> Vec<PkgMgr> {
    let rows: Vec<(String, String)> = out
        .lines()
        .filter_map(|l| {
            let mut it = l.split('\t');
            match (it.next(), it.next(), it.next()) {
                (Some("PKG"), Some(n), Some(v)) => {
                    Some((format!("pkg:{n}"), v.trim().to_string()))
                }
                _ => None,
            }
        })
        .collect();
    from_rows(os, &rows)
}

/// Detect through a runner ("local" = direct). The runner is passed in so
/// tests can fake the host.
pub fn detect(os: &str, run: impl Fn(&str) -> Result<String, String>) -> Result<Vec<PkgMgr>, String> {
    let out = run(&sweep_cmd(os))?;
    Ok(parse_sweep(os, &out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_catalogs_match_task_book() {
        assert_eq!(
            expected("windows"),
            ["winget", "scoop", "choco", "npm", "pnpm", "cargo", "pip", "uv", "vcpkg"]
        );
        assert_eq!(
            expected("linux"),
            ["apt", "dnf", "pacman", "pip", "uv", "npm", "pnpm", "cargo"]
        );
        assert_eq!(expected("macos"), ["brew", "npm", "pnpm", "cargo", "pip"]);
        // unlisted os falls to the posix catalog
        assert_eq!(expected("plan9"), expected("linux"));
    }

    #[test]
    fn rows_map_expected_first_and_extras_append_sorted() {
        let rows = vec![
            ("pkg:npm".into(), "10.9.0".into()),
            ("pkg:apt".into(), "2.7.14".into()),
            ("pkg:yarn".into(), "1.22".into()),
            ("pkg:gem".into(), "3.4".into()),
        ];
        let got = from_rows("linux", &rows);
        let names: Vec<&str> = got.iter().map(|m| m.name.as_str()).collect();
        // expected order first, missing ones present=false, extras sorted
        assert_eq!(
            names,
            ["apt", "dnf", "pacman", "pip", "uv", "npm", "pnpm", "cargo", "gem", "yarn"]
        );
        assert_eq!(got[0].version, "2.7.14");
        assert!(got[0].present);
        assert!(!got[1].present, "dnf not installed here");
        let npm = got.iter().find(|m| m.name == "npm").unwrap();
        assert_eq!(npm.version, "10.9.0");
    }

    #[test]
    fn sweep_cmd_parses_roundtrip_posix() {
        let cmd = sweep_cmd("linux");
        assert!(cmd.starts_with("for m in apt dnf pacman"), "{cmd}");
        // runner answers a canned sweep; parse must land the same rows
        let canned = "PKG\tnpm\t10.9.0\nPKG\tapt\t2.7.14\nnoise\n";
        let got = parse_sweep("linux", canned);
        assert!(got.iter().any(|m| m.name == "npm" && m.version == "10.9.0"));
        assert!(got.iter().all(|m| m.name != "noise"));
    }

    #[test]
    fn sweep_cmd_windows_is_encoded() {
        let cmd = sweep_cmd("windows");
        assert!(
            cmd.starts_with("powershell -NoProfile -EncodedCommand "),
            "{cmd}"
        );
        assert!(!cmd.contains('"'), "no raw quotes to mangle: {cmd}");
    }

    #[test]
    fn detect_via_runner() {
        let got = detect("linux", |cmd| {
            assert!(cmd.contains("command -v"));
            Ok("PKG\tcargo\tcargo 1.83\n".into())
        })
        .unwrap();
        let cargo = got.iter().find(|m| m.name == "cargo").unwrap();
        assert_eq!(cargo.version, "cargo 1.83");
        assert!(got.iter().any(|m| m.name == "apt" && !m.present));
    }
}