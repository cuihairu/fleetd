//! MCP server: exposes fleetd's control plane to coding agents (claude/codex/...).
//!
//! Built on rmcp (fleet-standard MCP SDK — no hand-rolled JSON-RPC, per global rule).
//! Mirrors the shape meshlet's agent MCP already compiles with locally:
//! `#[tool_handler(router=...)]` + `#[tool_router(router=tool_router)]` + `#[tool(...)]`
//! with `Json<T>` parameters and plain `String` returns.
//! Read-mostly surface: agents inspect dispatch status, seats, job stats; job
//! registration replaces hand-editing crontab. Dispatch is now one honest
//! write face — `fleet_dispatch` submits into task_queue (SEAT-DISPATCH-MCP-001,
//! 2026-12-03 user order: agents dispatch via MCP, never tmux send-keys);
//! pkgmgr source switching rides the same rule (`pkgmgr_set_source`).
//!
//! Run with `fleetd mcp` (stdio transport); register with:
//!   claude mcp add fleetd -- /home/cui/workspaces/fleetd/target/release/fleetd mcp

use anyhow::Context as _;
use fleetd_core::config::FleetConfig;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use serde::Deserialize;

/// Tools exposed to agents.
#[derive(Debug, Clone)]
pub struct FleetMcp {
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct SeatQuery {
    /// Seat name; omit to list every seat with recent activity.
    #[serde(default)]
    pub seat: Option<String>,
}

/// Queue heartbeat/done parameters (D-4 seat protocol, 2026-11-29).
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct QueueDoneQuery {
    /// Job id from the task header `[fleetd-job] id=...` line.
    pub id: String,
    /// Seat name claiming completion.
    pub seat: String,
    /// Path to acceptance evidence (screenshot/test output/commit hash file).
    pub evidence: String,
}

/// Seat knowledge base (SEATKB-001) parameters.
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct KbReadQuery {
    /// Seat name (seat == repo name in the fleet convention).
    pub seat: String,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct KbSearchQuery {
    /// Seat name whose lessons/decisions are searched.
    pub seat: String,
    /// Case-insensitive substring to find (pit keyword, decision id...).
    pub query: String,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct QueueHeartbeatQuery {
    /// Job id from the task header `[fleetd-job] id=...` line.
    pub id: String,
    /// Seat name holding the job.
    pub seat: String,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct JobAddQuery {
    /// Unique job name.
    pub name: String,
    /// Schedule: cron 5-field ("*/5 * * * *") or "every 15m".
    pub schedule: String,
    /// Shell command to run.
    pub command: String,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct JobNameQuery {
    /// Job name (exact). Omit for all jobs.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct MemoryQuery {
    /// Filter by owning seat; omit to include every seat plus global notes.
    #[serde(default)]
    pub seat: Option<String>,
    /// Filter by tag (blocker / decision / credgap / ...).
    #[serde(default)]
    pub tag: Option<String>,
    /// Max rows (default 20).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct ReviewListQuery {
    /// Filter by seat; omit to list the whole fleet's review backlog.
    #[serde(default)]
    pub seat: Option<String>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct ReviewDecideQuery {
    /// Dispatch id, as reported by fleet_review_list.
    pub id: i64,
    /// true = pass the gate (dispatch lands done); false = bounce it back to the seat.
    pub pass: bool,
    /// Evidence path when passing (command output / screenshot / test log). REQUIRED on pass — no evidence, no done.
    #[serde(default)]
    pub evidence: Option<String>,
    /// What failed and why, when failing. REQUIRED on fail.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct HostFactsQuery {
    /// Host name (ssh alias or 'local'), e.g. "work-runner", "openclaw", "shanghai-pve".
    pub host: String,
}

/// RES-CAPS-001 capability query parameters: comma-separated tokens,
/// every token must be covered by a returned resource row.
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct CapsQuery {
    /// Required caps, e.g. "android-real" or "ios-sign,test:openwrt".
    pub caps: String,
}

/// RES-DISCOVER-001 host capability profile parameters.
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct HostProfileQuery {
    /// Host name (ssh alias or 'local'), e.g. "local", "work-runner", "openclaw".
    pub host: String,
    /// Force a re-probe even when the cached profile still matches.
    #[serde(default)]
    pub fresh: bool,
}

/// Exit code of a `fleetd mcp` that found itself older than the ledger
/// (EX_TEMPFAIL: nothing is wrong with the request, the server is stale).
pub const STALE_EXIT_CODE: i32 = 75;

/// Open the ledger for a tool call (MCP-SCHEMA-STALE). Same as
/// `store::ledger::open()` except for the one failure a running server can
/// never outlive — a ledger newer than this binary. Its binary was frozen at
/// start, so every call would fail the same way until the host restarts it;
/// answering "ledger error" forever is invisible to every seat holding the
/// server. So the caller gets the reconnect hint (see `ledger_error_text`)
/// and the process exits with `STALE_EXIT_CODE` right after that response
/// is written. A dead server is a reconnect; a mute one is a stalled fleet.
pub(crate) fn open_ledger() -> anyhow::Result<rusqlite::Connection> {
    let r = store::ledger::open();
    if let Err(e) = &r {
        if let Some(sn) = store::ledger::schema_newer(e) {
            eprintln!(
                "fleetd mcp: ledger is schema v{} but this server binary supports v{} — exiting with {STALE_EXIT_CODE} \
                 so the host restarts it on the current binary (reconnect the MCP server)",
                sn.current, sn.supported
            );
            schedule_stale_exit();
        }
    }
    r
}

/// Exit the process shortly after the in-flight tool response is written.
/// Never inside this crate's tests.
fn schedule_stale_exit() {
    if cfg!(test) {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(500));
        std::process::exit(STALE_EXIT_CODE);
    });
}

/// What a tool prints when the ledger cannot be opened: the error, plus the
/// reconnect hint in the schema-newer case (the process is already exiting).
pub fn ledger_error_text(e: &anyhow::Error) -> String {
    match store::ledger::schema_newer(e) {
        Some(sn) => format!(
            "{e} — this MCP server was built for schema v{} and cannot read v{}: reconnect it \
             (`/mcp` → fleetd → reconnect) so it restarts on the current binary",
            sn.supported, sn.current
        ),
        None => e.to_string(),
    }
}

/// Startup probe for `fleetd mcp` (MCP-SCHEMA-STALE): refuse to serve on a
/// ledger this binary is too old for. `Ok(())` for every other outcome — a
/// missing ledger is created by the open, any other failure is left to the
/// tools that need one. `Err(text)` carries the one-line operator hint.
pub fn stale_at_startup() -> Result<(), String> {
    match store::ledger::open() {
        Err(e) => match store::ledger::schema_newer(&e) {
            Some(sn) => Err(format!(
                "fleetd mcp: ledger is schema v{} but this binary supports v{} — not serving; \
                 it would fail every call. Reconnect the MCP server on the current binary (exit {STALE_EXIT_CODE}).",
                sn.current, sn.supported
            )),
            None => Ok(()),
        },
        Ok(_) => Ok(()),
    }
}

impl FleetMcp {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }
}

impl Default for FleetMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for FleetMcp {}

#[tool_router(router = tool_router)]
impl FleetMcp {
    /// Seat dispatch status: recent (1d) fired/done/inflight/stalled/partial counts.
    #[tool(
        name = "seat_status",
        description = "Fleet seat status: recent dispatch counts and outcomes for a seat (omit name for all). Counts include the adversarial-review backlog (review/review_failed). Read-only."
    )]
    pub async fn seat_status(&self, Parameters(query): Parameters<SeatQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let mut out = String::new();
        let rows = match store::ledger::progress(&c, 1) {
            Ok(r) => r,
            Err(e) => return format!("progress error: {e}"),
        };
        for r in rows {
            if let Some(want) = &query.seat {
                if &r.seat != want {
                    continue;
                }
            }
            out.push_str(&format!(
                "{} fired={} done={} inflight={} stalled={} partial={} review={} review_failed={}\n",
                r.seat, r.fired, r.completed, r.inflight, r.stalled, r.partial, r.review,
                r.review_failed
            ));
        }
        if out.is_empty() {
            out.push_str("(no dispatch activity in the last day)\n");
        }
        out
    }

    /// Queue heartbeat (D-4 seat protocol): call once per working round while
    /// holding a queued job. Missing heartbeats for 45min requeue the job.
    #[tool(
        name = "queue_heartbeat",
        description = "Fleet queue liveness tick: call this once per working round while you hold a job (id from the task header [fleetd-job] line). Skipping it for 45min requeues your job."
    )]
    pub async fn queue_heartbeat(&self, Parameters(q): Parameters<QueueHeartbeatQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        match store::queue::heartbeat(&c, &q.id, &q.seat) {
            Ok(true) => "heartbeat ok".into(),
            Ok(false) => "not the claim owner (or job not in claimed/delivered)".into(),
            Err(e) => format!("heartbeat error: {e}"),
        }
    }

    /// Queue done (D-4): mark your job complete — evidence path is required
    /// (screenshot/test output/commit file). Only the claim owner can mark done.
    #[tool(
        name = "queue_done",
        description = "Fleet queue completion: mark your job done with the acceptance evidence path (screenshot/test output/commit file). Only the seat that claimed the job can mark it done; the gate reviews the evidence."
    )]
    pub async fn queue_done(&self, Parameters(q): Parameters<QueueDoneQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let row = match store::queue::get_row(&c, &q.id) {
            Ok(r) => r,
            Err(e) => return format!("job lookup error: {e}"),
        };
        if row.claimed_by.as_deref() != Some(q.seat.as_str()) {
            return format!(
                "refused: job {} is claimed by {:?}, not {} — only the claim owner marks done",
                q.id, row.claimed_by, q.seat
            );
        }
        // GATE-QUEUE-E2E-001 follow-up: route through the same gate-aware
        // face as the CLI (`store::queue::request_done`) instead of a bare
        // UPDATE. The old direct write let an MCP seat close an adversarial
        // ticket without the checker ever running — found live when the
        // production green probe closed as done in seconds with no review
        // stamp. request_done validates the evidence reference, consults
        // the acceptance gate, and CAS-guards the state transition.
        match store::queue::request_done(&c, &q.id, q.seat.as_str(), q.evidence.as_str()) {
            Ok(outcome) => match outcome {
                store::queue::DoneOutcome::DirectDone => {
                    format!("job {} marked done (evidence: {})", q.id, q.evidence)
                }
                store::queue::DoneOutcome::Review => format!(
                    "job {} handed to review — the gate checker will verify it; evidence: {}",
                    q.id, q.evidence
                ),
            },
            Err(e) => format!("refused: {}", ledger_error_text(&e)),
        }
    }

    /// Queue list (read-only): your outstanding jobs and their states.
    #[tool(
        name = "queue_list",
        description = "Fleet queue listing: jobs with status/claim/attempt. Pass no filter for the latest 16."
    )]
    pub async fn queue_list_mcp(&self) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let rows = store::queue::list(&c, None, 16).unwrap_or_default();
        let mut out = String::new();
        for r in rows {
            out.push_str(&format!(
                "{} repo={} status={} by={} attempt={}\n",
                r.id,
                r.repo,
                r.status,
                r.claimed_by.as_deref().unwrap_or("-"),
                r.attempt
            ));
        }
        if out.is_empty() {
            out.push_str("(queue empty)\n");
        }
        // LOADGUARD-001: local water level + gate word ride along on every
        // queue read, so agents see the dispatch climate without a call.
        if let Ok(Some((s, g))) = store::loadsample::latest(&c, "local") {
            out.push_str(&format!(
                "load local: cpu={:.1} mem={:.1} disk={:.1} gate={}\n",
                s.cpu_pct,
                s.mem_pct,
                s.disk_pct,
                g.as_str().to_uppercase()
            ));
        }
        out
    }

    /// Seat knowledge base quick sheet (SEATKB-001): the KB.md every new
    /// session gets injected — project, key commands, pit TOP5, decisions,
    /// current state.
    #[tool(
        name = "kb_read",
        description = "Seat knowledge base (SEATKB-001): return the seat's KB.md quick sheet (project/key commands/pit TOP5/decisions/state). None when the seat has no KB yet."
    )]
    pub async fn kb_read(&self, Parameters(q): Parameters<KbReadQuery>) -> String {
        match store::kb::read_kb(&q.seat) {
            Some(text) => text,
            None => format!("(no KB for {} — run: fleetd kb init {})", q.seat, q.seat),
        }
    }

    /// Search one seat's KB: lessons/, decisions/ and KB.md pit list.
    #[tool(
        name = "kb_search",
        description = "Search a seat's knowledge base (SEATKB-001): case-insensitive substring over lessons/, decisions/ and KB.md. Returns file: matching-line rows; empty list = no hit."
    )]
    pub async fn kb_search(&self, Parameters(q): Parameters<KbSearchQuery>) -> String {
        let hits = store::kb::search(&q.seat, &q.query);
        if hits.is_empty() {
            return format!("(no hit for `{}` in {} KB)", q.query, q.seat);
        }
        hits.join("
")
    }

    /// RES-DISCOVER-001: one host's full capability profile — hardware,
    /// compilers, language runtimes, desktop apps, package managers, LLM
    /// gateways (read-only GET only, never any key material). Cached by the
    /// resource-row signature; set fresh=true to force a re-probe.
    #[tool(
        name = "ops.host-profile",
        description = "One host's full capability profile (JSON): CPU/mem/disk/GPU hardware, compilers, language runtimes with versions+paths, desktop apps, package managers, and reachable LLM gateways (read-only /v1/models probe, no keys). Run `fleetd resources profile <host>` for the human view."
    )]
    pub async fn ops_host_profile(&self, Parameters(q): Parameters<HostProfileQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        if let Err(e) = store::resources::init(&c) {
            return format!("resources init error: {e}");
        }
        let os = probe::probe::FLEET_HOSTS
            .iter()
            .find(|(n, _)| *n == q.host.as_str())
            .map(|(_, os)| *os)
            .unwrap_or(probe::probe::HostOs::Linux);
        match probe::discover::profile_face(&c, &q.host, os, q.fresh) {
            Ok((p, from_cache)) => {
                let source = if from_cache { "cached" } else { "fresh" };
                format!("[{source}] {}", serde_json::to_string(&p).unwrap_or_default())
            }
            Err(e) => format!("profile error: {e:#}"),
        }
    }

    /// One host's full fact sheet from the resources ledger (FLEETD-RES-002).
    /// This is the sanctioned way to answer machine-capability questions:
    /// query here first, escalate to `fleetd resources probe` when stale —
    /// direct ssh hand-probing is banned (the criticism this tool root-fixes).
    #[tool(
        name = "ops.host-facts",
        description = "One host's full fact sheet: reachability, installed tools, container daemon states (docker/podman online + server version), host carrier (native-linux/wsl2/docker-desktop), PVE capacity (vm/lxc counts). Read-only; if the answer looks stale, run `fleetd resources probe [host]` first."
    )]
    pub async fn ops_host_facts(&self, Parameters(query): Parameters<HostFactsQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        if let Err(e) = store::resources::init(&c) {
            return format!("resources init error: {e}");
        }
        let rows = match store::resources::query(&c, None, Some(&query.host)) {
            Ok(r) => r,
            Err(e) => return format!("resources query error: {e}"),
        };
        if rows.is_empty() {
            return format!(
                "{}: no facts recorded (run `fleetd resources probe {}` first)",
                query.host, query.host
            );
        }
        let mut out = format!("host: {}\n", query.host);
        if let Some(h) = rows.iter().find(|r| r.kind == "host") {
            out.push_str(&format!("state: {} ({})\n", h.state, h.detail));
        }
        let tools: Vec<String> = rows
            .iter()
            .filter(|r| r.kind == "tool" && !r.name.ends_with("-daemon") && r.name != "carrier")
            .map(|r| format!("{} ({})", r.name, r.detail))
            .collect();
        out.push_str(&format!("tools({}): {}\n", tools.len(), tools.join(", ")));
        for r in rows.iter().filter(|r| r.name.ends_with("-daemon")) {
            out.push_str(&format!(
                "daemon {} {}: {}\n",
                r.name.trim_end_matches("-daemon"),
                r.state,
                r.detail
            ));
        }
        if let Some(car) = rows.iter().find(|r| r.name == "carrier") {
            out.push_str(&format!("carrier: {}\n", car.detail));
        }
        for r in rows.iter().filter(|r| r.kind == "vm") {
            out.push_str(&format!("vm {} {}: {}\n", r.name, r.state, r.detail));
        }
        for r in rows.iter().filter(|r| r.kind == "device") {
            let held = if r.holder.is_empty() {
                String::new()
            } else {
                format!(" (held by {})", r.holder)
            };
            out.push_str(&format!(
                "device {} {}: {}{}\n",
                r.name, r.state, r.detail, held
            ));
        }
        out
    }

    /// Resources whose caps cover ALL the given tokens (RES-CAPS-001).
    /// The sanctioned way to answer "which host/device can do X" — the
    /// same coverage rule the dispatch gate applies when a task declares
    /// `[requires: …]`.
    #[tool(
        name = "ops.caps-query",
        description = "Find hosts/devices whose capability tags cover ALL given tokens (comma-separated). Caps come from tool probes (cargo/go/node...), android device profiles (android/android-real/android-emu/android-<arch>), and manual `fleetd resources register`. Read-only; run `fleetd resources probe [host]` first when facts look stale."
    )]
    pub async fn ops_caps_query(&self, Parameters(q): Parameters<CapsQuery>) -> String {
        let caps: Vec<String> = q
            .caps
            .split([',', '，'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if caps.is_empty() {
            return "caps query needs at least one token".to_string();
        }
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        if let Err(e) = store::resources::init(&c) {
            return format!("resources init error: {e}");
        }
        let rows = match store::resources::query_by_caps(&c, &caps) {
            Ok(r) => r,
            Err(e) => return format!("resources query error: {e}"),
        };
        if rows.is_empty() {
            return format!("(no resource covers all caps: {})", caps.join(", "));
        }
        rows.iter()
            .map(|r| {
                format!(
                    "{}/{} {}: state={} holder={} caps={} detail={}",
                    r.host, r.name, r.kind, r.state, r.holder, r.caps, r.detail
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Adversarial-review backlog (FLEETD-GATE-001): dispatches whose seat
    /// reported completion but which await a checker's pass/fail decision.
    #[tool(
        name = "fleet_review_list",
        description = "List dispatches awaiting adversarial review (state review/review_failed): seat, task, baseline→head, rejections, evidence. Decided via fleet_review_decide. Read-only."
    )]
    pub async fn fleet_review_list(
        &self,
        Parameters(query): Parameters<ReviewListQuery>,
    ) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        // Stale watchdog: reviews waiting >24h raise one review_stale event
        // each so the board sees overdue checks (never auto-passes).
        let _ = store::ledger::review_stale_alerts(&c);
        let rows = match store::ledger::review_list(&c) {
            Ok(r) => r,
            Err(e) => return format!("review list error: {e}"),
        };
        let arr: Vec<serde_json::Value> = rows
            .iter()
            .filter(|r| query.seat.as_deref().map(|s| r.seat == s).unwrap_or(true))
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "seat": r.seat,
                    "tag": r.tag,
                    "state": r.state,
                    "acceptance": r.acceptance,
                    "baseline_head": r.baseline_head,
                    "head_at_finish": r.head_at_finish,
                    "fired_at": r.fired_at,
                    "finished_at": r.finished_at,
                    "reject_count": r.reject_count,
                    "review_note": r.review_note,
                    "evidence_path": r.evidence_path,
                })
            })
            .collect();
        serde_json::to_string(&arr).unwrap_or_else(|e| format!("serialize error: {e}"))
    }

    /// Decide a review (FLEETD-GATE-001): pass lands the dispatch as done
    /// WITH evidence (mandatory — no evidence, no done); fail bounces it
    /// back to the seat with a recorded reason (>=2 rejections escalate).
    #[tool(
        name = "fleet_review_decide",
        description = "Decide an adversarial review: pass=true requires evidence path (no evidence, no done); pass=false requires reason (dispatch bounces back to the seat, >=2 rejections escalate to the orchestrator)."
    )]
    pub async fn fleet_review_decide(
        &self,
        Parameters(query): Parameters<ReviewDecideQuery>,
    ) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        if query.pass {
            let evidence = query
                .evidence
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(evidence) = evidence else {
                return "refused: evidence path required to pass (no evidence, no done)".into();
            };
            match store::ledger::review_pass(&c, query.id, evidence) {
                Ok(()) => format!(
                    "dispatch {} passed the gate -> done (evidence: {evidence})",
                    query.id
                ),
                Err(e) => format!("refused: {e}"),
            }
        } else {
            let reason = query
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(reason) = reason else {
                return "refused: reason required to fail a review".into();
            };
            match store::ledger::review_fail(&c, query.id, reason) {
                Ok(true) => format!(
                    "dispatch {} bounced back to the seat (reason: {reason}); ESCALATED to orchestrator (>=2 rejections)",
                    query.id
                ),
                Ok(false) => format!("dispatch {} bounced back to the seat (reason: {reason})", query.id),
                Err(e) => format!("refused: {e}"),
            }
        }
    }

    /// List scheduled jobs with schedule, enabled flag and run counts.
    #[tool(
        name = "job_list",
        description = "List fleetd scheduled jobs with schedule and run counts. Read-only."
    )]
    pub async fn job_list(&self) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let mut st = match c.prepare(
            "SELECT j.name, j.schedule, j.enabled,
                    (SELECT COUNT(*) FROM job_runs r WHERE r.job_id = j.id),
                    j.command
             FROM jobs j ORDER BY j.name",
        ) {
            Ok(s) => s,
            Err(e) => return format!("prepare error: {e}"),
        };
        let rows: Vec<(String, String, i64, i64, String)> = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .and_then(|m| m.collect::<std::result::Result<Vec<_>, _>>())
            .unwrap_or_default();
        let mut out = String::from("name | schedule | enabled | runs | command\n");
        for (name, schedule, enabled, runs, command) in rows {
            out.push_str(&format!(
                "{name} | {schedule} | {} | {runs} | {command}\n",
                if enabled == 1 { "yes" } else { "no" }
            ));
        }
        out
    }

    /// Register a scheduled shell job (cron or interval), replacing crontab edits.
    #[tool(
        name = "job_add",
        description = "Register a scheduled shell job (cron 5-field like '*/5 * * * *', or interval like 'every 15m'). Use this INSTEAD of editing crontab: runs are tracked with statistics in the fleet ledger."
    )]
    pub async fn job_add(&self, Parameters(query): Parameters<JobAddQuery>) -> String {
        let parsed = match fleetd_core::schedule::parse_schedule(&query.schedule) {
            Ok(p) => p,
            Err(e) => return format!("bad schedule: {e}"),
        };
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let display = match parsed {
            fleetd_core::schedule::Schedule::Cron(x) => x,
            fleetd_core::schedule::Schedule::Interval { minutes } => format!("every {minutes}m"),
        };
        match c.execute(
            "INSERT INTO jobs(name,schedule,command,enabled,created_at) VALUES(?1,?2,?3,1,?4)
             ON CONFLICT(name) DO UPDATE SET schedule=excluded.schedule, command=excluded.command",
            rusqlite::params![query.name, display, query.command, now],
        ) {
            Ok(_) => format!("job saved: {} ({})", query.name, display),
            Err(e) => format!("save error: {e}"),
        }
    }

    /// Dispatch a natural-language task into the task queue (SEAT-DISPATCH-MCP-001,
    /// 2026-12-03 user order: agents dispatch via MCP, not tmux send-keys).
    /// The row lands like any user-source submit; the dispatcher assigns it to
    /// the repo's seat, the seat claims it and reports via queue heartbeat/done.
    #[tool(
        name = "fleet_dispatch",
        description = "Dispatch a natural-language task into the task queue (task_queue) for a repo/seat. The dispatcher assigns it; the seat sees the [fleetd-job] id and reports via queue heartbeat/done. Params: repo, task, priority (0 highest..9 lowest, default 2), source (default mcp). Gated seats are refused."
    )]
    pub async fn fleet_dispatch(&self, Parameters(q): Parameters<DispatchQuery>) -> String {
        exec_face_text(move || {
            let c = open_ledger().map_err(|e| anyhow::anyhow!("{}", ledger_error_text(&e)))?;
            if store::ledger::is_disabled(&c, &q.repo)
                .unwrap_or(false)
            {
                anyhow::bail!(
                    "{} is GATED — fleetd seat enable {} first",
                    q.repo,
                    q.repo
                );
            }
            let id = store::queue::submit_with(
                &c,
                store::queue::SubmitOpts {
                    task_file: "inline://mcp-dispatch",
                    repo: &q.repo,
                    priority: q.priority.unwrap_or(2),
                    preemptible: false,
                    source: q.source.as_deref().unwrap_or("mcp"),
                    kind: None,
                    dedup_key: None,
                    body: Some(&q.task),
                    note: None,
                },
            )
            .map_err(|e| anyhow::anyhow!("submit failed: {e}"))?;
            Ok(format!(
                "queued {id} (repo {}, pri {}) — the seat claims it via queue claim; \
                 track with fleet_queue_list, finish with queue heartbeat/done",
                q.repo,
                q.priority.unwrap_or(2)
            ))
        })
    }

    /// pkgmgr set-source over MCP (SEAT-DISPATCH-MCP-001 missing face): same
    /// backup → apply → verify-read-back face as the CLI, over the hostexec
    /// transport. Switch or --restore; the verified post-state comes back.
    #[tool(
        name = "pkgmgr_set_source",
        description = "Switch a package manager's source on a fleet host to a built-in mirror (backup + apply + verify via read-back), or restore=true to roll back from the pre-change backup. Same face as `fleetd pkgmgr set-source`. Params: host, mgr, mirror (catalog name like npmmirror; required unless restore), restore."
    )]
    pub async fn pkgmgr_set_source(&self, Parameters(q): Parameters<SetSourceQuery>) -> String {
        exec_face_text(move || {
            let cfg = FleetConfig::load(None)?;
            let host = fleetd_core::hostexec::resolve(&cfg, &q.host)?;
            let os = host.os.clone();
            let run = |cmd: &str| -> Result<String, String> {
                let out = fleetd_core::hostexec::run_checked(
                    &host,
                    cmd,
                    fleetd_core::hostexec::DEFAULT_TIMEOUT_SECS,
                )
                .map_err(|e| e.to_string())?;
                let exit = out
                    .exit_code
                    .map(|c| c as i64)
                    .unwrap_or(if out.timed_out { 124 } else { 1 });
                if exit != 0 {
                    return Err(format!(
                        "exit {exit}: {}\n--- stderr ---\n{}",
                        out.stdout, out.stderr
                    ));
                }
                Ok(out.stdout)
            };
            let summary = if q.restore {
                pkgmgr::setsource::apply_restore(&os, &q.mgr, run)
                    .map_err(|e| anyhow::anyhow!("{e}"))?
            } else {
                let mirror = q.mirror.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("mirror is required unless restore=true")
                })?;
                pkgmgr::setsource::apply_set_source(&os, &q.mgr, mirror, run)
                    .map_err(|e| anyhow::anyhow!("{e}"))?
            };
            let _ = open_ledger().and_then(|c| {
                store::oplog::record(&c, &host.name, "pkgmgr_set_source", &q.mgr, &summary, 0, 0)
            });
            Ok(summary)
        })
    }

    /// Run statistics for one job (or all jobs).
    #[tool(
        name = "job_stats",
        description = "Run statistics (runs / ok / avg seconds / last run time) for a scheduled job, or all jobs when name is omitted."
    )]
    pub async fn job_stats(&self, Parameters(query): Parameters<JobNameQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let mut st = match c.prepare(
            "SELECT j.name, COUNT(r.id), SUM(r.exit_code=0),
                    ROUND(AVG(r.finished-r.started),1), MAX(r.started)
             FROM jobs j JOIN job_runs r ON r.job_id=j.id
             WHERE (?1 IS NULL OR j.name=?1)
             GROUP BY j.name ORDER BY j.name",
        ) {
            Ok(s) => s,
            Err(e) => return format!("prepare error: {e}"),
        };
        let rows: Vec<(String, i64, i64, f64, i64)> = st
            .query_map(rusqlite::params![query.name], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .and_then(|m| m.collect::<std::result::Result<Vec<_>, _>>())
            .unwrap_or_default();
        let mut out = String::from("name | runs | ok | avg_sec | last\n");
        for (name, runs, ok, avg, last) in rows {
            let t = fleetd_core::schedule::ts(last)
                .format("%m-%d %H:%M")
                .to_string();
            out.push_str(&format!("{name} | {runs} | {ok} | {avg} | {t}\n"));
        }
        out
    }

    /// Remove a scheduled job (history of runs stays).
    #[tool(
        name = "job_remove",
        description = "Remove a scheduled job by name. Run history is kept."
    )]
    pub async fn job_remove(&self, Parameters(query): Parameters<JobNameQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        match c.execute(
            "DELETE FROM jobs WHERE name=?1",
            rusqlite::params![query.name],
        ) {
            Ok(0) => format!("no such job: {:?}", query.name),
            Ok(_) => format!("job removed: {:?}", query.name),
            Err(e) => format!("remove error: {e}"),
        }
    }

    /// Query fleet-memory notes (docs/agent-support.md §4.2): convention-keyed
    /// notes any writer can attach, e.g. `seat:<name>:blocked`. Read-only —
    /// writes go through the CLI / PUT face.
    #[tool(
        name = "fleet_memory_query",
        description = "Query fleet-memory notes (convention keys like seat:<name>:blocked, tags like blocker/decision). Read-only; seat/tag/limit all optional."
    )]
    pub async fn fleet_memory_query(&self, Parameters(query): Parameters<MemoryQuery>) -> String {
        let c = match open_ledger() {
            Ok(c) => c,
            Err(e) => return format!("ledger error: {}", ledger_error_text(&e)),
        };
        let rows = match store::ledger::memory_list(
            &c,
            query.seat.as_deref().filter(|s| !s.is_empty()),
            query.tag.as_deref().filter(|s| !s.is_empty()),
            query.limit.unwrap_or(20).clamp(1, 500) as i64,
        ) {
            Ok(r) => r,
            Err(e) => return format!("memory query error: {e}"),
        };
        let arr: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "key": r.key,
                    "seat": r.seat,
                    "tag": r.tag,
                    "content": r.content,
                    "source": r.source,
                    "updated_at": r.updated_at,
                })
            })
            .collect();
        serde_json::to_string(&arr).unwrap_or_else(|e| format!("serialize error: {e}"))
    }

    /// Remote execution face (FLEETD-HOSTRUN-001): run one command on a
    /// registered host. Output is cleaned (ANSI/banner noise stripped) and
    /// exit code verified — failures carry the raw streams back.
    #[tool(
        name = "host_run",
        description = "Run one command on a registered fleet host (fleetd host run). Cleaned output + exit code. timeout_secs default 60; timeout kills the session and reports TIMEOUT."
    )]
    pub async fn host_run(&self, Parameters(q): Parameters<HostRunQuery>) -> String {
        exec_face_text(move || {
            let cfg = FleetConfig::load(None)?;
            let host = fleetd_core::hostexec::resolve(&cfg, &q.host)?;
            let to = q
                .timeout_secs
                .unwrap_or(fleetd_core::hostexec::DEFAULT_TIMEOUT_SECS);
            let out = fleetd_core::hostexec::run_checked(&host, &q.command, to)?;
            let combined = if out.stderr.is_empty() {
                out.stdout.clone()
            } else {
                format!("{}\n--- stderr ---\n{}", out.stdout, out.stderr)
            };
            let exit =
                out.exit_code
                    .map(|c| c as i64)
                    .unwrap_or(if out.timed_out { 124 } else { 1 });
            let _ = open_ledger().and_then(|c| {
                store::oplog::record(
                    &c,
                    &host.name,
                    "run",
                    &q.command,
                    &combined,
                    exit,
                    out.duration_ms as i64,
                )
            });
            Ok(out.stdout)
        })
    }

    /// Push a PowerShell script (raw body) to a Windows host, execute, clean
    /// up. Replaces hand-rolled scp+ssh powershell chains.
    #[tool(
        name = "host_ps1",
        description = "Push and execute a PowerShell script on a Windows fleet host (fleetd host ps1). Pass the raw script body; it lands under a hashed name, runs with -NoProfile, and is deleted after. Progress noise is silenced."
    )]
    pub async fn host_ps1(&self, Parameters(q): Parameters<HostPs1Query>) -> String {
        exec_face_text(move || {
            let cfg = FleetConfig::load(None)?;
            let host = fleetd_core::hostexec::resolve(&cfg, &q.host)?;
            let tmp = std::env::temp_dir().join(format!(
                "fleetd-mcp-ps1-{}.ps1",
                fleetd_core::hostexec::hash8(&q.script)
            ));
            std::fs::write(&tmp, &q.script)?;
            let to = q
                .timeout_secs
                .unwrap_or(fleetd_core::hostexec::DEFAULT_TIMEOUT_SECS);
            let out = fleetd_core::hostexec::ps1(&host, &tmp, to);
            let _ = std::fs::remove_file(&tmp);
            let out = out?;
            let exit =
                out.exit_code
                    .map(|c| c as i64)
                    .unwrap_or(if out.timed_out { 124 } else { 1 });
            let _ = open_ledger().and_then(|c| {
                store::oplog::record(
                    &c,
                    &host.name,
                    "ps1",
                    &tmp.display().to_string(),
                    &out.stdout,
                    exit,
                    out.duration_ms as i64,
                )
            });
            Ok(out.stdout)
        })
    }

    /// Screenshot a host's interactive desktop (Windows via the schtasks
    /// interactive channel — ssh-direct capture comes back black). Returns
    /// the local png path on the flagship.
    #[tool(
        name = "host_shot",
        description = "Screenshot a fleet host's interactive desktop (fleetd host shot). Windows uses the schtasks interactive channel (avoids the ssh black-frame trap); macOS/Linux use native capture. Returns the local png path."
    )]
    pub async fn host_shot(&self, Parameters(q): Parameters<HostShotQuery>) -> String {
        exec_face_text(move || {
            let cfg = FleetConfig::load(None)?;
            let host = fleetd_core::hostexec::resolve(&cfg, &q.host)?;
            let dir = dirs::home_dir()
                .context("home dir")?
                .join(".fleetd")
                .join("shots");
            std::fs::create_dir_all(&dir)?;
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let out = dir.join(format!("{}-{ts}.png", host.name));
            let started = std::time::Instant::now();
            fleetd_core::hostexec::shot(&host, &out, fleetd_core::hostexec::DEFAULT_TIMEOUT_SECS)?;
            let _ = open_ledger().and_then(|c| {
                store::oplog::record(
                    &c,
                    &host.name,
                    "shot",
                    &out.display().to_string(),
                    &format!("saved {}", out.display()),
                    0,
                    started.elapsed().as_millis() as i64,
                )
            });
            Ok(out.display().to_string())
        })
    }

    /// Remote execution over the iroh exec channel (IROH-002): ALPN
    /// `fleetd/exec/1`, one request frame in, one structured result frame
    /// back. Same run + audit faces as `host_run` on the target; the
    /// target refuses strangers (an EndpointId no heartbeat registered), so
    /// the host must have sent at least one heartbeat first. `local` takes
    /// the local path (no connection). Returns the result JSON plus `via`.
    #[tool(
        name = "iroh_exec",
        description = "Run one command on a fleet host over the iroh exec channel (no ssh). host = fleet host name with a registered EndpointId, or 'local'. Returns JSON {exit, stdout, stderr, stdout_cut, stderr_cut, stdout_len, stderr_len, elapsed_ms, truncated, error, via, endpoint} with decoded streams (each stream's text capped at 256 KiB: stdout_cut says so, stdout_len is the whole size; use the CLI --json for the whole output); exit 124 = killed by timeout_ms, 126 = refused (unknown peer)."
    )]
    pub async fn iroh_exec(&self, Parameters(q): Parameters<IrohExecQuery>) -> String {
        exec_face_text(move || {
            let secret = scheduler::iroh_face::load_or_create_secret(
                &scheduler::iroh_face::secret_file_path(),
            )?;
            let self_id = secret.public();
            let req = fleetd_core::iroh_proto::ExecRequest {
                cmd: q.command.clone(),
                timeout_ms: q.timeout_ms,
                workdir: q.workdir.clone(),
            };
            // `local` and this ship's own name never touch the ledger: a
            // peer's heartbeat claim can park a remote EndpointId under
            // them (IROH-002, see claim_registrable).
            let (id, via) = if q.host == "local" || q.host == scheduler::iroh_face::self_host() {
                (self_id, "local")
            } else {
                let c = open_ledger().map_err(|e| anyhow::anyhow!(ledger_error_text(&e)))?;
                let id: iroh::EndpointId = store::iroh::endpoint_get(&c, &q.host)?
                    .with_context(|| {
                        format!(
                            "host {:?} has no pinned EndpointId (pin it with fleetd iroh trust, config iroh_id or FLEETD_IROH_TRUST)",
                            q.host
                        )
                    })?
                    .parse()
                    .context("ledger holds a malformed endpoint id")?;
                if id == self_id {
                    (id, "local")
                } else {
                    (id, "direct")
                }
            };
            let res = if via == "local" {
                scheduler::iroh_face::exec_local(&req)
            } else {
                let hint: Option<std::net::SocketAddr> = match q.addr.as_deref() {
                    Some(a) if !a.is_empty() => {
                        Some(a.parse().context("invalid addr (want ip:port)")?)
                    }
                    _ => None,
                };
                scheduler::iroh_face::exec_remote(&secret, id, hint, &req)
                    .map_err(|e| anyhow::anyhow!("unreachable: {id}: {e:#}"))?
            };
            // Agents read text, not the wire: decoded streams (capped —
            // the frame itself carries the whole output as
            // stdout_b64/stderr_b64, IROH-006) plus the routing facts.
            let (stdout, stderr) = (res.stdout(), res.stderr());
            let (stdout, stdout_cut) = cap_text(&stdout);
            let (stderr, stderr_cut) = cap_text(&stderr);
            let v = serde_json::json!({
                "exit": res.exit,
                "stdout": stdout,
                "stderr": stderr,
                "stdout_cut": stdout_cut,
                "stderr_cut": stderr_cut,
                "stdout_len": res.stdout_bytes().len(),
                "stderr_len": res.stderr_bytes().len(),
                "elapsed_ms": res.elapsed_ms,
                "truncated": res.truncated,
                "error": res.error,
                "via": via,
                "endpoint": id.to_string(),
            });
            Ok(v.to_string())
        })
    }
}

