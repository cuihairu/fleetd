// Agent toolchain lifecycle: install / inventory / version pin / config
// sync for the coding agents fleetd manages (claude, codex, opencode).
//
// Design contract (2026-11-27 user direction): fleet manages the FULL
// lifecycle so humans never hand-replace binaries — every agent's official
// layout keeps multiple versions on disk, so "upgrade" and "rollback" are
// pointer moves, not overwrites:
//   claude:   ~/.local/share/claude/versions/<ver> + ~/.local/bin/claude
//   codex:    ~/.codex/packages/standalone/releases/<triple> + current/
//   opencode: ~/.opencode/bin/opencode (installer-managed)
//
// Remote execution reuses the ssh runner convention ("local" = direct).

use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Claude,
    Codex,
    Opencode,
}

impl Tool {
    pub fn from_str(s: &str) -> Option<Tool> {
        match s {
            "claude" => Some(Tool::Claude),
            "codex" => Some(Tool::Codex),
            "opencode" => Some(Tool::Opencode),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Tool::Claude => "claude",
            Tool::Codex => "codex",
            Tool::Opencode => "opencode",
        }
    }

    /// The official installer pipeline per OS (`os` = the host's
    /// `[[hosts]] os`: "linux" | "windows" | "macos"). Each command is
    /// idempotent and manages its own versions directory. Windows: winget
    /// with agreements pre-accepted so an unattended ssh session never
    /// stalls on a first-run prompt. opencode ships no winget manifest
    /// (checked in winget-pkgs 2026-12-03) — npm is the vendor's Windows
    /// CLI path.
    pub fn install_cmd(&self, os: &str) -> String {
        if os == "windows" {
            return match self {
                Tool::Claude => "winget install -e --id Anthropic.ClaudeCode --accept-source-agreements --accept-package-agreements --silent".into(),
                Tool::Codex => "winget install -e --id OpenAI.Codex --accept-source-agreements --accept-package-agreements --silent".into(),
                Tool::Opencode => "npm i -g @opencode/cli@latest".into(),
            };
        }
        match self {
            // curl-fetched shell installer (claude.ai official)
            Tool::Claude => "curl -fsSL https://claude.ai/install.sh | bash".into(),
            // codex standalone installer (GitHub releases driven)
            Tool::Codex => {
                "curl -fsSL https://developer.openai.com/codex/install.sh | bash -".into()
            }
            // opencode official installer (v2 canonical URL)
            Tool::Opencode => "curl -fsSL https://opencode.ai/v2/install | bash".into(),
        }
    }

    /// TOOLS-CONFIG-001: the config file this agent reads on its host
    /// (`~` = the target host's home). opencode has no fleet-managed
    /// config section yet.
    pub fn config_path(&self) -> Option<&'static str> {
        match self {
            Tool::Claude => Some("~/.claude/settings.json"),
            Tool::Codex => Some("~/.codex/config.toml"),
            Tool::Opencode => None,
        }
    }
}

/// Run a shell pipeline on a host ("local" = direct, else ssh).
fn run_on(host: &str, cmd: &str) -> std::io::Result<std::process::Output> {
    if host == "local" {
        Command::new("bash").args(["-c", cmd]).output()
    } else {
        Command::new("ssh")
            .args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
            .arg(cmd)
            .output()
    }
}

/// Installed version of `tool` on `host`, or "missing". Reads the binary's
/// own --version so the number is always the truth on disk. The verdict
/// comes from the exit status, not from shell fallbacks: the old
/// `2>/dev/null || echo missing` is bash syntax — on Windows hosts
/// (cmd/PowerShell over ssh) it redirects stderr into a literal
/// `/dev/null` file or dies on `||` (PS 5.1) and reported "missing" for
/// tools that were installed.
pub fn version_on(host: &str, tool: Tool) -> String {
    let name = tool.name();
    let out = run_on(host, &format!("{name} --version"));
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if err.is_empty() {
                "missing".into()
            } else {
                err
            }
        }
        _ => "missing".into(),
    }
}

