//! EndpointId ↔ host mapping (IROH-001, schema v12; pinned trust v13).
//!
//! Why a dedicated table instead of reusing `resources`: the resources face
//! is a *sampling* surface — rows carry volatile probe output with freshness
//! semantics (sampled_at, data staleness). An iroh EndpointId is a *stable
//! identity* (the peer's public key; it does not change when IPs change).
//! Mixing identity rows into the sampling face would couple two different
//! lifecycles: probes expire, identities persist. So this table keeps one
//! row per fleet host, PK = host name.
//!
//! Trust is *pinned* (IROH-007): a row counts only when `pinned = 1`, and
//! only the pin sources write that flag — fleet.toml `[[hosts]] iroh_id`,
//! `FLEETD_IROH_TRUST` at serve start, or `fleetd iroh trust`. A heartbeat
//! can refresh `last_seen_at` of a pinned row whose (host, id) it matches
//! exactly; it can never create a row or change a mapping. Before v13 any
//! heartbeat claimed any name and the first claim admitted the caller to
//! the exec face — see the IROH-002 acceptance notes.
//!
//! Secrets never land here: the table stores peers' *public* EndpointIds
//! only. Each node's own secret key stays in a local file (see
//! `scheduler::iroh_face`), never in the ledger.

use anyhow::Result;
use rusqlite::Connection;

pub fn endpoints_ddl() -> &'static str {
    "CREATE TABLE IF NOT EXISTS iroh_endpoints (
        host TEXT PRIMARY KEY,
        endpoint_id TEXT NOT NULL,
        added_at INTEGER NOT NULL,
        last_seen_at INTEGER NOT NULL
    );"
}

/// Pin a host's EndpointId (idempotent). A re-pin under the same name
/// replaces the id: the name follows the operator's pin, never a peer's
/// claim. Pin sources: config/env at serve start, `fleetd iroh trust`.
///
/// A pin is an operator act, not a sighting: it never writes `last_seen_at`.
/// A fresh row starts at 0 (never seen), a re-pin of the same id keeps what
/// heartbeats recorded, a re-pin under a new id resets to 0 — the old key's
/// sightings say nothing about the new one. (Serve re-applies every pin at
/// start; bumping the stamp there made each pinned host look seen for a
/// whole window after every flagship restart.)
pub fn endpoint_pin(c: &Connection, host: &str, endpoint_id: &str, now: i64) -> Result<()> {
    c.execute(
        "INSERT INTO iroh_endpoints (host, endpoint_id, added_at, last_seen_at, pinned)
         VALUES (?1, ?2, ?3, 0, 1)
         ON CONFLICT(host) DO UPDATE SET
             endpoint_id = excluded.endpoint_id,
             last_seen_at = CASE
                 WHEN iroh_endpoints.endpoint_id = excluded.endpoint_id THEN iroh_endpoints.last_seen_at
                 ELSE 0
             END,
             pinned = 1",
        rusqlite::params![host, endpoint_id, now],
    )?;
    Ok(())
}

/// Drop the pin under `host` (the row keeps its history, `pinned = 0`).
/// Returns true when a pinned row was unpinned.
pub fn endpoint_unpin(c: &Connection, host: &str) -> Result<bool> {
    let n = c.execute(
        "UPDATE iroh_endpoints SET pinned = 0 WHERE host = ?1 AND pinned = 1",
        rusqlite::params![host],
    )?;
    Ok(n > 0)
}

/// A heartbeat claiming `(host, id)`: refresh `last_seen_at` only when a
/// pinned row matches BOTH name and id. Returns true when refreshed. A
/// stranger's claim — unknown name, or a pinned name with another id —
/// writes nothing here; the caller records it as an event.
pub fn endpoint_note_seen(c: &Connection, host: &str, endpoint_id: &str, now: i64) -> Result<bool> {
    Ok(endpoint_mark_seen(c, host, endpoint_id, now)?.is_some())
}