/// MCP text ceiling per stream (IROH-006): an agent's context is the
/// scarce resource, not the target's output — the result arrives whole
/// since the chunk frames, so the cap moved here, to the reader.
const MCP_TEXT_CAP: usize = 256 * 1024;

/// The head of `s` up to [`MCP_TEXT_CAP`] on a char boundary, with a
/// pointer to the CLI when cut. Second element: whether it was cut.
fn cap_text(s: &str) -> (String, bool) {
    if s.len() <= MCP_TEXT_CAP {
        return (s.to_string(), false);
    }
    let mut end = MCP_TEXT_CAP;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut head = String::with_capacity(end + 160);
    head.push_str(&s[..end]);
    head.push_str(&format!(
        "\n[fleetd: text cut at {end} of {} bytes; `fleetd iroh exec <host> <cmd> --json` carries the whole output as stdout_b64]",
        s.len()
    ));
    (head, true)
}

/// Queue dispatch over MCP (SEAT-DISPATCH-MCP-001, 2026-12-03 user order:
/// agents dispatch through this face instead of tmux send-keys).
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct DispatchQuery {
    /// Repo/seat the task targets (seat == repo name in the fleet convention).
    pub repo: String,
    /// Natural-language task body; the seat reads it verbatim as its brief.
    pub task: String,
    /// 0 (highest) .. 9 (lowest); default 2 (the user-source default).
    #[serde(default)]
    pub priority: Option<i64>,
    /// Row source tag (default "mcp").
    #[serde(default)]
    pub source: Option<String>,
}

