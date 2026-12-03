//! Source analysis (PM-001 ②) and switching (③).
//!
//! One row per manager: what source it uses RIGHT NOW, whether that
//! source is a mirror (anything off the vendor's own endpoints), and a
//! one-shot latency (HEAD, 3s cap) measured FROM the host — the host's
//! own network position is the fact being reported, not ours.

use crate::detect::PkgMgr;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PkgSource {
    pub mgr: String,
    pub current_source: String,
    pub is_mirror: bool,
    pub latency_ms: Option<u64>,
}

/// Vendor-official endpoints per manager. Anything else = mirror.
/// brew's official source is "no env override set".
fn official(mgr: &str) -> &'static [&'static str] {
    match mgr {
        "npm" | "pnpm" => &["registry.npmjs.org"],
        "pip" | "uv" => &["pypi.org", "files.pythonhosted.org"],
        "cargo" => &["crates.io", "static.crates.io", "index.crates.io"],
        "winget" => &["winget.microsoft.com", "cdn.winget.microsoft.com"],
        "scoop" => &["main", "extras", "versions", "nirsoft", "php", "nerd-fonts", "nonportable", "java", "games"],
        "brew" => &["official-default"],
        "apt" => &[
            "archive.ubuntu.com",
            "security.ubuntu.com",
            "mirrors.ubuntu.com",
            "old-releases.ubuntu.com",
            "deb.debian.org",
            "security.debian.org",
        ],
        _ => &[],
    }
}

/// Classify a source string: mirror = NOT matching any official endpoint.
/// Whitespace-separated sources (scoop bucket lists) classify per token:
/// one non-official bucket makes the whole row a mirror.
pub fn is_mirror(mgr: &str, source: &str) -> bool {
    let s = source.trim();
    if s.is_empty() {
        return false;
    }
    let off = official(mgr);
    if off.is_empty() {
        return false; // unknown manager: report, don't guess
    }
    let hit = |tok: &str| off.iter().any(|o| tok.contains(o));
    if s.split_whitespace().count() > 1 {
        !s.split_whitespace().all(hit)
    } else {
        !hit(s)
    }
}

/// The read command per (os, manager): prints the current source config.
/// npm/pnpm/pip/scoop/winget all have cmd-compatible CLIs, so those work
/// on windows without any payload wrapping.
pub fn read_cmd(os: &str, mgr: &str) -> Option<String> {
    let cmd = match mgr {
        "npm" => "npm config get registry".into(),
        "pnpm" => "pnpm config get registry".into(),
        "pip" => {
            if os == "windows" {
                "pip config list 2>NUL".into()
            } else {
                "pip config list 2>/dev/null".into()
            }
        }
        "uv" => {
            // uv honors pip-style config; env override first (task book:
            // pip/uv share the index-url face)
            if os == "windows" {
                "echo UV_INDEX_URL=%UV_INDEX_URL%& pip config list 2>NUL".into()
            } else {
                "printf 'UV_INDEX_URL=%s\\n' \"${UV_INDEX_URL:-${PIP_INDEX_URL:-}}\"; pip config list 2>/dev/null".into()
            }
        }
        "cargo" => {
            if os == "windows" {
                "type %USERPROFILE%\\.cargo\\config.toml 2>NUL".into()
            } else {
                "cat \"$HOME/.cargo/config.toml\" \"$HOME/.cargo/config\" 2>/dev/null".into()
            }
        }
        "scoop" => "scoop bucket list".into(),
        // NB: `source list` on winget 1.29 rejects --accept-source-agreements
        // ("unrecognized parameter name", exit 2) — that flag belongs to other
        // subcommands; the plain form lists without interaction.
        "winget" => "winget source list".into(),
        "brew" => {
            "printf 'API=%s\\nBOTTLE=%s\\n' \"${HOMEBREW_API_DOMAIN:-}\" \"${HOMEBREW_BOTTLE_DOMAIN:-}\"".into()
        }
        "apt" => {
            "grep -h ^deb /etc/apt/sources.list /etc/apt/sources.list.d/*.list 2>/dev/null | head -n3".into()
        }
        _ => return None,
    };
    Some(cmd)
}

