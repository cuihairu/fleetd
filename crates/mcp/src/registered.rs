//! TOOLFACE-001: the per-seat registration view of the fleetd MCP server.
//!
//! A seat sees MCP servers through the claude config file (`~/.claude.json`):
//! the top-level `mcpServers` block (user scope) applies to every project,
//! while `projects[<cwd>].mcpServers` (project scope) applies only to the
//! seat whose working directory matches. `fleetd mcp list` joins the ledger's
//! seat rows against that config and says, for each seat, whether its turns
//! would get the fleetd queue tools (registration only — no skill or tool
//! content audit).
//!
//! Same discipline as `stale::run_report`: a raw connection with no migrate,
//! because a diagnostic face must still describe the ledger when this binary
//! is the older side of a schema bump.

use serde_json::Value;

/// Where a seat's `fleetd` registration comes from.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Scope {
    /// Top-level `mcpServers` — applies to every seat on the box.
    User,
    /// `projects[<cwd>].mcpServers` — this seat's dir only.
    Project,
    /// Both blocks carry it: redundant but harmless registration.
    Both,
    /// Registered nowhere — the seat's turns get no queue tools.
    Missing,
}

impl Scope {
    /// The FLEETD column tag: `-` marks a seat with no registration.
    pub fn tag(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
            Scope::Both => "user+project",
            Scope::Missing => "-",
        }
    }
}

/// The `projects[<cwd>].mcpServers` block, or `None` when the config has no
/// entry for this working directory (or no `projects` map at all).
fn project_block<'a>(config: &'a Value, cwd: &str) -> Option<&'a Value> {
    config.get("projects")?.get(cwd)?.get("mcpServers")
}

fn has_fleetd(block: Option<&Value>) -> bool {
    matches!(block, Some(Value::Object(map)) if map.contains_key("fleetd"))
}

/// Which scopes register `fleetd` for a seat working in `cwd`.
pub fn fleetd_scope(config: &Value, cwd: &str) -> Scope {
    let user = has_fleetd(config.get("mcpServers"));
    let project = has_fleetd(project_block(config, cwd));
    match (user, project) {
        (true, true) => Scope::Both,
        (true, false) => Scope::User,
        (false, true) => Scope::Project,
        (false, false) => Scope::Missing,
    }
}

/// Every MCP server name visible to a seat: config-root user scope plus the
/// project-scope block for its cwd, deduplicated, sorted for stable output.
pub fn seat_servers(config: &Value, cwd: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for block in [config.get("mcpServers"), project_block(config, cwd)] {
        if let Some(Value::Object(map)) = block {
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort();
            for k in keys {
                if !names.contains(&k) {
                    names.push(k);
                }
            }
        }
    }
    names
}

/// One ledger seat joined against the config.
pub struct Row {
    pub seat: String,
    pub executor: String,
    pub cwd: String,
    pub scope: Scope,
    pub servers: Vec<String>,
}

/// The full report: header line, one aligned row per seat (alphabetical),
/// and a summary counting the seats that see fleetd.
pub fn render(config_label: &str, rows: &[Row]) -> String {
    let mut out = format!("config: {config_label}\n");
    out.push_str(&format!(
        "{:<18} {:<7} {:<13} servers\n",
        "SEAT", "EXEC", "FLEETD"
    ));
    for r in rows {
        out.push_str(&format!(
            "{:<18} {:<7} {:<13} {}\n",
            r.seat,
            r.executor,
            r.scope.tag(),
            r.servers.join(" "),
        ));
    }
    let seen = rows.iter().filter(|r| r.scope != Scope::Missing).count();
    out.push_str(&format!(
        "{seen}/{} seats see fleetd (`-` = not registered, turns there get no queue tools)\n",
        rows.len()
    ));
    out
}

/// The claude config this face reads: `$CLAUDE_CONFIG_DIR/.claude.json` when
/// the env override is set, else `~/.claude.json` (claude's own resolution).
pub fn config_path() -> std::path::PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => std::path::PathBuf::from(dir).join(".claude.json"),
        None => dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".claude.json"),
    }
}

