//! GitHub webhook intake (WEBHOOK-001, 2026-11-30): POST /v1/hooks/github
//! receives `workflow_run` completed events, verifies the HMAC-SHA256
//! signature and feeds the same enqueue path `fleetd queue sync-ci` uses.
//! Root cause closed: "a red CI run sits overnight" (kode nightly
//! 46259752191) — the event now lands in the task queue the moment GitHub
//! sends it, with the 10-minute poll sweep as the safety net.
//!
//! Secret discipline: the shared secret is read from the environment only
//! (FLEETD_WEBHOOK_SECRET); it is never logged, stored in the ledger or
//! echoed in responses. An unset secret disables the face entirely
//! (fail closed) — a public endpoint without verification accepts nothing.

use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;

/// Verify the `X-Hub-Signature-256: sha256=<hex>` header against the raw
/// request body. Constant-time comparison; a missing/short/malformed
/// header fails verification.
pub fn verify_signature(secret: &str, header: &str, body: &[u8]) -> bool {
    let Some(given) = header.strip_prefix("sha256=") else {
        return false;
    };
    if given.len() != 64 || !given.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let mac = hmac_sha256::HMAC::mac(body, secret.as_bytes());
    let expected: Vec<u8> = mac.iter().flat_map(|b| [*b >> 4, *b & 0xf]).collect();
    let Some(given_nibbles) = given.bytes().map(|b| (b as char).to_digit(16).map(|d| d as u8)).collect::<Option<Vec<_>>>() else {
        return false;
    };
    // constant-time over the full digest regardless of where a byte differs
    let diff = expected
        .iter()
        .zip(given_nibbles.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    diff == 0
}

/// Parse one webhook body into the fields the enqueue path needs.
/// Only `workflow_run` events with `action=completed` are meaningful;
/// everything else parses to None (the endpoint answers 200/ignored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowEvent {
    pub action: String,
    /// repository.full_name ("owner/repo").
    pub repo: String,
    /// workflow_run.head_sha.
    pub sha: String,
    /// workflow_run.head_branch.
    pub branch: String,
    /// workflow_run.conclusion (success/failure/cancelled/...).
    pub conclusion: Option<String>,
    /// workflow_run.name.
    pub run_name: String,
    /// workflow_run.id.
    pub run_id: Option<i64>,
}

pub fn parse_workflow_run(body: &str) -> Option<WorkflowEvent> {
    let v: Value = serde_json::from_str(body).ok()?;
    if v.get("workflow_run").is_none() {
        return None;
    }
    let wr = &v["workflow_run"];
    Some(WorkflowEvent {
        action: v.get("action")?.as_str()?.to_string(),
        repo: v.get("repository")?.get("full_name")?.as_str()?.to_string(),
        sha: wr.get("head_sha")?.as_str()?.to_string(),
        branch: wr
            .get("head_branch")
            .and_then(|b| b.as_str())
            .unwrap_or("")
            .to_string(),
        conclusion: wr
            .get("conclusion")
            .and_then(|c| c.as_str())
            .map(String::from),
        run_name: wr
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("-")
            .to_string(),
        run_id: wr.get("id").and_then(|i| i.as_i64()),
    })
}

/// The verdict for one verified event: what the endpoint did with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntakeVerdict {
    /// A failure run was enqueued (job id returned).
    Queued(String),
    /// A success run resolved the repo's in-flight ci-fail jobs.
    Resolved(usize),
    /// A verified event that needs no queue action (success had nothing
    /// in flight, or a non-failure conclusion).
    Ignored(String),
    /// Repo is not in the workspaces roster.
    ForeignRepo(String),
}

/// Handle one verified workflow_run event against the queue. The repo is
/// resolved through the workspaces roster (origin remote == GitHub slug;
/// WEBHOOK-001: task_queue.repo is the flat seat dir, the payload carries
/// owner/repo); the enqueue path is shared verbatim with `queue sync-ci`.
pub fn intake(c: &Connection, ev: &WorkflowEvent) -> Result<IntakeVerdict> {
    let Some(flat) = crate::sources::resolve_repo(&ev.repo) else {
        return Ok(IntakeVerdict::ForeignRepo(ev.repo.clone()));
    };
    match ev.conclusion.as_deref() {
        Some("failure") => {
            let job = crate::sources::enqueue_ci_failure(
                c,
                &flat,
                &ev.sha,
                &ev.branch,
                ev.run_id,
                &ev.run_name,
                "unknown-job",
            )?;
            Ok(IntakeVerdict::Queued(job))
        }
        Some("success") => {
            let n = crate::sources::resolve_ci_failures(c, &flat)?;
            if n > 0 {
                Ok(IntakeVerdict::Resolved(n))
            } else {
                Ok(IntakeVerdict::Ignored(
                    "success run, no in-flight ci-fail jobs".to_string(),
                ))
            }
        }
        other => Ok(IntakeVerdict::Ignored(format!(
            "conclusion {} needs no action",
            other.unwrap_or("pending")
        ))),
    }
}