/// Pull the current-source string out of a read command's output. Empty =
/// manager not installed / nothing configured (reported as-is, never
/// guessed).
/// Strip ANSI SGR escape sequences (PS colors scoop/winget table output:
/// `\x1b[32;1mmain`), which would otherwise pollute token classification.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI: the introducer '[' (0x5B) is itself a legal final byte,
            // so consume it explicitly first, then swallow through the
            // real final byte (@-~) — otherwise only "ESC[" disappears
            // and the parameters ("32;1m") leak into the text.
            if chars.peek() == Some(&'[') {
                chars.next();
            }
            while let Some(&n) = chars.peek() {
                chars.next();
                if n.is_ascii() && ('@'..='~').contains(&n) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn parse_source(mgr: &str, out: &str) -> String {
    // Strip ANSI SGR sequences FIRST (PS colors scoop/winget table output,
    // so `\x1b[32;1mmain` would otherwise pollute token classification),
    // then drop lines where an undefined cmd env var stayed literal
    // (`echo X=%UNDEF%` prints the placeholder).
    let text: String = strip_ansi(out)
        .lines()
        .filter(|l| !l.contains("%UV_INDEX_URL%") && !l.contains("%PIP_INDEX_URL%"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    match mgr {
        "npm" | "pnpm" => text.lines().next().unwrap_or("").trim().to_string(),
        "pip" | "uv" => {
            // pip config list quotes values: global.index-url='https://...'
            let unquote = |v: &str| v.trim().trim_matches('\'').trim_matches('"').to_string();
            for line in text.lines() {
                let l = line.trim();
                if let Some(v) = l
                    .strip_prefix("UV_INDEX_URL=")
                    .or_else(|| l.strip_prefix("PIP_INDEX_URL="))
                {
                    if !v.trim().is_empty() {
                        return unquote(v);
                    }
                }
                if let Some((k, v)) = l.split_once('=') {
                    if k.trim().ends_with("index-url") && !v.trim().is_empty() {
                        return unquote(v);
                    }
                }
            }
            String::new()
        }
        "cargo" => {
            // [source.crates-io] replace-with = "<name>" + that source's
            // registry URL. Report the replacement; bare config = official.
            let mut replace = String::new();
            for line in text.lines() {
                let l = line.trim();
                if let Some((k, v)) = l.split_once('=') {
                    if k.trim() == "replace-with" {
                        replace = v.trim().trim_matches('"').to_string();
                    }
                }
            }
            if replace.is_empty() {
                if text.is_empty() {
                    String::new()
                } else {
                    "crates.io".into()
                }
            } else {
                // find the named source's registry url (any line with
                // registry = under any [source.X] that matches, or the
                // sparse index url inside the same block)
                let mut url = String::new();
                let mut in_block = false;
                for line in text.lines() {
                    let l = line.trim();
                    if l.starts_with('[') && l.ends_with(']') {
                        in_block = l
                            .trim_start_matches('[')
                            .trim_end_matches(']')
                            .split('.')
                            .last()
                            .map(|n| n.trim() == replace)
                            .unwrap_or(false);
                        continue;
                    }
                    if in_block {
                        if let Some((k, v)) = l.split_once('=') {
                            if k.trim() == "registry" || k.trim() == "index" {
                                url = v.trim().trim_matches('"').to_string();
                            }
                        }
                    }
                }
                if url.is_empty() {
                    format!("replace-with: {replace}")
                } else {
                    url
                }
            }
        }
        "scoop" => {
            // `scoop bucket list` rows: header line ("Name  Source"),
            // then "main  https://github.com/ScoopInstaller/Main" — report
            // bucket names (first column), space-joined
            let mut buckets = Vec::new();
            for line in text.lines() {
                let mut it = line.split_whitespace();
                let name = it.next().unwrap_or("");
                if name.is_empty() || name == "Name" {
                    continue; // blank + header rows
                }
                // dashed header underline ("---- ----") and ssh transport
                // warnings ("** WARNING: ...") are not bucket rows
                if name.chars().all(|c| c == '-') || name.starts_with("**") {
                    continue;
                }
                buckets.push(name.to_string());
            }
            buckets.join(" ")
        }
        "winget" => {
            // source list rows: "msstore https://storeedgefd..." /
            // "winget https://cdn.winget.microsoft.com/cache". The winget
            // channel is the one installs actually use — prefer it.
            let mut first_url = String::new();
            for line in text.lines() {
                let mut it = line.split_whitespace();
                let name = it.next().unwrap_or("");
                for part in it {
                    if part.starts_with("https://") {
                        if name == "winget" {
                            return part.to_string();
                        }
                        if first_url.is_empty() {
                            first_url = part.to_string();
                        }
                    }
                }
            }
            first_url
        }
        "brew" => {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("API=") {
                    if !v.trim().is_empty() {
                        return v.trim().to_string();
                    }
                }
            }
            // no env override: vendor default. Distinguish "configured
            // nothing" from "read failed" — empty text is the latter.
            if text.is_empty() {
                String::new()
            } else {
                "official-default".into()
            }
        }
        "apt" => {
            // first deb line's URI. deb822 one-line style puts options
            // before the URI: `deb [arch=amd64 signed-by=...] <uri> suite`
            for line in text.lines() {
                let mut it = line.split_whitespace();
                if it.next() == Some("deb") {
                    for tok in it {
                        if tok.starts_with('[') {
                            continue; // options block
                        }
                        if tok.contains("://") {
                            return tok.to_string();
                        }
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

/// A URL to measure latency against, derived from the reported source.
fn probe_url(mgr: &str, source: &str) -> Option<String> {
    // the display suffix would make curl probe a URL with spaces
    let s = source
        .trim()
        .trim_end_matches(" (official default)")
        .trim();
    if s.is_empty() || s == "official-default" {
        return None;
    }
    if s.starts_with("http://") || s.starts_with("https://") {
        return Some(s.to_string());
    }
    // bare hostnames (npm prints https URLs; pip may print bare hosts)
    match mgr {
        "npm" | "pnpm" => Some(format!("https://{s}")),
        _ => None,
    }
}

/// One-shot HEAD latency FROM the host, 3s cap. curl ships with Windows
/// 10 1803+ (curl.exe) so both OSes use it; a missing curl yields None
/// (latency is optional telemetry, never a hard failure). The -w value
/// stays UNQUOTED on windows: cmd passes single quotes through literally,
/// so `-w '%{time_total}'` would make curl echo the quotes and the parse
/// would lose the number.
pub fn latency_cmd(os: &str, url: &str) -> String {
    let sink = if os == "windows" { "NUL" } else { "/dev/null" };
    let w = if os == "windows" {
        "%{time_total}"
    } else {
        "'%{time_total}'"
    };
    format!("curl -s -o {sink} -I --max-time 3 -w {w} \"{url}\"")
}

pub fn parse_latency(out: &str) -> Option<u64> {
    // ssh merges stderr ahead of stdout (transport warnings land in the
    // combined stream), so scan from the tail for the line that actually
    // parses as a number — never trust the last line blindly.
    out.lines()
        .rev()
        .find_map(|l| l.trim().parse::<f64>().ok())
        .map(|t| (t * 1000.0).round() as u64)
}

/// The source a manager uses when no config overrides it. An INSTALLED
/// manager with no config file is on the vendor default — that is a fact
/// worth reporting, not a skip (cargo with no ~/.cargo/config.toml is on
/// crates.io; pip with no pip.conf is on pypi.org).
fn vendor_default(mgr: &str) -> Option<&'static str> {
    match mgr {
        "cargo" => Some("crates.io (official default)"),
        "pip" | "uv" => Some("https://pypi.org/simple (official default)"),
        _ => None,
    }
}

/// Source report for one host: read → parse → classify → latency.
/// Managers without a read command or not installed are skipped.
pub fn source_report(
    os: &str,
    mgrs: &[PkgMgr],
    run: impl Fn(&str) -> Result<String, String>,
) -> Vec<PkgSource> {
    let mut out = Vec::new();
    for m in mgrs.iter().filter(|m| m.present) {
        let Some(cmd) = read_cmd(os, &m.name) else {
            continue;
        };
        let text = run(&cmd).unwrap_or_default();
        let mut source = parse_source(&m.name, &text);
        if source.is_empty() {
            // no config on disk = vendor default for managers that have
            // one; otherwise not installed after all — skip, do not
            // fabricate a source
            match vendor_default(&m.name) {
                Some(d) => source = d.to_string(),
                None => continue,
            }
        }
        let latency_ms = probe_url(&m.name, &source)
            .and_then(|u| run(&latency_cmd(os, &u)).ok())
            .and_then(|t| parse_latency(&t));
        // classify the bare source — the "(official default)" display
        // suffix would break token-level bucket classification
        let classify = source.trim_end_matches(" (official default)");
        out.push(PkgSource {
            mgr: m.name.clone(),
            current_source: source.clone(),
            is_mirror: is_mirror(&m.name, classify),
            latency_ms,
        });
    }
    out
}

/// Read multiple hosts' reports at once (CLI face helper).
pub fn read_sources(
    hosts: &[(String, String)], // (host, os)
    mgrs_by_host: &[(String, Vec<PkgMgr>)],
    run: impl Fn(&str, &str) -> Result<String, String>,
) -> Vec<(String, Vec<PkgSource>)> {
    hosts
        .iter()
        .filter_map(|(host, os)| {
            let mgrs = mgrs_by_host
                .iter()
                .find(|(h, _)| h == host)
                .map(|(_, m)| m.clone())?;
            let report = source_report(os, &mgrs, |cmd| run(host, cmd));
            Some((host.clone(), report))
        })
        .collect()
}

// --- set-source (③) ------------------------------------------------------

/// One built-in mirror or official restore target. `config` is the
/// manager-specific config VALUE (URL / env pair) — the apply command is
/// derived per manager in `set_source`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mirror {
    pub name: &'static str,
    pub kind: MirrorKind,
    /// url for registry-style managers
    pub url: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorKind {
    /// registry URL switch (npm/pnpm/pip/uv/apt)
    Url,
    /// cargo source replacement snippet
    CargoSnippet,
    /// env exports into the shell profile (brew)
    ProfileEnv(&'static [(&'static str, &'static str)]),
    /// winget/scoop: no China mirror exists; the supported switch is
    /// resetting to the vendor source (the official-source reset method)
    VendorReset,
}

/// Built-in catalog (China acceleration). `official` is always present so
/// `set-source <mgr> official --restore`-style resets have a named target.
pub fn catalog(mgr: &str) -> &'static [Mirror] {
    match mgr {
        "npm" | "pnpm" => &[
            Mirror { name: "npmmirror", kind: MirrorKind::Url, url: "https://registry.npmmirror.com" },
            Mirror { name: "official", kind: MirrorKind::Url, url: "https://registry.npmjs.org" },
        ],
        "pip" | "uv" => &[
            Mirror { name: "tsinghua", kind: MirrorKind::Url, url: "https://pypi.tuna.tsinghua.edu.cn/simple" },
            Mirror { name: "aliyun", kind: MirrorKind::Url, url: "https://mirrors.aliyun.com/pypi/simple/" },
            Mirror { name: "official", kind: MirrorKind::Url, url: "https://pypi.org/simple" },
        ],
        "cargo" => &[
            Mirror { name: "rsproxy", kind: MirrorKind::CargoSnippet, url: "https://rsproxy.cn" },
            Mirror { name: "official", kind: MirrorKind::CargoSnippet, url: "https://crates.io" },
        ],
        "brew" => &[
            Mirror { name: "tsinghua", kind: MirrorKind::ProfileEnv(&[
                ("HOMEBREW_API_DOMAIN", "https://mirrors.tuna.tsinghua.edu.cn/homebrew-bottles/api"),
                ("HOMEBREW_BOTTLE_DOMAIN", "https://mirrors.tuna.tsinghua.edu.cn/homebrew-bottles/bottles"),
            ]), url: "" },
            Mirror { name: "ustc", kind: MirrorKind::ProfileEnv(&[
                ("HOMEBREW_API_DOMAIN", "https://mirrors.ustc.edu.cn/homebrew-bottles/api"),
                ("HOMEBREW_BOTTLE_DOMAIN", "https://mirrors.ustc.edu.cn/homebrew-bottles/bottles"),
            ]), url: "" },
            Mirror { name: "official", kind: MirrorKind::VendorReset, url: "" },
        ],
        "winget" => &[
            Mirror { name: "official", kind: MirrorKind::VendorReset, url: "https://cdn.winget.microsoft.com/msstore" },
        ],
        "scoop" => &[
            Mirror { name: "official", kind: MirrorKind::VendorReset, url: "https://github.com/ScoopInstaller/Main" },
        ],
        "apt" => &[
            Mirror { name: "tsinghua", kind: MirrorKind::Url, url: "https://mirrors.tuna.tsinghua.edu.cn/ubuntu" },
            Mirror { name: "aliyun", kind: MirrorKind::Url, url: "https://mirrors.aliyun.com/ubuntu" },
            Mirror { name: "official", kind: MirrorKind::Url, url: "http://archive.ubuntu.com/ubuntu" },
        ],
        _ => &[],
    }
}

pub fn find_mirror(mgr: &str, name: &str) -> Option<&'static Mirror> {
    catalog(mgr).iter().find(|m| m.name == name)
}

/// The config file whose timestamped copy backs `--restore`
/// (None = state lives inside the manager, not a file: backed up as a
/// state dump instead — see setsource.rs).
pub fn config_file(mgr: &str, os: &str) -> Option<String> {
    match mgr {
        "npm" | "pnpm" => Some("~/.npmrc".into()),
        "pip" | "uv" => {
            if os == "windows" {
                Some("%APPDATA%\\pip\\pip.ini".into())
            } else {
                Some("~/.config/pip/pip.conf".into())
            }
        }
        "cargo" => Some("~/.cargo/config.toml".into()),
        "apt" => Some("/etc/apt/sources.list".into()),
        // brew writes the shell profile; scoop/winget keep internal state
        "brew" | "scoop" | "winget" => None,
        _ => None,
    }
}

/// The apply command for a mirror switch (backup runs separately, before
/// this, so a failed apply never loses the original).
pub fn set_source(os: &str, mgr: &str, mirror: &Mirror) -> Result<Vec<String>, String> {
    if catalog(mgr).is_empty() {
        return Err(format!("{mgr}: no built-in mirror catalog (only known managers switch)"));
    }
    let cmds = match (mgr, mirror.kind) {
        ("npm" | "pnpm", MirrorKind::Url) => {
            vec![format!("{} config set registry {}", mgr, mirror.url)]
        }
        ("pip" | "uv", MirrorKind::Url) => {
            vec![format!("pip config set global.index-url {}", mirror.url)]
        }
        ("cargo", MirrorKind::CargoSnippet) => {
            let body = if mirror.name == "official" {
                // empty replacement table = vendor default; write nothing
                "// fleetd: crates.io official (no replacement)\n".to_string()
            } else {
                format!(
                    "# fleetd pkgmgr mirror: {name}\n\
                     [source.crates-io]\nreplace-with = \"rsproxy-sparse\"\n\n\
                     [source.rsproxy]\nregistry = \"https://rsproxy.cn/crates.io-index\"\n\n\
                     [source.rsproxy-sparse]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n\n\
                     [registries.rsproxy]\nindex = \"https://rsproxy.cn/crates.io-index\"\n",
                    name = mirror.name
                )
            };
            vec![write_file_cmd(os, "~/.cargo/config.toml", &body)?]
        }
        ("apt", MirrorKind::Url) => {
            // needs root; sed the archive host to the mirror host
            vec![format!(
                "sudo sed -i.bak-%(date +%Y%%m%%d%%H%%M%%S) \
                 -e 's|https\\?://\\(archive\\|security\\|mirrors\\)\\.[a-z.]*ubuntu\\.com|{url}|g' /etc/apt/sources.list \
                 && sudo apt-get update -qq",
                url = mirror.url
            )]
        }
        ("brew", MirrorKind::ProfileEnv(pairs)) => {
            // idempotent: drop our block, then append the fresh one
            let mut block = String::new();
            for (k, v) in pairs {
                block.push_str(&format!("export {k}=\"{v}\"\n"));
            }
            let script = format!(
                "mkdir -p \"$HOME/.config/fleetd\"; \
                 cp \"$HOME/.zshrc\" \"$HOME/.zshrc.bak-$(date +%Y%m%d%H%M%S)\" 2>/dev/null; \
                 sed -i '/# fleetd pkgmgr brew block/,/# fleetd pkgmgr brew end/d' \"$HOME/.zshrc\" 2>/dev/null; \
                 printf '# fleetd pkgmgr brew block\\n{block}# fleetd pkgmgr brew end\\n' >> \"$HOME/.zshrc\""
            );
            vec![script]
        }
        ("brew", MirrorKind::VendorReset) => {
            vec![format!(
                "cp \"$HOME/.zshrc\" \"$HOME/.zshrc.bak-$(date +%Y%m%d%H%M%S)\" 2>/dev/null; \
                 sed -i '/# fleetd pkgmgr brew block/,/# fleetd pkgmgr brew end/d' \"$HOME/.zshrc\" 2>/dev/null"
            )]
        }
        ("winget", MirrorKind::VendorReset) => {
            vec![format!("winget source update --name winget")]
        }
        ("scoop", MirrorKind::VendorReset) => {
            vec!["scoop config aria2.enabled false".into()]
        }
        _ => {
            return Err(format!(
                "{mgr}: mirror '{}/{}' has no apply path for this manager",
                mgr, mirror.name
            ))
        }
    };
    Ok(cmds)
}

/// File write that survives every quoting layer: posix printf+b64, windows
/// PowerShell EncodedCommand (same pattern as mcp::tools configure_cmd).
fn write_file_cmd(os: &str, path: &str, body: &str) -> Result<String, String> {
    let b64 = fleetd_core::b64::base64(body.as_bytes());
    if os == "windows" {
        let rel = path.trim_start_matches("~/").replace('/', "\\");
        let script = format!(
            "$p = Join-Path $env:USERPROFILE '{rel}'; \
             $d = Split-Path -Parent $p; \
             New-Item -ItemType Directory -Force -Path $d | Out-Null; \
             [IO.File]::WriteAllBytes($p, [Convert]::FromBase64String('{b64}'))"
        );
        Ok(format!(
            "powershell -NoProfile -EncodedCommand {}",
            fleetd_core::b64::utf16le_base64(&script)
        ))
    } else {
        Ok(format!(
            "mkdir -p \"$(dirname \"{path}\")\" && printf %s {b64} | base64 --decode > \"{path}\""
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgr(n: &str) -> PkgMgr {
        PkgMgr { name: n.into(), version: "1".into(), present: true }
    }

    #[test]
    fn mirror_classification_official_vs_mirror() {
        assert!(!is_mirror("npm", "https://registry.npmjs.org/"));
        assert!(is_mirror("npm", "https://registry.npmmirror.com"));
        assert!(!is_mirror("pip", "https://pypi.org/simple"));
        assert!(is_mirror("pip", "https://pypi.tuna.tsinghua.edu.cn/simple"));
        assert!(!is_mirror("cargo", "crates.io"));
        assert!(is_mirror("cargo", "sparse+https://rsproxy.cn/index/"));
        assert!(!is_mirror("brew", "official-default"));
        assert!(is_mirror("brew", "https://mirrors.tuna.tsinghua.edu.cn/homebrew-bottles/api"));
        assert!(!is_mirror("apt", "http://archive.ubuntu.com/ubuntu"));
        assert!(is_mirror("apt", "https://mirrors.aliyun.com/ubuntu"));
        assert!(!is_mirror("scoop", "main extras"));
        assert!(is_mirror("scoop", "main extras dorado"));
        // empty = unreadable/absent: never classified as mirror
        assert!(!is_mirror("npm", ""));
    }

    #[test]
    fn parse_sources_from_real_shapes() {
        assert_eq!(parse_source("npm", "https://registry.npmjs.org/\n"), "https://registry.npmjs.org/");
        // pip config list shape
        let pip = "global.index-url='https://pypi.tuna.tsinghua.edu.cn/simple'\n";
        assert_eq!(parse_source("pip", pip), "https://pypi.tuna.tsinghua.edu.cn/simple");
        // env override wins
        let uv = "UV_INDEX_URL=https://mirrors.aliyun.com/pypi/simple/\nglobal.index-url='x'\n";
        assert_eq!(parse_source("uv", uv), "https://mirrors.aliyun.com/pypi/simple/");
        // cargo replacement
        let cargo = "[source.crates-io]\nreplace-with = \"rsproxy-sparse\"\n\n[source.rsproxy-sparse]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n";
        assert_eq!(parse_source("cargo", cargo), "sparse+https://rsproxy.cn/index/");
        // cargo official (config exists, no replacement)
        assert_eq!(parse_source("cargo", "[net]\ngit-fetch-with-cli = true\n"), "crates.io");
        // brew defaults
        assert_eq!(parse_source("brew", "API=\nBOTTLE=\n"), "official-default");
        // winget source list: the winget channel wins over msstore
        let wg = "\nName   URL\nmsstore https://storeedgefd.dsx.mp.microsoft.com/v9.0\nwinget  https://cdn.winget.microsoft.com/cache\n";
        assert_eq!(parse_source("winget", wg), "https://cdn.winget.microsoft.com/cache");
        // apt first deb line
        assert_eq!(
            parse_source("apt", "deb http://archive.ubuntu.com/ubuntu noble main\ndeb-src x\n"),
            "http://archive.ubuntu.com/ubuntu"
        );
        // apt deb822 one-line style: options precede the URI
        assert_eq!(
            parse_source(
                "apt",
                "deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/ubuntu.gpg] http://archive.ubuntu.com/ubuntu noble main\n"
            ),
            "http://archive.ubuntu.com/ubuntu"
        );
        // scoop bucket names (real `scoop bucket list` leads with a header
        // and PS colors every cell)
        let sc = "\n\u{1b}[32;1mName \u{1b}[0m \u{1b}[32;1mSource\u{1b}[0m\n\u{1b}[32;1mmain \u{1b}[0m \u{1b}[32;1mhttps://github.com/ScoopInstaller/Main\u{1b}[0m\n extras x\n";
        assert_eq!(parse_source("scoop", sc), "main extras");
        // dashed underline + merged ssh warning lines are not bucket rows
        let sc2 = "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
                   ----    ----    ----\n\
                   main    https://github.com/ScoopInstaller/Main\n\
                   extras  x\n";
        assert_eq!(parse_source("scoop", sc2), "main extras");
        // undefined cmd env var stays literal — must read as unset
        assert_eq!(parse_source("uv", "UV_INDEX_URL=%UV_INDEX_URL%\n"), "");
        // windows curl latency format (unquoted -w)
        assert!(
            latency_cmd("windows", "https://x").contains("-w %{time_total}"),
            "{}",
            latency_cmd("windows", "https://x")
        );
        // ssh merges transport warnings into the stream before the number —
        // the parser must find the numeric line, not trust the tail
        assert_eq!(
            parse_latency(
                "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
                  ** This session may be vulnerable to \"store now, decrypt later\" attacks.\n\
                  0.226511"
            ),
            Some(227)
        );
        // winget 1.29 rejects --accept-source-agreements on `source list`
        assert_eq!(read_cmd("windows", "winget").as_deref(), Some("winget source list"));
        assert!(
            latency_cmd("linux", "https://x").contains("-w '%{time_total}'"),
            "{}",
            latency_cmd("linux", "https://x")
        );
        // the display suffix never rides a latency probe URL
        assert_eq!(
            probe_url("pip", "https://pypi.org/simple (official default)"),
            Some("https://pypi.org/simple".to_string())
        );
    }

    #[test]
    fn catalog_covers_task_book_mirrors() {
        let names = |m: &str| catalog(m).iter().map(|x| x.name).collect::<Vec<_>>();
        assert_eq!(names("npm"), ["npmmirror", "official"]);
        assert!(names("pip").contains(&"tsinghua") && names("pip").contains(&"aliyun"));
        assert!(names("cargo").contains(&"rsproxy"));
        assert!(names("brew").contains(&"tsinghua") && names("brew").contains(&"ustc"));
        assert_eq!(names("winget"), ["official"]);
        assert_eq!(names("scoop"), ["official"]);
    }

    #[test]
    fn set_source_npm_writes_registry() {
        let m = find_mirror("npm", "npmmirror").unwrap();
        let cmds = set_source("linux", "npm", m).unwrap();
        assert_eq!(cmds, ["npm config set registry https://registry.npmmirror.com"]);
        let win = set_source("windows", "npm", m).unwrap();
        assert_eq!(win, cmds, "npm is shell-agnostic");
    }

    #[test]
    fn set_source_pip_sets_index_url() {
        let m = find_mirror("pip", "tsinghua").unwrap();
        let cmds = set_source("linux", "pip", m).unwrap();
        assert_eq!(
            cmds,
            ["pip config set global.index-url https://pypi.tuna.tsinghua.edu.cn/simple"]
        );
    }

    #[test]
    fn set_source_cargo_snippet_rides_base64() {
        let m = find_mirror("cargo", "rsproxy").unwrap();
        for os in ["linux", "windows"] {
            let cmds = set_source(os, "cargo", m).unwrap();
            assert_eq!(cmds.len(), 1);
            let c = &cmds[0];
            if os == "windows" {
                assert!(c.starts_with("powershell -NoProfile -EncodedCommand "), "{c}");
                assert!(!c.contains('"'), "{c}");
            } else {
                assert!(c.contains("base64 --decode"), "{c}");
            }
            assert!(!c.contains("rsproxy.cn"), "body must not ride the cmdline raw: {c}");
        }
    }

    #[test]
    fn unknown_manager_refuses_to_switch() {
        let m = Mirror { name: "x", kind: MirrorKind::Url, url: "u" };
        assert!(set_source("linux", "gem", &m).is_err());
    }

    #[test]
    fn latency_cmd_uses_host_local_curl_with_3s_cap() {
        assert_eq!(
            latency_cmd("linux", "https://registry.npmmirror.com"),
            "curl -s -o /dev/null -I --max-time 3 -w '%{time_total}' \"https://registry.npmmirror.com\""
        );
        assert!(latency_cmd("windows", "https://x").contains("-o NUL"));
        assert_eq!(parse_latency("0.142\n"), Some(142));
        assert_eq!(parse_latency(""), None);
        assert_eq!(parse_latency("junk"), None);
    }

    #[test]
    fn source_report_via_mocked_runner() {
        let mgrs = vec![mgr("npm"), mgr("cargo"), mgr("apt"), mgr("dnf")];
        let report = source_report("linux", &mgrs, |cmd| {
            if cmd.starts_with("npm config get registry") {
                Ok("https://registry.npmmirror.com\n".into())
            } else if cmd.starts_with("grep -h") {
                // deb822 one-line style, like ubuntu 26.04 ships
                Ok("deb [arch=amd64,arm64 signed-by=/k.gpg] http://archive.ubuntu.com/ubuntu noble main\n".into())
            } else if cmd.starts_with("curl") {
                Ok("0.234\n".into())
            } else {
                Err("missing file".into()) // cargo: no config.toml; dnf absent
            }
        });
        assert_eq!(report.len(), 3);
        let npm = &report[0];
        assert_eq!(npm.mgr, "npm");
        assert!(npm.is_mirror);
        assert_eq!(npm.latency_ms, Some(234));
        // installed cargo with no config file = vendor default, not a skip
        let cargo = &report[1];
        assert_eq!(cargo.mgr, "cargo");
        assert_eq!(cargo.current_source, "crates.io (official default)");
        assert!(!cargo.is_mirror);
        let apt = &report[2];
        assert_eq!(apt.current_source, "http://archive.ubuntu.com/ubuntu");
        assert!(!apt.is_mirror);
        // dnf: absent from the report entirely
        assert!(report.iter().all(|r| r.mgr != "dnf"));
    }

    #[test]
    fn json_shape_matches_task_book() {
        let s = PkgSource {
            mgr: "npm".into(),
            current_source: "https://registry.npmmirror.com".into(),
            is_mirror: true,
            latency_ms: Some(120),
        };
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["mgr"], "npm");
        assert_eq!(j["current_source"], "https://registry.npmmirror.com");
        assert_eq!(j["is_mirror"], true);
        assert_eq!(j["latency_ms"], 120);
    }
}