/// `fleetd mcp list`: seats from the ledger (machine rows are hosts, not
/// seats), registration from the claude config. Always exits 0 — a missing
/// registration is a config state, not an error.
pub fn run_list() -> anyhow::Result<i32> {
    let c = rusqlite::Connection::open(store::ledger::db_path())?;
    let mut st = c.prepare(
        "SELECT seat, executor, cwd FROM seats WHERE executor != 'machine' ORDER BY seat",
    )?;
    let seats: Vec<(String, String, String)> = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    drop(st);

    let path = config_path();
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|_| "null".to_string());
    let config: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let rows: Vec<Row> = seats
        .into_iter()
        .map(|(seat, executor, cwd)| {
            let scope = fleetd_scope(&config, &cwd);
            let servers = seat_servers(&config, &cwd);
            Row {
                seat,
                executor,
                cwd,
                scope,
                servers,
            }
        })
        .collect();
    print!("{}", render(&path.display().to_string(), &rows));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> Value {
        json!({
            "mcpServers": {"fleetd": {"command": "fleetd", "args": ["mcp"]}},
            "projects": {
                "/home/u/workspaces/kode": {
                    "mcpServers": {"fleetd": {"command": "old"}, "t3": {}}
                },
                "/home/u/workspaces/solo": {
                    "mcpServers": {"t3": {}}
                },
            }
        })
    }

    #[test]
    fn scope_covers_all_four_shapes() {
        let c = config();
        // No project entry: user scope carries it.
        assert_eq!(fleetd_scope(&c, "/home/u/workspaces/beacon"), Scope::User);
        // Project entry also registers it: redundant both.
        assert_eq!(fleetd_scope(&c, "/home/u/workspaces/kode"), Scope::Both);
        // Project entry without fleetd: visible only through user scope.
        assert_eq!(fleetd_scope(&c, "/home/u/workspaces/solo"), Scope::User);
        // No user block at all, project has it.
        let bare = json!({"projects": {"/w": {"mcpServers": {"fleetd": {}}}}});
        assert_eq!(fleetd_scope(&bare, "/w"), Scope::Project);
        // Registered nowhere.
        assert_eq!(fleetd_scope(&Value::Null, "/w"), Scope::Missing);
    }

    #[test]
    fn seat_servers_merge_dedupe_and_sort() {
        let c = config();
        // kode: user fleetd + project fleetd(t3 sorted first) → dedup keeps
        // one fleetd, t3 sorted ahead.
        assert_eq!(
            seat_servers(&c, "/home/u/workspaces/kode"),
            vec!["fleetd".to_string(), "t3".to_string()]
        );
        // A dir with no project block still sees user scope.
        assert_eq!(
            seat_servers(&c, "/home/u/workspaces/beacon"),
            vec!["fleetd"]
        );
        // Null config: no servers anywhere.
        assert!(seat_servers(&Value::Null, "/w").is_empty());
    }

    #[test]
    fn render_marks_missing_and_counts_seen() {
        let rows = vec![
            Row {
                seat: "kode".into(),
                executor: "tmux".into(),
                cwd: "/home/u/workspaces/kode".into(),
                scope: Scope::Both,
                servers: vec!["fleetd".into(), "t3".into()],
            },
            Row {
                seat: "seep".into(),
                executor: "tmux".into(),
                cwd: "/home/u/workspaces/seep".into(),
                scope: Scope::Missing,
                servers: vec![],
            },
        ];
        let out = render("/home/u/.claude.json", &rows);
        assert!(out.starts_with("config: /home/u/.claude.json\n"));
        assert!(out.contains("kode"));
        assert!(out.contains("user+project"));
        assert!(out.contains("seep"));
        assert!(out.contains("1/2 seats see fleetd"));
        // The missing tag is exactly `-`, padded inside the FLEETD column.
        assert!(out.contains(&format!("{:<13}", "-")));
    }
}
