//! Registry face: node heartbeat registration (agent_seen) and the liveness summary.
//! Its own crate fleetd-register since 2026-11-27 (registry and forwarding split).

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

pub const TABLE: &str = "
CREATE TABLE IF NOT EXISTS agent_seen (
    seat TEXT PRIMARY KEY,
    last_seen INTEGER NOT NULL,
    head TEXT,
    dirty INTEGER,
    pulls INTEGER NOT NULL DEFAULT 0
);
";

/// VAULT-002: the ships' registered X25519 public halves (hex), learned
/// TOFU from the heartbeat stream. Public halves only — no secret key
/// material ever lands here.
pub const KEY_TABLE: &str = "
CREATE TABLE IF NOT EXISTS agent_keys (
    seat TEXT PRIMARY KEY,
    pubkey TEXT NOT NULL,
    first_seen INTEGER NOT NULL
);
";

pub fn db() -> Result<Connection> {
    let c = store::ledger::open()?;
    c.execute_batch(TABLE)
        .with_context(|| "create agent_seen table")?;
    c.execute_batch(KEY_TABLE)
        .with_context(|| "create agent_keys table")?;
    Ok(c)
}

/// Register a seat's public half (VAULT-002). TOFU with an audit trail:
/// the first sighting is recorded silently; a DIFFERENT key returns the
/// old one so the caller can record the rotation (and the row is updated
/// — the ship that beats last wins, the operator reads the event stream).
/// The key is validated as 64 hex chars before it touches the ledger.
/// Returns `Some(old)` on a rotation, `None` on first sighting or no-op.
pub fn record_agent_pubkey(c: &Connection, seat: &str, pubkey: &str) -> Result<Option<String>> {
    let pk = pubkey.trim().to_ascii_lowercase();
    if pk.len() != 64 || !pk.chars().all(|ch| ch.is_ascii_hexdigit()) {
        anyhow::bail!("agent pubkey is not 64 hex chars");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let existing: Option<String> = c
        .query_row("SELECT pubkey FROM agent_keys WHERE seat = ?1", [seat], |r| {
            r.get(0)
        })
        .optional()?;
    match existing {
        Some(old) if old == pk => Ok(None),
        Some(old) => {
            c.execute(
                "UPDATE agent_keys SET pubkey = ?2 WHERE seat = ?1",
                rusqlite::params![seat, pk],
            )?;
            Ok(Some(old))
        }
        None => {
            c.execute(
                "INSERT INTO agent_keys(seat,pubkey,first_seen) VALUES(?1,?2,?3)",
                rusqlite::params![seat, pk, now],
            )?;
            Ok(None)
        }
    }
}

/// The registered public half for a seat (VAULT-002 sync face), hex.
pub fn agent_pubkey(seat: &str) -> Result<Option<String>> {
    let c = db()?;
    c.query_row("SELECT pubkey FROM agent_keys WHERE seat = ?1", [seat], |r| {
        r.get(0)
    })
    .optional()
    .map_err(Into::into)
}

/// Record one heartbeat's liveness payload.
pub fn record_heartbeat(seat: &str, head: Option<String>, dirty: Option<i64>) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let c = db()?;
    c.execute(
        "INSERT INTO agent_seen(seat,last_seen,head,dirty,pulls)
         VALUES(?1,?2,?3,?4,0)
         ON CONFLICT(seat) DO UPDATE SET
           last_seen=excluded.last_seen, head=excluded.head,
           dirty=excluded.dirty",
        rusqlite::params![seat, now, head, dirty],
    )
    .with_context(|| "upsert agent_seen")?;
    Ok(())
}

/// Ships with a heartbeat in the last `minutes` (the `fleetd status` face).
pub fn alive_since(minutes: i64) -> Result<Vec<(String, i64)>> {
    let c = db()?;
    let cutoff = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64)
        - minutes * 60;
    let mut stmt =
        c.prepare("SELECT seat, last_seen FROM agent_seen WHERE last_seen > ?1 ORDER BY seat")?;
    let rows = stmt.query_map([cutoff], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Pull counter bump — called by fleetd-relay::forward when a dispatch is
/// handed out (registration center owns the counter, forward only consumes).
pub fn bump_pulls(seat: &str) -> Result<()> {
    let c = db()?;
    c.execute(
        "UPDATE agent_seen SET pulls = pulls + 1 WHERE seat = ?1",
        [seat],
    )
    .with_context(|| "bump pulls")?;
    Ok(())
}
