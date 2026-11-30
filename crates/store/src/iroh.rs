//! EndpointId ↔ host mapping (IROH-001, schema v12).
//!
//! Why a dedicated table instead of reusing `resources`: the resources face
//! is a *sampling* surface — rows carry volatile probe output with freshness
//! semantics (sampled_at, data staleness). An iroh EndpointId is a *stable
//! identity* (the peer's public key; it does not change when IPs change).
//! Mixing identity rows into the sampling face would couple two different
//! lifecycles: probes expire, identities persist. So this table keeps one
//! row per fleet host, PK = host name.
//!
//! Secrets never land here: the table stores peers' *public* EndpointIds
//! only. Each node's own secret key stays in a local file (see
//! `fleetd_core::iroh_face`), never in the ledger.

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

/// Register/refresh a host's EndpointId (idempotent; refreshes last_seen).
pub fn endpoint_upsert(c: &Connection, host: &str, endpoint_id: &str, now: i64) -> Result<()> {
    c.execute(
        "INSERT INTO iroh_endpoints (host, endpoint_id, added_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(host) DO UPDATE SET
             endpoint_id = excluded.endpoint_id,
             last_seen_at = excluded.last_seen_at",
        rusqlite::params![host, endpoint_id, now],
    )?;
    Ok(())
}

/// Look up a host's EndpointId.
pub fn endpoint_get(c: &Connection, host: &str) -> Result<Option<String>> {
    let mut st = c.prepare("SELECT endpoint_id FROM iroh_endpoints WHERE host = ?1")?;
    let mut rows = st.query([host])?;
    match rows.next()? {
        Some(r) => Ok(Some(r.get(0)?)),
        None => Ok(None),
    }
}

/// All registered (host, endpoint_id, last_seen_at) rows, host-ordered.
pub fn endpoint_list(c: &Connection) -> Result<Vec<(String, String, i64)>> {
    let mut st = c.prepare(
        "SELECT host, endpoint_id, last_seen_at FROM iroh_endpoints ORDER BY host",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Known-peer gate for the exec face (IROH-002): has this EndpointId ever
/// been registered (via heartbeat ingest) by any fleet host?
pub fn endpoint_known(c: &Connection, endpoint_id: &str) -> Result<bool> {
    let mut st = c.prepare("SELECT 1 FROM iroh_endpoints WHERE endpoint_id = ?1 LIMIT 1")?;
    Ok(st.exists(rusqlite::params![endpoint_id])?)
}

/// Reverse lookup: which fleet host registered this EndpointId.
pub fn endpoint_host(c: &Connection, endpoint_id: &str) -> Result<Option<String>> {
    let mut st = c.prepare("SELECT host FROM iroh_endpoints WHERE endpoint_id = ?1 LIMIT 1")?;
    let mut rows = st.query([endpoint_id])?;
    match rows.next()? {
        Some(r) => Ok(Some(r.get(0)?)),
        None => Ok(None),
    }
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
    fn upsert_get_list_roundtrip() {
        let c = mem();
        endpoint_upsert(&c, "work-runner", "abc123", 1000).unwrap();
        endpoint_upsert(&c, "flagship", "fff000", 1001).unwrap();
        assert_eq!(endpoint_get(&c, "work-runner").unwrap().as_deref(), Some("abc123"));
        assert_eq!(endpoint_get(&c, "nope").unwrap(), None);
        // Re-register with a new id: update, not duplicate.
        endpoint_upsert(&c, "work-runner", "abc999", 2000).unwrap();
        let all = endpoint_list(&c).unwrap();
        assert_eq!(all.len(), 2);
        let wr = all.iter().find(|(h, _, _)| h == "work-runner").unwrap();
        assert_eq!(wr.1, "abc999");
        assert_eq!(wr.2, 2000);
        // Host ordering is stable.
        assert_eq!(all[0].0, "flagship");
    }

    #[test]
    fn known_and_host_lookup_by_endpoint_id() {
        let c = mem();
        assert!(!endpoint_known(&c, "abc123").unwrap());
        assert_eq!(endpoint_host(&c, "abc123").unwrap(), None);
        endpoint_upsert(&c, "work-runner", "abc123", 1000).unwrap();
        assert!(endpoint_known(&c, "abc123").unwrap());
        assert_eq!(
            endpoint_host(&c, "abc123").unwrap().as_deref(),
            Some("work-runner")
        );
        // Exact match only: a prefix is a stranger.
        assert!(!endpoint_known(&c, "abc12").unwrap());
    }
}