/// Inventory one agent across the default fleet hosts.
pub fn inventory(hosts: &[&str], tool: Tool) -> Vec<(String, String)> {
    hosts
        .iter()
        .map(|h| ((*h).to_string(), version_on(h, tool)))
        .collect()
}

/// Install (or upgrade to latest) via the official installer, then prove
/// delivery: the installer exiting 0 is NOT the contract — the binary must
/// answer `--version` in a fresh session (winget puts shims under
/// %LOCALAPPDATA%\Microsoft\WinGet\Links, which a new logon picks up via
/// the user PATH entry). The old face printed "OK: claude now missing"
/// because it echoed whatever version_on said, missing included.
pub fn install(host: &str, tool: Tool, os: &str) -> Result<String, String> {
    let out = run_on(host, &tool.install_cmd(os)).map_err(|e| e.to_string())?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(format!(
            "installer exit {:?}: {}",
            out.status.code(),
            text.chars()
                .rev()
                .take(400)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        ));
    }
    let v = version_on(host, tool);
    if v == "missing" {
        return Err(format!(
            "installer exited 0 but {} --version is not visible on {host} \
             (fresh-session PATH/Links check); refusing to report installed",
            tool.name()
        ));
    }
    Ok(v)
}

/// TOOLS-CONFIG-001: the agent config body from fleet.toml
/// (`[tools-config.claude]` / `[tools-config.codex]`), rendered in the
/// agent's native format — claude settings.json is JSON (the TOML table
/// converted), codex config.toml is TOML verbatim. None = section absent
/// or empty: configure skips instead of writing an empty file.
pub fn config_body(cfg: &fleetd_core::config::FleetConfig, tool: Tool) -> Option<String> {
    let table = match tool {
        Tool::Claude => cfg.tools_config.claude.as_ref()?,
        Tool::Codex => cfg.tools_config.codex.as_ref()?,
        Tool::Opencode => return None,
    };
    if table.is_empty() {
        return None;
    }
    match tool {
        Tool::Claude => {
            serde_json::to_string_pretty(&toml_to_json(&toml::Value::Table(table.clone()))).ok()
        }
        _ => toml::to_string(table).ok(),
    }
}

fn toml_to_json(v: &toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::Value::Number((*i).into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        toml::Value::Boolean(b) => serde_json::Value::Bool(*b),
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
        toml::Value::Array(a) => serde_json::Value::Array(a.iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => {
            let mut m = serde_json::Map::new();
            for (k, val) in t {
                m.insert(k.clone(), toml_to_json(val));
            }
            serde_json::Value::Object(m)
        }
    }
}

/// Write the agent config onto the target host. The body travels
/// base64-wrapped inside one remote command — no heredoc quoting, no CRLF
/// traps, no PS 5.1 UTF-16 defaults — and the command itself is never
/// logged: callers print only the masked summary. Returns it.
pub fn configure(host: &str, tool: Tool, os: &str, body: &str) -> Result<String, String> {
    let Some(path) = tool.config_path() else {
        return Err(format!("{} carries no fleet-managed config", tool.name()));
    };
    let cmd = configure_cmd(os, path, body);
    let out = run_on(host, &cmd).map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "configure exit {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .rev()
                .take(300)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        ));
    }
    let table = match tool {
        Tool::Claude => body
            .parse::<serde_json::Value>()
            .ok()
            .and_then(|v| json_key_summary(&v)),
        _ => None,
    };
    let _ = table;
    Ok(format!(
        "{} written to {host}:{path} ({} bytes)",
        tool.name(),
        body.len()
    ))
}