/// pkgmgr set-source over MCP (SEAT-DISPATCH-MCP-001 face filled in): the same
/// backup → apply → verify(-read-back) face as `fleetd pkgmgr set-source`.
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct SetSourceQuery {
    /// Registered host name (fleetd host hosts lists them; "local" runs direct).
    pub host: String,
    /// Package manager (npm/pip/cargo/winget/scoop/... as pkgmgr detect reports).
    pub mgr: String,
    /// Built-in mirror name to switch to (e.g. npmmirror, tsinghua); omit with restore=true.
    #[serde(default)]
    pub mirror: Option<String>,
    /// Restore from the pre-change backup instead of switching.
    #[serde(default)]
    pub restore: bool,
}

/// Argument structs for the host execution tools.
#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct HostRunQuery {
    /// Registered host name (fleetd host hosts lists them).
    pub host: String,
    /// Command line to run (single string; complex quoting -> host_ps1).
    pub command: String,
    /// Per-command timeout in seconds (default 60).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct HostPs1Query {
    /// Registered Windows host name.
    pub host: String,
    /// Raw PowerShell script body (pushed under a hashed name, deleted after).
    pub script: String,
    /// Timeout in seconds (default 60).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct IrohExecQuery {
    /// Fleet host name with a registered EndpointId (fleetd iroh peers), or "local".
    pub host: String,
    /// Command line to run (single string).
    pub command: String,
    /// Direct ip:port hint for the dial (no relay yet; fleetd iroh status / serve log shows it).
    #[serde(default)]
    pub addr: Option<String>,
    /// Deadline in milliseconds (default 60000); the deadline kills the process (exit 124).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Working directory on the target.
    #[serde(default)]
    pub workdir: Option<String>,
}

