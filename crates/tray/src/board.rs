//! Board URL contract (TRAY-001, 2026-11-30). Pure functions shared by the
//! Windows menu handlers and the cross-platform unit tests: the tray stays
//! dependency-free, and the URL shape stays aligned with DASH-3a.

/// Serve's default TCP face (the same constant serve itself uses).
pub const DEFAULT_PORT: u16 = 3790;
/// The flagship board address the Windows seats reach from their LAN.
pub const DEFAULT_FLAGSHIP: &str = "http://192.168.5.188:3790";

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

pub fn resolve_urls() -> (String, String) {
    let (flagship, local_port) = read_dashboard_conf();
    let flagship = flagship.unwrap_or_else(|| DEFAULT_FLAGSHIP.to_string());
    let local_port = local_port.unwrap_or(DEFAULT_PORT);
    board_urls(&flagship, local_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_urls_bare_roots_no_params() {
        let (local, global) = board_urls("http://192.168.5.188:3790", 3790);
        assert_eq!(local, "http://127.0.0.1:3790/");
        assert_eq!(global, "http://192.168.5.188:3790/");
        let (local, _) = board_urls("http://fleet:3790", 4000);
        assert_eq!(local, "http://127.0.0.1:4000/");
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
