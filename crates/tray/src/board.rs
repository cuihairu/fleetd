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
/// `local_port=` still parses so old files stay valid, but since
/// TRAY-MENU-DEDUP (2026-12-01) nothing reads it: the local board row went
/// with its URL.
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

/// The one board URL the tray opens (TRAY-MENU-DEDUP, 2026-12-01 user order
/// "duplicate panels"): the flagship's bare root, no URL parameters (2026-11-30
/// ruling — serve knows the local host's own identity; picking one machine
/// with `?host=<name>` is a remote/phone concern only, never the tray's).
/// Before 12-01 this was a `(local, global)` pair and the menu carried both;
/// the local half `http://127.0.0.1:<local_port>/` had no other reader, so it
/// went with its row. `flagship` comes from `resolve_flagship`.
pub fn board_url(flagship: &str) -> String {
    format!("{flagship}/")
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

/// The URL behind the menu's one board row (MenuRow::Board): the `resolve_flagship` order
/// (env > dashboard.conf > loopback) with the root's trailing slash. On the
/// flagship this machine's own serve answers; a ship's tray reaches the
/// fleet board.
pub fn resolve_board_url() -> String {
    let (flagship, _) = read_dashboard_conf();
    let env = std::env::var("FLEETD_FLAGSHIP_URL").ok();
    board_url(&resolve_flagship(env.as_deref(), flagship.as_deref()))
}

/// Build the native panel's text from one `board` socket answer. Pure, and
/// living here (not tray.rs) so every platform's tests pin the rendering
/// contract. SEAT-HOST-SPLIT-001 (2026-12-03 user order: machines are
/// machines, seats are seats): the seats section lists real seats only —
/// serve already keeps machine rows out of `seats` — and each busy seat
/// carries its in-flight task line (id + repo + state + head + stall
/// marker). Machines render in their own hosts section, fed by the board
/// answer's `hosts` array (/v1/load data).
#[cfg(any(target_os = "windows", test))]
pub fn board_lines(json: &str) -> Vec<String> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return vec!["flagship 未运行 — flagship.sock 无应答".into()],
    };
    let mut lines = Vec::new();
    let version = v["status"]["version"].as_str().unwrap_or("?");
    let busy = v["status"]["in_flight"].as_i64().unwrap_or(0);
    lines.push(format!("fleetd {version} — {busy} 在飞"));
    lines.push(String::new());
    lines.push("── 席位 ──".into());
    if let Some(arr) = v["seats"].as_array() {
        if arr.is_empty() {
            lines.push("（无席位）".into());
        }
        for s in arr {
            lines.push(format!(
                "{:<14} {:<10} open:{} blocked:{} notes:{} review:{}",
                s["seat"].as_str().unwrap_or("?"),
                s["state"].as_str().unwrap_or("?"),
                s["open"].as_i64().unwrap_or(0),
                s["blocked"].as_i64().unwrap_or(0),
                s["notes"].as_i64().unwrap_or(0),
                s["review"].as_i64().unwrap_or(0),
            ));
            // The seat's in-flight task (seats_json enrichment): id, repo,
            // state, progress head, stall marker when task_watch is nagging.
            if let Some(t) = s["task"].as_object() {
                let id = match &t["id"] {
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::String(s) => s.clone(),
                    _ => "?".into(),
                };
                let stall = t["stall_count"].as_i64().unwrap_or(0);
                let stall_mark = if stall > 0 {
                    format!(" stall:{stall}")
                } else {
                    String::new()
                };
                let head: String = t["progress_head"]
                    .as_str()
                    .unwrap_or("-")
                    .chars()
                    .take(12)
                    .collect();
                lines.push(format!(
                    "  ↳ {} {} {} {}{}",
                    id,
                    t["repo"].as_str().unwrap_or("?"),
                    t["status"].as_str().unwrap_or("?"),
                    head,
                    stall_mark
                ));
            }
        }
    }
    lines.push(String::new());
    lines.push("── 主机 ──".into());
    if let Some(arr) = v["hosts"].as_array() {
        if arr.is_empty() {
            lines.push("（无主机样本）".into());
        }
        for h in arr {
            // Value's Display ignores width specs, so pull the numbers out
            // before padding (percentages render one decimal place at most).
            let pct = |k: &str| -> String {
                match h[k].as_f64() {
                    Some(f) => format!("{f:.0}"),
                    None => h[k].as_str().unwrap_or("?").to_string(),
                }
            };
            // VERSION-NEGOT-001: a ship below the flagship's protocol
            // window shows an explicit marker — visible, never a silent
            // kick (absent field on older flagships reads false).
            let mark = if h["incompatible"].as_bool().unwrap_or(false) {
                " INCOMPATIBLE"
            } else {
                ""
            };
            lines.push(format!(
                "{:<14} cpu:{:>3} mem:{:>3} disk:{:>3} {}{}",
                h["host"].as_str().unwrap_or("?"),
                pct("cpu_pct"),
                pct("mem_pct"),
                pct("disk_pct"),
                h["gate"].as_str().unwrap_or("?"),
                mark,
            ));
        }
    }
    lines.push(String::new());
    lines.push("── 派单（最近）──".into());
    if let Some(arr) = v["dispatches"].as_array() {
        for d in arr.iter().take(12) {
            let id = match &d["id"] {
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::String(s) => s.clone(),
                _ => "?".into(),
            };
            lines.push(format!(
                "{:<18} {:<12} {:<8} {}",
                id,
                d["repo"].as_str().unwrap_or("?"),
                d["status"].as_str().unwrap_or("?"),
                d["seat"].as_str().unwrap_or("-"),
            ));
        }
    }
    lines.push(String::new());
    lines.push("── 事件（最近）──".into());
    if let Some(arr) = v["events"].as_array() {
        for e in arr.iter().take(10) {
            let note: String = e["note"].as_str().unwrap_or("").chars().take(56).collect();
            lines.push(format!("{}  {}", e["kind"].as_str().unwrap_or("?"), note));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_url_bare_root_no_params() {
        // Was board_urls_bare_roots_no_params over the (local, global) pair:
        // `local == http://127.0.0.1:<port>/` (3790, then 4000) went with
        // the retired local row (TRAY-MENU-DEDUP); `global == <flagship>/`
        // stays as the one URL.
        assert_eq!(
            board_url("http://192.0.2.10:3790"),
            "http://192.0.2.10:3790/"
        );
        assert_eq!(board_url("http://fleet:3790"), "http://fleet:3790/");
        // Loopback flagship = the default deployment (the flagship itself):
        // the same address the retired local row used to open.
        assert_eq!(
            board_url(&resolve_flagship(None, None)),
            "http://127.0.0.1:3790/"
        );
        assert!(!board_url("http://192.0.2.10:3790").contains(['?', '#']));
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

    #[test]
    fn board_lines_renders_all_sections() {
        let json = r#"{
            "status": {"version":"0.1.0","in_flight":2},
            "seats": [{"seat":"fleetd","state":"busy","open":1,"blocked":0,
                       "notes":3,"review":0,"executor":"tmux",
                       "task":{"id":"j1796251319","repo":"fleetd","status":"claimed",
                               "progress_head":"a3b7652 fix(pkg)","stall_count":0}}],
            "hosts": [{"host":"coding","cpu_pct":12,"mem_pct":48,"disk_pct":31,"gate":"OPEN"},
                      {"host":"imac","cpu_pct":3,"mem_pct":22,"disk_pct":55,"gate":"HOLD"}],
            "dispatches": [{"id":181,"repo":"fleetd","status":"delivered","seat":"fleetd"}],
            "events": [{"kind":"task.watch.stall","note":"job=x no progress"}]
        }"#;
        let lines = board_lines(json);
        assert!(lines[0].contains("fleetd 0.1.0"), "{lines:?}");
        assert!(lines[0].contains("2 在飞"));
        assert!(lines.iter().any(|l| l.contains("席位")));
        assert!(lines
            .iter()
            .any(|l| l.contains("fleetd") && l.contains("busy")));
        // Task line under the busy seat: id + state + progress head.
        let task = lines
            .iter()
            .find(|l| l.trim_start().starts_with("↳"))
            .expect("task line under seat");
        assert!(task.contains("j1796251319"), "{task:?}");
        assert!(task.contains("claimed"), "{task:?}");
        assert!(task.contains("a3b7652"), "{task:?}");
        assert!(!task.contains("stall:"), "stall:0 must not print: {task:?}");
        // Hosts section: machines in their own block, with gate words.
        assert!(lines.iter().any(|l| l.contains("主机")), "{lines:?}");
        let imac = lines.iter().find(|l| l.starts_with("imac")).expect("host row");
        assert!(imac.contains("HOLD"), "{imac:?}");
        assert!(imac.contains("cpu:  3"), "{imac:?}");
        // Machine names stay out of the seats block.
        let seats_i = lines.iter().position(|l| l.contains("席位")).unwrap();
        let hosts_i = lines.iter().position(|l| l.contains("主机")).unwrap();
        assert!(
            !lines[seats_i..hosts_i].iter().any(|l| l.contains("imac")),
            "machine row leaked into seats: {:?}",
            &lines[seats_i..hosts_i]
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("181") && l.contains("delivered")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("task.watch.stall")));
    }

    #[test]
    fn board_lines_marks_an_incompatible_host() {
        let json = r#"{
            "status": {"version":"0.1.0","in_flight":0},
            "seats": [],
            "hosts": [{"host":"coding","cpu_pct":12,"mem_pct":48,"disk_pct":31,"gate":"OPEN"},
                      {"host":"imac","cpu_pct":3,"mem_pct":22,"disk_pct":55,"gate":"OPEN","incompatible":true}],
            "dispatches": [], "events": []
        }"#;
        let lines = board_lines(json);
        let imac = lines.iter().find(|l| l.starts_with("imac")).expect("host row");
        assert!(imac.contains("INCOMPATIBLE"), "{imac:?}");
        // A host without the field (older flagship) reads compatible.
        let coding = lines
            .iter()
            .find(|l| l.starts_with("coding"))
            .expect("host row");
        assert!(!coding.contains("INCOMPATIBLE"), "{coding:?}");
    }

    #[test]
    fn board_lines_stall_marker_and_empty_hosts() {
        let json = r#"{
            "status": {"version":"0.1.0","in_flight":1},
            "seats": [{"seat":"falcon","state":"busy","open":1,"blocked":0,
                       "notes":0,"review":0,
                       "task":{"id":"j9","repo":"r","status":"delivered",
                               "progress_head":null,"stall_count":3}}],
            "hosts": [],
            "dispatches": [], "events": []
        }"#;
        let lines = board_lines(json);
        let task = lines
            .iter()
            .find(|l| l.trim_start().starts_with("↳"))
            .expect("task line");
        assert!(task.contains("stall:3"), "{task:?}");
        assert!(task.contains("-"), "null head renders as dash: {task:?}");
        assert!(lines.iter().any(|l| l.contains("（无主机样本）")));
    }

    #[test]
    fn board_lines_garbage_reads_as_disconnected() {
        let lines = board_lines("<html>not ours</html>");
        assert!(lines[0].contains("未运行"), "{lines:?}");
    }
}