/// [`endpoint_note_seen`] that also tells what the row said before: `Some(prev)`
/// when a pinned row matched and was refreshed (prev = its old `last_seen_at`,
/// 0 when never seen), `None` when nothing matched and nothing was written.
/// The accept side uses `prev` to log a beat only when a host comes back
/// from unseen — a periodic liveness heartbeat must not be a log line each.
pub fn endpoint_mark_seen(
    c: &Connection,
    host: &str,
    endpoint_id: &str,
    now: i64,
) -> Result<Option<i64>> {
    let prev: Option<i64> = c
        .query_row(
            "SELECT last_seen_at FROM iroh_endpoints
             WHERE host = ?1 AND endpoint_id = ?2 AND pinned = 1",
            rusqlite::params![host, endpoint_id],
            |r| r.get(0),
        )
        .ok();
    match prev {
        Some(prev) => {
            c.execute(
                "UPDATE iroh_endpoints SET last_seen_at = ?3
                 WHERE host = ?1 AND endpoint_id = ?2 AND pinned = 1",
                rusqlite::params![host, endpoint_id, now],
            )?;
            Ok(Some(prev))
        }
        None => Ok(None),
    }
}

/// Was this host's pinned endpoint heard from at or after `since`? The
/// route face's agent_seen fact for quiet hosts (IROH-HB-PERIODIC): rows
/// written by the periodic liveness heartbeat, pinned rows only — an
/// unpinned row's stamp is history, not trust.
pub fn endpoint_seen_within(c: &Connection, host: &str, since: i64) -> Result<bool> {
    let mut st = c.prepare(
        "SELECT 1 FROM iroh_endpoints
         WHERE host = ?1 AND pinned = 1 AND last_seen_at > 0 AND last_seen_at >= ?2 LIMIT 1",
    )?;
    Ok(st.exists(rusqlite::params![host, since])?)
}

/// Look up a pinned host's EndpointId.
pub fn endpoint_get(c: &Connection, host: &str) -> Result<Option<String>> {
    let mut st = c.prepare("SELECT endpoint_id FROM iroh_endpoints WHERE host = ?1 AND pinned = 1")?;
    let mut rows = st.query([host])?;
    match rows.next()? {
        Some(r) => Ok(Some(r.get(0)?)),
        None => Ok(None),
    }
}

