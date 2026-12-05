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
    // Windows keeps the profile in USERPROFILE; unix homes in HOME (the
    // Linux desktop face reads the same conf — FLEET-DESKTOP-UI-001).
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    let path = std::path::Path::new(&home)
        .join(".fleetd")
        .join("dashboard.conf");
    std::fs::read_to_string(path)
        .map(|t| parse_dashboard_conf(&t))
        .unwrap_or((None, None))
}

/// The `flagship=` line of dashboard.conf, for faces that resolve the
/// flagship address themselves (the stream plane's base URL — same file,
/// same precedence: env wins, conf is the file-based fallback a schtask
/// deployment can set without env plumbing).
pub fn dashboard_conf_flagship() -> Option<String> {
    read_dashboard_conf().0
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
#[cfg(any(target_os = "windows", target_os = "linux", test))]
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

// --- Seat health view (TRAY-HEALTH-001) -------------------------------------
//
// The tray's seat face: the `health` socket answer parsed into seat rows,
// the attach command for one seat, and the detail text for one
// `seat <name>` answer. Same discipline as board_lines: pure, gated to the
// Windows/test builds (serde_json is not a non-Windows runtime dependency),
// and pinned by tests on every platform.

/// How many seats the context menu's seats popup carries at most; the rest
/// stay on the board (the menu is a window into the fleet, not a census).
pub const MAX_MENU_SEATS: usize = 40;

/// One seat as the menu and the detail view show it, parsed from the
/// `health` answer's `seats` array. Pure data — no win32 types.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatView {
    pub seat: String,
    /// Machine the seat runs on: serve's own host for presence seats,
    /// "-" for queue-only seats nobody can place.
    pub host: String,
    pub level: String,
    pub inflight: usize,
    pub stuck_review: i64,
    pub idle_min: Option<i64>,
    pub state: Option<String>,
    /// The mirrored task as one menu-ready line, when the seat holds one:
    /// "id repo status p%".
    pub task: Option<String>,
}

/// Worst-first order (HEALTH-VOCAB-001 words: dead, stuck, busy, idle),
/// then by name — the same order the health face sorts by, re-applied here
/// so the menu's shape does not depend on the wire order.
fn level_rank(level: &str) -> u8 {
    match level {
        "dead" => 0,
        "stuck" => 1,
        "busy" => 2,
        _ => 3,
    }
}

/// Parse the `health` socket answer into seat views, worst first. Garbage
/// in, empty list out — the menu just loses the seats block, it never fails.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn seat_views(json: &str) -> Vec<SeatView> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut views = Vec::new();
    if let Some(arr) = v["seats"].as_array() {
        for s in arr {
            let seat = s["seat"].as_str().unwrap_or("").to_string();
            if seat.is_empty() {
                continue;
            }
            let task = s["task"].as_object().map(|t| {
                let id = match &t["id"] {
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::String(s) => s.clone(),
                    _ => "?".into(),
                };
                format!(
                    "{} {} {} {}%",
                    id,
                    t["repo"].as_str().unwrap_or("?"),
                    t["status"].as_str().unwrap_or("?"),
                    t["progress"].as_i64().unwrap_or(0),
                )
            });
            views.push(SeatView {
                seat,
                host: s["host"].as_str().unwrap_or("-").to_string(),
                level: s["level"].as_str().unwrap_or("idle").to_string(),
                inflight: s["inflight"].as_u64().unwrap_or(0) as usize,
                stuck_review: s["stuck_review"].as_i64().unwrap_or(0),
                idle_min: s["idle_min"].as_i64(),
                state: s["state"].as_str().map(|x| x.to_string()),
                task,
            });
        }
    }
    views.sort_by(|a, b| {
        level_rank(&a.level)
            .cmp(&level_rank(&b.level))
            .then_with(|| a.seat.cmp(&b.seat))
    });
    views
}

/// One seat's menu label (same fleet vocabulary as the status line, words
/// from HEALTH-VOCAB-001):
/// `✖ kode · 2 in flight · stuck 1 · idle 5m — j1 repo running 25%`. The mark carries
/// the level: ○ idle, ● busy, ▲ stuck, ✖ dead.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn seat_label(v: &SeatView) -> String {
    let mark = match v.level.as_str() {
        "dead" => "✖",
        "stuck" => "▲",
        "busy" => "●",
        _ => "○",
    };
    let mut s = format!("{} {} · {}飞", mark, v.seat, v.inflight);
    if v.stuck_review > 0 {
        s.push_str(&format!(" · 卡{}", v.stuck_review));
    }
    match (v.idle_min, v.state.as_deref()) {
        (Some(m), _) => s.push_str(&format!(" · idle {m}m")),
        (None, Some(st)) => s.push_str(&format!(" · {st}")),
        (None, None) => {}
    }
    if let Some(t) = &v.task {
        s.push_str(&format!(" — {t}"));
    }
    s
}