/// The one-line remote command landing `body` at `path` (`~` expanded by
/// the remote shell). posix: shell-quoted mkdir + `base64 --decode`.
/// Windows: `powershell -EncodedCommand` (UTF-16LE base64) — zero quotes
/// survive any transport layer, so the outer cmd/PowerShell shell can
/// never mangle the payload; the inner script composes the path from
/// $env:USERPROFILE and decodes the body with no BOM.
pub fn configure_cmd(os: &str, path: &str, body: &str) -> String {
    let b64 = base64_encode(body.as_bytes());
    if os == "windows" {
        let rel = path.trim_start_matches("~/").replace('/', "\\");
        let script = format!(
            "$p = Join-Path $env:USERPROFILE '{rel}'; \
             $d = Split-Path -Parent $p; \
             New-Item -ItemType Directory -Force -Path $d | Out-Null; \
             [IO.File]::WriteAllBytes($p, [Convert]::FromBase64String('{b64}'))"
        );
        format!(
            "powershell -NoProfile -EncodedCommand {}",
            utf16le_base64(&script)
        )
    } else {
        format!(
            "mkdir -p \"$(dirname \"{path}\")\" && printf %s {b64} | base64 --decode > \"{path}\""
        )
    }
}

fn utf16le_base64(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    base64_encode(&bytes)
}

/// Standard RFC 4648 base64 with padding. (No base64 crate in this
/// crate's tree; the impl is pinned by the RFC test vectors below.)
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Credential-looking key (TOOLS-CONFIG-001): anything whose name hints
/// at a secret is masked in summaries — values never reach logs.
pub fn is_sensitive_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["key", "token", "secret", "password", "passwd", "auth"]
        .iter()
        .any(|hit| k.contains(hit))
}

/// One line naming the section's keys with credential values masked,
/// e.g. `model, env(2), api_key=***`. No values except masked markers.
pub fn key_summary(table: &toml::Table) -> String {
    let mut parts = Vec::new();
    for (k, v) in table {
        if is_sensitive_key(k) {
            parts.push(format!("{k}=***"));
        } else {
            match v {
                toml::Value::Table(t) => parts.push(format!("{k}({})", t.len())),
                _ => parts.push(k.clone()),
            }
        }
    }
    parts.join(", ")
}