#[derive(Deserialize, serde::Serialize, rmcp::schemars::JsonSchema)]
pub struct HostShotQuery {
    /// Registered host name.
    pub host: String,
}

/// Shared body for the host exec tools: load-verify-report in one line of
/// caller code. Errors come back as text (MCP tools never panic).
fn exec_face_text<F: FnOnce() -> anyhow::Result<String> + Send + 'static>(f: F) -> String {
    // The rmcp tool methods are async but the exec faces block on process
    // IO; run on a worker thread so the MCP runtime stays responsive.
    let res = std::thread::spawn(f).join();
    match res {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => format!("error: {e:#}"),
        Err(_) => "error: worker thread panicked".into(),
    }
}

/// Run the MCP server over stdio (blocks until the client disconnects).
/// Used by `fleetd mcp`.
pub async fn run_stdio() -> anyhow::Result<()> {
    let service = FleetMcp::new();
    let server = service.serve(rmcp::transport::io::stdio()).await?;
    server.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_text_keeps_short_text_as_is() {
        let (t, cut) = cap_text("hello\n");
        assert_eq!(t, "hello\n");
        assert!(!cut);
    }

    #[test]
    fn cap_text_cuts_on_a_char_boundary_and_points_at_the_cli() {
        // 3-byte code points: the byte cap falls inside one of them.
        let s = "€".repeat(MCP_TEXT_CAP / 3 + 10);
        assert!(s.len() > MCP_TEXT_CAP);
        let (t, cut) = cap_text(&s);
        assert!(cut);
        let end = MCP_TEXT_CAP - (MCP_TEXT_CAP % 3);
        assert!(t.starts_with(&s[..end]));
        let marker = &t[end..];
        assert!(
            marker.starts_with(&format!(
                "\n[fleetd: text cut at {end} of {} bytes;",
                s.len()
            )),
            "{marker}"
        );
        assert!(marker.contains("fleetd iroh exec <host> <cmd> --json"));
    }
}