/// The command line behind a seat's attach row, or None when there is no
/// machine to reach (unplaced queue-only seat). A seat on this machine
/// attaches straight into tmux; a remote seat goes through the fleet's ssh
/// alias — the same name `fleetd host hosts` lists. Seat and host are
/// charset-checked here because this string is about to be executed: the
/// pure layer is the place to refuse anything that is not a plain name.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn attach_command(seat: &str, host: &str, self_host: &str) -> Option<String> {
    fn plain(s: &str) -> bool {
        !s.is_empty()
            && s.len() <= 128
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    }
    if !plain(seat) || !plain(host) || host == "-" {
        return None;
    }
    if host == self_host {
        Some(format!("cmd /c tmux attach -t {seat}"))
    } else {
        Some(format!("cmd /c ssh -t {host} tmux attach -t {seat}"))
    }
}

/// The native panel's text for one `seat <name>` answer — the detail view:
/// mirror row, task brief, evidence path, last pane capture. Same contract
/// as board_lines: garbage renders the disconnected line, an error answer
/// renders its message; neither ever fails.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn seat_detail_lines(json: &str) -> Vec<String> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return vec!["flagship 未运行 — flagship.sock 无应答".into()],
    };
    if let Some(e) = v["error"].as_str() {
        return vec![format!("席位详情不可用：{e}")];
    }
    let seat = v["seat"].as_str().unwrap_or("?");
    let mut lines = Vec::new();
    lines.push(format!("── 席位 {seat} ──"));
    match v["task"].as_object() {
        Some(t) => {
            let id = match &t["id"] {
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::String(s) => s.clone(),
                _ => "?".into(),
            };
            lines.push(format!(
                "任务 {} {} {}% · eta {}s · 心跳 {}s 前",
                id,
                t["state"].as_str().unwrap_or("?"),
                t["progress"].as_i64().unwrap_or(0),
                t["eta_seconds"].as_i64().unwrap_or(0),
                t["heartbeat_age_secs"].as_i64().unwrap_or(0),
            ));
        }
        None => lines.push("（当前无任务）".into()),
    }
    if let Some(txt) = v["task_text"].as_str() {
        lines.push(String::new());
        lines.push("── 任务书 ──".into());
        for l in txt.lines().take(40) {
            lines.push(l.to_string());
        }
    }
    if let Some(ev) = v["evidence"].as_str() {
        lines.push(String::new());
        lines.push(format!("证据：{ev}"));
    }
    if let Some(snap) = v["snapshot"].as_str() {
        lines.push(String::new());
        lines.push("── 最近输出 ──".into());
        // The capture is the pane's last screenful — keep the newest lines,
        // in their original order.
        let tail: Vec<&str> = snap.lines().rev().take(30).collect();
        for l in tail.into_iter().rev() {
            lines.push(l.to_string());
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
        let imac = lines
            .iter()
            .find(|l| l.starts_with("imac"))
            .expect("host row");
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

    #[test]
    fn seat_views_parse_worst_first_and_carry_tasks() {
        let json = r#"{
            "self_host": "coding",
            "seats": [
                {"seat":"kode","host":"coding","level":"busy","inflight":1,
                 "stuck_review":0,"idle_min":0,"state":"busy",
                 "task":{"id":"j1","repo":"fleetd","status":"running","progress":25,
                         "eta_seconds":900,"heartbeat_age_secs":5}},
                {"seat":"falcon","host":"-","level":"dead","inflight":0,
                 "stuck_review":0,"idle_min":null,"state":null},
                {"seat":"rillane","host":"coding","level":"stuck","inflight":0,
                 "stuck_review":2,"idle_min":42,"state":"idle"}
            ],
            "alerts": [], "generated_at": 1
        }"#;
        let views = seat_views(json);
        assert_eq!(views.len(), 3);
        // Worst first, name order inside one level — independent of wire order.
        assert_eq!(views[0].seat, "falcon");
        assert_eq!(views[0].host, "-");
        assert_eq!(views[1].seat, "rillane");
        assert_eq!(views[1].stuck_review, 2);
        assert_eq!(views[2].seat, "kode");
        assert_eq!(views[2].idle_min, Some(0));
        let task = views[2].task.as_deref().expect("kode holds a task");
        assert!(task.contains("j1") && task.contains("fleetd"), "{task}");
        assert!(task.contains("running") && task.contains("25%"), "{task}");
        assert!(
            views[0].task.is_none(),
            "a dead seat with no mirror has no task line"
        );
        // Garbage answers render as no seats, never a panic.
        assert!(seat_views("not json").is_empty());
        assert!(seat_views(r#"{"seats":[],"alerts":[]}"#).is_empty());
    }

    #[test]
    fn seat_label_marks_level_stuck_idle_and_task() {
        let base = SeatView {
            seat: "kode".into(),
            host: "coding".into(),
            level: "busy".into(),
            inflight: 2,
            stuck_review: 0,
            idle_min: Some(0),
            state: Some("busy".into()),
            task: Some("j1 fleetd running 25%".into()),
        };
        let s = seat_label(&base);
        assert!(s.starts_with("● kode"), "{s}");
        assert!(s.contains("2飞"), "{s}");
        assert!(!s.contains("卡"), "no stuck review, no 卡 marker: {s}");
        assert!(s.contains("idle 0m"), "{s}");
        assert!(s.contains("j1 fleetd running 25%"), "{s}");
        let stuck = SeatView {
            stuck_review: 1,
            level: "stuck".into(),
            idle_min: None,
            state: Some("active".into()),
            ..base.clone()
        };
        let s = seat_label(&stuck);
        assert!(s.starts_with("▲ kode"), "{s}");
        assert!(s.contains("卡1"), "{s}");
        assert!(
            s.contains("active"),
            "state renders when idle_min is unknown: {s}"
        );
        let dead = SeatView {
            level: "dead".into(),
            stuck_review: 0,
            ..base.clone()
        };
        assert!(seat_label(&dead).starts_with("✖ kode"));
        let idle = SeatView {
            level: "idle".into(),
            ..base.clone()
        };
        assert!(seat_label(&idle).starts_with("○ kode"));
    }

    #[test]
    fn attach_command_local_remote_and_refuses_unsafe_names() {
        // Local seat: straight into tmux.
        assert_eq!(
            attach_command("kode", "coding", "coding").as_deref(),
            Some("cmd /c tmux attach -t kode")
        );
        // Remote seat: through the fleet ssh alias.
        assert_eq!(
            attach_command("kode", "imac", "coding").as_deref(),
            Some("cmd /c ssh -t imac tmux attach -t kode")
        );
        // Unplaced queue-only seat: nowhere to attach.
        assert_eq!(attach_command("kode", "-", "coding"), None);
        assert_eq!(attach_command("kode", "", "coding"), None);
        // The string is about to be executed: names must be plain.
        assert_eq!(attach_command("a b", "coding", "coding"), None);
        assert_eq!(attach_command("kode", "host;rm", "coding"), None);
        assert_eq!(attach_command("", "coding", "coding"), None);
    }

    #[test]
    fn seat_detail_lines_carry_task_brief_evidence_and_capture() {
        let json = r#"{
            "seat": "kode",
            "task": {"id":"j1","state":"running","progress":25,
                     "eta_seconds":900,"heartbeat_age_secs":5},
            "task_text": "[fleetd-job] id=j1\nDo the thing\nline three",
            "evidence": "docs/evidence/x.md",
            "snapshot": "old line\nnewer line\nnewest line",
            "generated_at": 1
        }"#;
        let lines = seat_detail_lines(json);
        assert!(lines[0].contains("席位 kode"), "{lines:?}");
        let task = lines[1].clone();
        assert!(task.contains("j1") && task.contains("running"), "{task}");
        assert!(task.contains("25%") && task.contains("900s"), "{task}");
        assert!(task.contains("5s"), "{task}");
        assert!(lines.iter().any(|l| l.contains("任务书")), "{lines:?}");
        assert!(lines.iter().any(|l| l == "Do the thing"), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("docs/evidence/x.md")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("最近输出")), "{lines:?}");
        // Newest capture line last (the pane's newest output sits at the end).
        let out_i = lines.iter().position(|l| l.contains("最近输出")).unwrap();
        assert_eq!(lines[out_i + 1], "old line");
        assert_eq!(lines[out_i + 3], "newest line");
        // An idle seat: honest empty, no task block.
        let idle = seat_detail_lines(
            r#"{"seat":"ghost","task":null,"task_text":null,"evidence":null,"snapshot":null}"#,
        );
        assert!(idle.iter().any(|l| l.contains("当前无任务")), "{idle:?}");
        // Error answer and garbage both render honestly.
        let err = seat_detail_lines(r#"{"error":"usage: seat <name>"}"#);
        assert!(err[0].contains("usage: seat <name>"), "{err:?}");
        assert!(seat_detail_lines("junk")[0].contains("未运行"));
    }
}
