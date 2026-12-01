//! Board URL contract (TRAY-001, 2026-11-30). Pure functions shared by the
//! Windows menu handlers and the cross-platform unit tests: the tray stays
//! dependency-free, and the URL shape stays aligned with DASH-3a.

/// Serve's default TCP face. Mirrors `fleetd_core::config::DEFAULT_PORT`
/// by hand on purpose: the tray is dependency-free (core would drag iroh,
/// tokio and rusqlite into a Windows tray), and the bin crate pins the
/// two equal at compile time.
pub const DEFAULT_PORT: u16 = 3790;

/// `key=value` lines from %USERPROFILE%\.fleetd\dashboard.conf — the whole
/// override surface (flagship=…, local_port=…). No UI, no toml dependency.
pub fn parse_dashboard_conf(text: &str) -> (Option<String>, Option<u16>) {
    let mut flagship = None;
    let mut port = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "flagship"
                    if v.trim().starts_with("http://") || v.trim().starts_with("https://") =>
                {
                    flagship = Some(v.trim().to_string());
                }
                "local_port" => {
                    if let Ok(p) = v.trim().parse::<u16>() {
                        port = Some(p);
                    }
                }
                _ => {}
            }
        }
    }
    (flagship, port)
}

fn read_dashboard_conf() -> (Option<String>, Option<u16>) {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let path = std::path::Path::new(&home)
        .join(".fleetd")
        .join("dashboard.conf");
    std::fs::read_to_string(path)
        .map(|t| parse_dashboard_conf(&t))
        .unwrap_or((None, None))
}

/// The two board URLs (user 2026-11-30 ruling): bare roots, no URL
/// parameters — serve knows the local host's own identity, so the local
/// board is `http://127.0.0.1:<port>/` and the global board is the
/// flagship's bare root. Picking one machine (`?host=<name>`) is a
/// remote/phone concern only, never the tray's.
pub fn board_urls(flagship: &str, local_port: u16) -> (String, String) {
    (
        format!("http://127.0.0.1:{local_port}/"),
        format!("{flagship}/"),
    )
}

/// The flagship board address, in order: `FLEETD_FLAGSHIP_URL` (the same
/// variable the ship-side iroh liveness loop dials — one name for "where
/// the flagship is"), then `flagship=` from dashboard.conf, else this
/// machine: the default deployment is the flagship itself, so loopback is
/// the honest fallback. A ship's tray says so in dashboard.conf or the
/// environment; no fleet address lives in this file.
pub fn resolve_flagship(env: Option<&str>, conf: Option<&str>) -> String {
    fn http_only(s: &str) -> Option<&str> {
        let s = s.trim();
        (s.starts_with("http://") || s.starts_with("https://")).then_some(s)
    }
    env.and_then(http_only)
        .or_else(|| conf.and_then(http_only))
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| format!("http://127.0.0.1:{DEFAULT_PORT}"))
}

pub fn resolve_urls() -> (String, String) {
    let (flagship, local_port) = read_dashboard_conf();
    let env = std::env::var("FLEETD_FLAGSHIP_URL").ok();
    let flagship = resolve_flagship(env.as_deref(), flagship.as_deref());
    let local_port = local_port.unwrap_or(DEFAULT_PORT);
    board_urls(&flagship, local_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_urls_bare_roots_no_params() {
        let (local, global) = board_urls("http://192.0.2.10:3790", 3790);
        assert_eq!(local, "http://127.0.0.1:3790/");
        assert_eq!(global, "http://192.0.2.10:3790/");
        let (local, _) = board_urls("http://fleet:3790", 4000);
        assert_eq!(local, "http://127.0.0.1:4000/");
    }

    #[test]
    fn flagship_comes_from_env_then_conf_then_loopback() {
        let d = format!("http://127.0.0.1:{DEFAULT_PORT}");
        assert_eq!(resolve_flagship(None, None), d);
        assert_eq!(resolve_flagship(Some("  "), Some("  ")), d);
        // dashboard.conf speaks when the environment is silent.
        assert_eq!(
            resolve_flagship(None, Some("http://192.0.2.10:3790/")),
            "http://192.0.2.10:3790"
        );
        // The environment wins over the file; trailing slashes fold to one root.
        assert_eq!(
            resolve_flagship(
                Some("https://board.example:8443///"),
                Some("http://192.0.2.10:3790")
            ),
            "https://board.example:8443"
        );
        // Anything that is not an http(s) URL is ignored, never opened.
        assert_eq!(resolve_flagship(Some("ftp://bad"), None), d);
        assert_eq!(resolve_flagship(None, Some("junk")), d);
    }

    #[test]
    fn dashboard_conf_override_parses_and_rejects_junk() {
        let (f, p) = parse_dashboard_conf(
            "# comment\nflagship=http://10.0.0.9:5000\nlocal_port=4201\nflagship=ftp://bad\nlocal_port=not-a-port\n",
        );
        assert_eq!(f.as_deref(), Some("http://10.0.0.9:5000"));
        assert_eq!(p, Some(4201));
        let (f, p) = parse_dashboard_conf("garbage\n");
        assert_eq!(f, None);
        assert_eq!(p, None);
    }
}