/// All rows as (host, endpoint_id, last_seen_at, pinned), host-ordered.
pub fn endpoint_list(c: &Connection) -> Result<Vec<(String, String, i64, bool)>> {
    let mut st = c.prepare(
        "SELECT host, endpoint_id, last_seen_at, pinned FROM iroh_endpoints ORDER BY host",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Was an `iroh.unknown_peer_claim` row with exactly this note written at
/// or after `since`? The accept side asks before recording a liveness
/// beat's claim: the beat repeats every interval, so one row per window is
/// enough (a full heartbeat's claim is operator-driven and always noted).
pub fn claim_noted_within(c: &Connection, note: &str, since: i64) -> Result<bool> {
    let mut st = c.prepare(
        "SELECT 1 FROM events
         WHERE kind = 'iroh.unknown_peer_claim' AND note = ?1 AND ts >= ?2 LIMIT 1",
    )?;
    Ok(st.exists(rusqlite::params![note, since])?)
}

/// Known-peer gate for the exec face (IROH-002, pinned since IROH-007): is
/// this EndpointId the pinned id of any fleet host? Only the holder of
/// that key is admitted; a heartbeat alone admits nobody.
pub fn endpoint_pinned(c: &Connection, endpoint_id: &str) -> Result<bool> {
    let mut st = c.prepare(
        "SELECT 1 FROM iroh_endpoints WHERE endpoint_id = ?1 AND pinned = 1 LIMIT 1",
    )?;
    Ok(st.exists(rusqlite::params![endpoint_id])?)
}

/// Reverse lookup: which fleet host has this EndpointId pinned.
pub fn endpoint_host(c: &Connection, endpoint_id: &str) -> Result<Option<String>> {
    let mut st = c.prepare(
        "SELECT host FROM iroh_endpoints WHERE endpoint_id = ?1 AND pinned = 1 LIMIT 1",
    )?;
    let mut rows = st.query([endpoint_id])?;
    match rows.next()? {
        Some(r) => Ok(Some(r.get(0)?)),
        None => Ok(None),
    }
}

// --- version negotiation marks (VERSION-NEGOT-001, schema stays v17) -----
//
// A heartbeat whose protocol sits below the flagship's minimum marks the
// host incompatible here — meta-plane JSON, not a new column: the mark is
// derived state (an upgrade clears it), not identity. The ship keeps
// being heard (no silent kick); the health faces read the mark so an
// operator sees exactly which ship needs the new binary.

/// One incompatible host as the health faces render it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct IncompatibleMark {
    pub host: String,
    /// The protocol the host reported.
    pub protocol: u32,
    /// The minimum the host demands of its peer.
    pub min_protocol: u32,
    /// When the mark was set (or last refreshed), whole seconds.
    pub since: i64,
}

const INCOMPATIBLE_KEY: &str = "iroh_incompatible";

/// Mark (or refresh) a host's incompatible stamp. The envelope's own
/// numbers go on the record so the face can say `prot 0 < min 1`, not
/// just "incompatible".
pub fn incompatible_mark(
    c: &Connection,
    host: &str,
    protocol: u32,
    min_protocol: u32,
    since: i64,
) -> Result<()> {
    let mut marks: Vec<IncompatibleMark> = match crate::ledger::get_meta(c, INCOMPATIBLE_KEY)?
        .and_then(|v| serde_json::from_str(&v).ok())
    {
        Some(v) => v,
        None => Vec::new(),
    };
    let entry = IncompatibleMark {
        host: host.to_string(),
        protocol,
        min_protocol,
        since,
    };
    match marks.iter_mut().find(|m| m.host == host) {
        Some(m) => *m = entry,
        None => marks.push(entry),
    }
    crate::ledger::set_meta(c, INCOMPATIBLE_KEY, &serde_json::to_string(&marks)?)?;
    Ok(())
}

/// Lift a host's mark (its heartbeat came back compatible). Clearing an
/// unmarked host is a no-op.
pub fn incompatible_clear(c: &Connection, host: &str) -> Result<()> {
    let Some(raw) = crate::ledger::get_meta(c, INCOMPATIBLE_KEY)? else {
        return Ok(());
    };
    let mut marks: Vec<IncompatibleMark> = serde_json::from_str(&raw).unwrap_or_default();
    let before = marks.len();
    marks.retain(|m| m.host != host);
    if marks.len() == before {
        return Ok(());
    }
    crate::ledger::set_meta(c, INCOMPATIBLE_KEY, &serde_json::to_string(&marks)?)?;
    Ok(())
}

/// Every incompatible host, newest mark first — the health faces' input.
pub fn incompatible_list(c: &Connection) -> Result<Vec<IncompatibleMark>> {
    let raw = crate::ledger::get_meta(c, INCOMPATIBLE_KEY)?.unwrap_or_default();
    let mut marks: Vec<IncompatibleMark> = serde_json::from_str(&raw).unwrap_or_default();
    marks.sort_by(|a, b| b.since.cmp(&a.since).then(a.host.cmp(&b.host)));
    Ok(marks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        ledger::migrate(&c).unwrap();
        c
    }

    #[test]
    fn pin_get_list_roundtrip() {
        let c = mem();
        endpoint_pin(&c, "work-runner", "abc123", 1000).unwrap();
        endpoint_pin(&c, "flagship", "fff000", 1001).unwrap();
        assert_eq!(endpoint_get(&c, "work-runner").unwrap().as_deref(), Some("abc123"));
        assert_eq!(endpoint_get(&c, "nope").unwrap(), None);
        // Re-pin with a new id: the name follows the operator's pin.
        endpoint_pin(&c, "work-runner", "abc999", 2000).unwrap();
        let all = endpoint_list(&c).unwrap();
        assert_eq!(all.len(), 2);
        let wr = all.iter().find(|(h, _, _, _)| h == "work-runner").unwrap();
        assert_eq!(wr.1, "abc999");
        // A pin is not a sighting: the new id has never been heard from.
        assert_eq!(wr.2, 0);
        assert!(wr.3);
        // Host ordering is stable.
        assert_eq!(all[0].0, "flagship");
        // Unpin keeps the row, drops the trust.
        assert!(endpoint_unpin(&c, "work-runner").unwrap());
        assert!(!endpoint_unpin(&c, "work-runner").unwrap());
        assert_eq!(endpoint_get(&c, "work-runner").unwrap(), None);
        assert!(!endpoint_pinned(&c, "abc999").unwrap());
        assert_eq!(endpoint_list(&c).unwrap().len(), 2);
    }

    #[test]
    fn heartbeat_only_refreshes_an_exact_pinned_match() {
        let c = mem();
        endpoint_pin(&c, "work-runner", "abc123", 1000).unwrap();
        // Exact match: refreshed.
        assert!(endpoint_note_seen(&c, "work-runner", "abc123", 1500).unwrap());
        assert_eq!(endpoint_get(&c, "work-runner").unwrap().as_deref(), Some("abc123"));
        assert_eq!(endpoint_list(&c).unwrap()[0].2, 1500);
        // A pinned name with another id: no overwrite, no refresh.
        assert!(!endpoint_note_seen(&c, "work-runner", "evil99", 1600).unwrap());
        assert_eq!(endpoint_get(&c, "work-runner").unwrap().as_deref(), Some("abc123"));
        assert_eq!(endpoint_list(&c).unwrap()[0].2, 1500);
        // An unknown name: nothing is created.
        assert!(!endpoint_note_seen(&c, "stranger", "str1", 1700).unwrap());
        assert_eq!(endpoint_list(&c).unwrap().len(), 1);
        assert!(!endpoint_pinned(&c, "str1").unwrap());
        assert!(!endpoint_pinned(&c, "evil99").unwrap());
    }

    #[test]
    fn pin_never_claims_a_sighting_and_mark_seen_reports_the_previous_stamp() {
        let c = mem();
        endpoint_pin(&c, "work-runner", "abc123", 1000).unwrap();
        assert!(!endpoint_seen_within(&c, "work-runner", 400).unwrap(), "a fresh pin is unseen");
        // First heartbeat: never seen before (prev = 0).
        assert_eq!(endpoint_mark_seen(&c, "work-runner", "abc123", 1500).unwrap(), Some(0));
        assert!(endpoint_seen_within(&c, "work-runner", 1000).unwrap());
        assert!(!endpoint_seen_within(&c, "work-runner", 1501).unwrap());
        // Serve start re-applies the same pin: the sighting survives.
        endpoint_pin(&c, "work-runner", "abc123", 1600).unwrap();
        assert_eq!(endpoint_list(&c).unwrap()[0].2, 1500);
        assert!(endpoint_seen_within(&c, "work-runner", 1000).unwrap(), "restart must not fake a sighting");
        // Second heartbeat reports the previous stamp.
        assert_eq!(endpoint_mark_seen(&c, "work-runner", "abc123", 1700).unwrap(), Some(1500));
        // A re-pin under a new id: the old key's sightings are not the new key's.
        endpoint_pin(&c, "work-runner", "abc999", 1800).unwrap();
        assert_eq!(endpoint_list(&c).unwrap()[0].2, 0);
        assert!(!endpoint_seen_within(&c, "work-runner", 0).unwrap(), "stamp 0 means never");
        // No match (wrong id, unknown name, unpinned): None, nothing written.
        assert_eq!(endpoint_mark_seen(&c, "work-runner", "abc123", 1900).unwrap(), None);
        assert_eq!(endpoint_mark_seen(&c, "stranger", "abc999", 1900).unwrap(), None);
        endpoint_unpin(&c, "work-runner").unwrap();
        assert_eq!(endpoint_mark_seen(&c, "work-runner", "abc999", 1900).unwrap(), None);
        assert!(!endpoint_seen_within(&c, "work-runner", 0).unwrap(), "unpinned rows are not trust");
    }

    #[test]
    fn a_claim_note_is_found_by_text_and_window() {
        let c = mem();
        let note = "host=\"work-runner\" endpoint=abc";
        assert!(!claim_noted_within(&c, note, 0).unwrap());
        ledger::record_event(&c, "local", "iroh.unknown_peer_claim", None, Some(note)).unwrap();
        // record_event stamps "now"; a window starting at 0 finds it.
        assert!(claim_noted_within(&c, note, 0).unwrap());
        // Another text, or a window that starts after the row: no.
        assert!(!claim_noted_within(&c, "host=\"x\" endpoint=abc", 0).unwrap());
        let ts: i64 = c
            .query_row("SELECT ts FROM events WHERE kind = 'iroh.unknown_peer_claim' LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert!(!claim_noted_within(&c, note, ts + 1).unwrap());
    }

    #[test]
    fn gate_and_host_lookup_by_endpoint_id() {
        let c = mem();
        assert!(!endpoint_pinned(&c, "abc123").unwrap());
        assert_eq!(endpoint_host(&c, "abc123").unwrap(), None);
        endpoint_pin(&c, "work-runner", "abc123", 1000).unwrap();
        assert!(endpoint_pinned(&c, "abc123").unwrap());
        assert_eq!(
            endpoint_host(&c, "abc123").unwrap().as_deref(),
            Some("work-runner")
        );
        // Exact match only: a prefix is a stranger.
        assert!(!endpoint_pinned(&c, "abc12").unwrap());
    }

    #[test]
    fn legacy_unpinned_rows_are_not_trust() {
        // A pre-v13 row (heartbeat-written, pinned = 0 by the column
        // default) resolves to nothing and admits nobody.
        let c = mem();
        c.execute(
            "INSERT INTO iroh_endpoints (host, endpoint_id, added_at, last_seen_at)
             VALUES ('old-peer', 'old1', 1, 1)",
            [],
        )
        .unwrap();
        assert_eq!(endpoint_get(&c, "old-peer").unwrap(), None);
        assert!(!endpoint_pinned(&c, "old1").unwrap());
        assert!(!endpoint_note_seen(&c, "old-peer", "old1", 2).unwrap());
        let all = endpoint_list(&c).unwrap();
        assert_eq!(all.len(), 1);
        assert!(!all[0].3);
        // Pinning it is an operator act, and then it counts.
        endpoint_pin(&c, "old-peer", "old1", 3).unwrap();
        assert!(endpoint_pinned(&c, "old1").unwrap());
        assert_eq!(endpoint_list(&c).unwrap().len(), 1);
    }

    /// VERSION-NEGOT-001: below-minimum peers are marked incompatible in
    /// the meta plane (no schema bump — the mark is state, not identity),
    /// and a peer that comes back compatible clears its own mark.
    #[test]
    fn incompatible_marks_set_read_and_clear() {
        let c = mem();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )
        .unwrap();
        assert_eq!(incompatible_list(&c).unwrap().len(), 0);
        incompatible_mark(&c, "work-runner", 0, 0, 1000).unwrap();
        incompatible_mark(&c, "imac", 0, 0, 1001).unwrap();
        let marks = incompatible_list(&c).unwrap();
        assert_eq!(marks.len(), 2);
        let wr = marks.iter().find(|m| m.host == "work-runner").unwrap();
        assert_eq!((wr.protocol, wr.min_protocol, wr.since), (0, 0, 1000));
        // Re-marking refreshes the fields, keeps one entry per host.
        incompatible_mark(&c, "work-runner", 2, 1, 2000).unwrap();
        let marks = incompatible_list(&c).unwrap();
        assert_eq!(marks.len(), 2);
        let wr = marks.iter().find(|m| m.host == "work-runner").unwrap();
        assert_eq!((wr.protocol, wr.since), (2, 2000));
        // Clearing one leaves the other.
        incompatible_clear(&c, "work-runner").unwrap();
        let marks = incompatible_list(&c).unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].host, "imac");
        // Clearing an absent host is a no-op, not an error.
        incompatible_clear(&c, "work-runner").unwrap();
        assert_eq!(incompatible_list(&c).unwrap().len(), 1);
    }
}