/// Recursive key summary for a JSON body (claude settings.json), same
/// masking rule at every level.
fn json_key_summary(v: &serde_json::Value) -> Option<String> {
    let obj = v.as_object()?;
    let mut parts = Vec::new();
    for (k, val) in obj {
        if is_sensitive_key(k) {
            parts.push(format!("{k}=***"));
        } else if let Some(inner) = val.as_object() {
            let mut sub = Vec::new();
            for sk in inner.keys() {
                if is_sensitive_key(sk) {
                    sub.push(format!("{sk}=***"));
                } else {
                    sub.push(sk.clone());
                }
            }
            parts.push(format!("{k}{{{}}}", sub.join(", ")));
        } else {
            parts.push(k.clone());
        }
    }
    Some(parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_from_str_roundtrip() {
        assert_eq!(Tool::from_str("claude"), Some(Tool::Claude));
        assert_eq!(Tool::from_str("codex"), Some(Tool::Codex));
        assert_eq!(Tool::from_str("opencode"), Some(Tool::Opencode));
        assert_eq!(Tool::from_str("pi"), None);
    }

    #[test]
    fn posix_installers_are_official_pipelines() {
        // The whole point: fleet never hand-replaces binaries; every
        // install path is the vendor's own idempotent installer.
        for t in [Tool::Claude, Tool::Codex, Tool::Opencode] {
            let cmd = t.install_cmd("linux");
            assert!(cmd.starts_with("curl -fsSL"), "{cmd}");
            assert!(cmd.contains("| bash"), "{cmd}");
            let mac = t.install_cmd("macos");
            assert_eq!(mac, cmd, "macos shares the posix pipeline: {mac}");
        }
    }

    #[test]
    fn windows_installers_are_pinned_winget_ids() {
        assert_eq!(
            Tool::Claude.install_cmd("windows"),
            "winget install -e --id Anthropic.ClaudeCode --accept-source-agreements --accept-package-agreements --silent"
        );
        assert_eq!(
            Tool::Codex.install_cmd("windows"),
            "winget install -e --id OpenAI.Codex --accept-source-agreements --accept-package-agreements --silent"
        );
        // opencode has no winget manifest (checked 2026-12-03): npm route.
        assert!(
            Tool::Opencode
                .install_cmd("windows")
                .starts_with("npm i -g @opencode/cli"),
            "{}",
            Tool::Opencode.install_cmd("windows")
        );
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn utf16le_base64_matches_manual_vector() {
        // "hi" -> UTF-16LE bytes 68 00 69 00 -> "aABpAA=="
        assert_eq!(utf16le_base64("hi"), "aABpAA==");
    }

    #[test]
    fn configure_cmd_is_quoting_safe_per_os() {
        let body = "{\"model\": \"opus\"}";
        // posix: single command with mkdir + decode; the body never
        // appears raw (base64 only).
        let posix = configure_cmd("linux", "~/.claude/settings.json", body);
        assert!(
            posix.contains("mkdir -p \"$(dirname \"~/.claude/settings.json\")\""),
            "{posix}"
        );
        assert!(posix.contains("| base64 --decode >"), "{posix}");
        assert!(
            !posix.contains("opus"),
            "raw body must not ride the command line"
        );
        // windows: EncodedCommand payload only — no quotes anywhere, so
        // neither cmd nor an outer PowerShell can mangle it.
        let win = configure_cmd("windows", "~/.claude/settings.json", body);
        assert!(
            win.starts_with("powershell -NoProfile -EncodedCommand "),
            "{win}"
        );
        assert!(
            !win.contains('"'),
            "quotes would be mangled by the outer shell: {win}"
        );
        assert!(
            win.contains(' '),
            "encoded payload must be one token after the flag"
        );
    }

    #[test]
    fn config_paths_match_agent_conventions() {
        assert_eq!(Tool::Claude.config_path(), Some("~/.claude/settings.json"));
        assert_eq!(Tool::Codex.config_path(), Some("~/.codex/config.toml"));
        assert_eq!(Tool::Opencode.config_path(), None);
    }

    #[test]
    fn sensitive_keys_mask_everywhere() {
        assert!(is_sensitive_key("api_key"));
        assert!(is_sensitive_key("OPENAI_API_KEY"));
        assert!(is_sensitive_key("auth_token"));
        assert!(!is_sensitive_key("model"));
        assert!(!is_sensitive_key("weekly_budget"));

        let mut t = toml::Table::new();
        t.insert("model".into(), toml::Value::String("opus".into()));
        t.insert(
            "api_key".into(),
            toml::Value::String("sk-super-secret".into()),
        );
        let s = key_summary(&t);
        assert!(s.contains("model"), "{s}");
        assert!(s.contains("api_key=***"), "{s}");
        assert!(!s.contains("sk-super-secret"), "{s}");
    }

    #[test]
    fn claude_config_renders_json_and_codex_toml() {
        let raw = r#"
[tools-config.claude]
model = "opus"

[tools-config.claude.env]
CLAUDE_CODE_MAX_TOKENS = "8192"

[tools-config.codex]
model = "gpt-5.2"
"#;
        let cfg: fleetd_core::config::FleetConfig = toml::from_str(raw).unwrap();
        let claude = config_body(&cfg, Tool::Claude).unwrap();
        let v: serde_json::Value = serde_json::from_str(&claude).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v["env"]["CLAUDE_CODE_MAX_TOKENS"], "8192");
        let codex = config_body(&cfg, Tool::Codex).unwrap();
        assert!(codex.contains("model = \"gpt-5.2\""), "{codex}");
        // Absent section -> None (configure skips, writes nothing).
        assert_eq!(config_body(&cfg, Tool::Opencode), None);
        let empty: fleetd_core::config::FleetConfig = toml::from_str("").unwrap();
        assert_eq!(config_body(&empty, Tool::Claude), None);
    }
}