/// Rate limiting is a client-visible condition: answer 429 so GitHub stops
/// retrying instead of treating it as a server fault (the shared limit
/// message from `enqueue_ci_failure` is the single source of truth).
fn map_intake_err(message: &str) -> u16 {
    if message.contains("rate limited") { 429 } else { 500 }
}

/// The full endpoint: verify, parse, intake. Returns (http status, body).
/// The secret comes from the environment at call time; when unset the face
/// answers 503 and nothing is parsed (fail closed).
pub fn handle(secret: Option<&str>, signature: Option<&str>, body: &[u8]) -> (u16, String) {
    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return (
            503,
            r#"{"error":"webhook intake disabled (FLEETD_WEBHOOK_SECRET unset)"}"#.to_string(),
        );
    };
    let Some(sig) = signature else {
        return (401, r#"{"error":"missing signature"}"#.to_string());
    };
    if !verify_signature(secret, sig, body) {
        return (401, r#"{"error":"bad signature"}"#.to_string());
    }
    let text = String::from_utf8_lossy(body);
    // GitHub sends a `ping` when the hook is first created (body carries a
    // "zen"); it must answer 2xx or GitHub marks the hook failed. It never
    // touches the queue.
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        if v.get("zen").is_some() && v.get("workflow_run").is_none() {
            return (200, r#"{"pong":true}"#.to_string());
        }
    }
    let Some(ev) = parse_workflow_run(&text) else {
        return (400, r#"{"error":"not a workflow_run event"}"#.to_string());
    };
    let Ok(c) = store::ledger::open() else {
        return (500, r#"{"error":"ledger unavailable"}"#.to_string());
    };
    match intake(&c, &ev) {
        Ok(IntakeVerdict::Queued(id)) => (
            200,
            format!(r#"{{"queued":"{id}","repo":"{}","sha":"{}"}}"#, ev.repo, &ev.sha[..12.min(ev.sha.len())]),
        ),
        Ok(IntakeVerdict::Resolved(n)) => (
            200,
            format!(r#"{{"resolved":{n},"repo":"{}"}}"#, ev.repo),
        ),
        Ok(IntakeVerdict::Ignored(why)) => (
            200,
            format!(r#"{{"ignored":"{why}"}}"#),
        ),
        Ok(IntakeVerdict::ForeignRepo(repo)) => (
            403,
            format!(r#"{{"error":"repo not in the workspaces roster","repo":"{repo}"}}"#),
        ),
        Err(e) => (map_intake_err(&e.to_string()), format!(r#"{{"error":"{}"}}"#, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "hook-secret-001";

    fn signed(secret: &str, body: &[u8]) -> String {
        let mac = hmac_sha256::HMAC::mac(body, secret.as_bytes());
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256={hex}")
    }

    const SAMPLE: &str = r#"{"action":"completed","workflow_run":{"id":46259752191,"name":"nightly","head_branch":"main","head_sha":"abc123def4567890abc123def4567890abc123de","conclusion":"failure"},"repository":{"full_name":"fleetd-tests/no-such-repo"}}"#;

    /// A repo guaranteed absent from every dev machine's roster (the tests
    /// run against the real HOME — never point them at a live checkout).
    const FOREIGN: &str = "fleetd-tests/no-such-repo";

    #[test]
    fn correct_signature_verifies() {
        let sig = signed(SECRET, SAMPLE.as_bytes());
        assert!(verify_signature(SECRET, &sig, SAMPLE.as_bytes()));
    }

    #[test]
    fn wrong_secret_rejected() {
        let sig = signed("other-secret", SAMPLE.as_bytes());
        assert!(!verify_signature(SECRET, &sig, SAMPLE.as_bytes()));
    }

    #[test]
    fn tampered_payload_rejected() {
        let sig = signed(SECRET, SAMPLE.as_bytes());
        let tampered = SAMPLE.replace("failure", "success");
        assert!(!verify_signature(SECRET, &sig, tampered.as_bytes()));
    }

    #[test]
    fn missing_or_malformed_header_rejected() {
        assert!(!verify_signature(SECRET, "sha256=", SAMPLE.as_bytes()));
        assert!(!verify_signature(SECRET, "deadbeef", SAMPLE.as_bytes()));
        assert!(!verify_signature(SECRET, "", SAMPLE.as_bytes()));
        let short = signed(SECRET, SAMPLE.as_bytes());
        assert!(!verify_signature(SECRET, &short[..40], SAMPLE.as_bytes()));
    }

    #[test]
    fn parse_extracts_enqueue_fields() {
        let ev = parse_workflow_run(SAMPLE).expect("parse");
        assert_eq!(ev.action, "completed");
        assert_eq!(ev.repo, FOREIGN);
        assert_eq!(ev.sha, "abc123def4567890abc123def4567890abc123de");
        assert_eq!(ev.branch, "main");
        assert_eq!(ev.conclusion.as_deref(), Some("failure"));
        assert_eq!(ev.run_name, "nightly");
        assert_eq!(ev.run_id, Some(46259752191));
    }

    #[test]
    fn non_workflow_events_parse_to_none() {
        // push events and junk must not enqueue anything
        let push = r#"{"action":"published","zen":"a","repository":{"full_name":"x/y"}}"#;
        assert!(parse_workflow_run(push).is_none());
        assert!(parse_workflow_run("not json").is_none());
        assert!(parse_workflow_run(r#"{"workflow_run":{"id":1}}"#).is_none());
    }

    #[test]
    fn intake_requires_local_checkout() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(store::queue::ddl()).unwrap();
        let ev = parse_workflow_run(SAMPLE).unwrap();
        let verdict = intake(&c, &ev).unwrap();
        assert_eq!(
            verdict,
            IntakeVerdict::ForeignRepo(FOREIGN.to_string()),
            "a repo without a local checkout is foreign"
        );
    }

    #[test]
    fn intake_routes_payload_slug_to_flat_workspace() {
        // The positive path end to end on a hermetic flat-name dir: the
        // roster lookup misses, the flat-name fallback resolves it, the
        // shared enqueue path lands a queued ci-fail row (never touches a
        // real checkout).
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(store::queue::ddl()).unwrap();
        let dir = crate::sources::workspaces_dir().join("webhook-it-flat");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let body = SAMPLE.replace(FOREIGN, "webhook-it-flat");
        let ev = parse_workflow_run(&body).unwrap();
        match intake(&c, &ev).unwrap() {
            IntakeVerdict::Queued(id) => {
                let row = store::queue::get_row(&c, &id).unwrap();
                assert_eq!(row.repo, "webhook-it-flat");
                assert_eq!(row.source, "ci");
                assert_eq!(row.priority, 2);
            }
            other => panic!("expected Queued, got {other:?}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn disabled_face_answers_503_without_parsing() {
        let (code, body) = handle(None, Some("sha256=zz"), SAMPLE.as_bytes());
        assert_eq!(code, 503);
        assert!(body.contains("disabled"));
        // an empty secret is as good as no secret
        let (code, _) = handle(Some(""), Some("sha256=zz"), SAMPLE.as_bytes());
        assert_eq!(code, 503);
    }

    #[test]
    fn bad_signature_answers_401() {
        let (code, body) = handle(Some(SECRET), Some("sha256=00"), SAMPLE.as_bytes());
        assert_eq!(code, 401);
        assert!(body.contains("bad signature"));
        let (code, _) = handle(Some(SECRET), None, SAMPLE.as_bytes());
        assert_eq!(code, 401);
    }

    #[test]
    fn intake_errors_map_rate_limit_to_429() {
        // The 429 mapping, unit-level (the double-POST behavior itself is
        // live-verified in docs/evidence/webhook-001: two signed failures
        // inside the 600 s window → 429 rate limited).
        assert_eq!(map_intake_err("ci sync rate limited for x (last enqueue 3s ago)"), 429);
        assert_eq!(map_intake_err("repo dir not found: x"), 500);
        assert_eq!(map_intake_err("ledger locked"), 500);
    }

    #[test]
    fn hook_creation_ping_answers_200_without_queue_touch() {
        let ping = r#"{"zen":"Keep it logically awesome.","hook_id":42,"hook":{"active":true},"sender":{"login":"cuihairu"}}"#;
        let sig = signed(SECRET, ping.as_bytes());
        let (code, body) = handle(Some(SECRET), Some(&sig), ping.as_bytes());
        assert_eq!(code, 200, "a ping must never 4xx (GitHub marks the hook failed)");
        assert_eq!(body, r#"{"pong":true}"#);
    }

    #[test]
    fn foreign_repo_answers_403_even_when_signed() {
        // handle() opens the real ledger before intake (open() migrates on
        // first touch — FLEETD-DBMETA-001), so point FLEETD_DB at a scratch
        // db: this test migrating ~/.fleetd/ledger.db to v17 mid-suite is how
        // the leak was found (SEAT-HOST-SPLIT-001, 2026-12-03).
        let scratch =
            std::env::temp_dir().join(format!("fleetd-webhook-it-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        std::env::set_var("FLEETD_DB", scratch.join("ledger.db"));
        let sig = signed(SECRET, SAMPLE.as_bytes());
        let (code, body) = handle(Some(SECRET), Some(&sig), SAMPLE.as_bytes());
        assert_eq!(code, 403, "unknown repo must not enter the queue: {body}");
        assert!(body.contains("fleetd-tests/no-such-repo"));
        std::fs::remove_dir_all(&scratch).ok();
    }
}
