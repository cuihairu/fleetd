//! Fleet health mirror (TRAY-SEATS-EMPTY): a ship's serve pulls the
//! flagship's `/v1/health` into a local state file so every ship-side
//! health face — the tray seats block, `fleetd health`, the ship's own
//! `/v1/health` — shows the whole fleet, not just local presence.
//!
//! Why a pull instead of push: the flagship's health builder already
//! aggregates the fleet (every seat beats the flagship's presence table),
//! the ship already knows the flagship's HTTP face (`FLEETD_FLAGSHIP_URL`,
//! the same variable the liveness and gateway faces read), and plain HTTP
//! needs no mesh for a read that can lag a minute. The file is the same
//! shape of cache as route-state.json: no ledger schema bump, atomic
//! tmp+rename writes, and a read that answers even mid-write.
//!
//! Semantics: a seat row from the mirror is the flagship's classification
//! at `fetched_at`. `health_json` merges mirror rows under the local ones
//! (local wins on a name collision — presence beats a pulled copy by
//! construction) and drops the whole mirror once it is older than
//! [`MIRROR_STALE_SECS`]: stale fleet data must not read as live seats.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::iroh_liveness::{LivenessCfg, http_get, parse_flagship_url};

/// A mirror older than this surfaces nothing (health.rs's presence-silence
/// horizon too: 15 missed reconcile rounds, far above one slow fetch).
pub const MIRROR_STALE_SECS: i64 = 15 * 60;

/// The pull cadence: one fetch per serve minute tick, same heartbeat as
/// the presence watch.
pub const MIRROR_TICK_SECS: u64 = 60;

pub const HEALTH_PATH: &str = "/v1/health";

const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the mirror lives: `<fleetd_home>/fleet-health.json` (the serve
/// process's own home — under a Windows service that is the system
/// profile, the same ledger it already reads).
pub fn state_path() -> PathBuf {
    fleetd_core::paths::fleetd_home().join("fleet-health.json")
}

/// One pulled copy of the flagship's health. Seat rows stay raw JSON
/// values — they are re-serialized verbatim into the merging face, so the
/// mirror never re-parses a row shape that may grow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirrorFile {
    /// Unix secs of the fetch that produced this file.
    pub fetched_at: i64,
    /// The flagship URL it came from (provenance in the file).
    pub flagship: String,
    /// The flagship's `seats` array, rows verbatim.
    pub seats: Vec<serde_json::Value>,
}

impl MirrorFile {
    /// Read the file. Missing or unparsable = no mirror (empty), never an
    /// error: a cache must not take a health call down.
    pub fn load(path: &Path) -> Option<MirrorFile> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    /// Write the file atomically (tmp + rename) so a reader never sees a
    /// half-written state.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default())?;
        std::fs::rename(&tmp, path)
    }

    /// The seat rows while the file is fresh; empty once stale — a mirror
    /// past its horizon must not read as live seats.
    pub fn fresh_seats(&self, now: i64, max_age: i64) -> Vec<serde_json::Value> {
        if now - self.fetched_at > max_age {
            Vec::new()
        } else {
            self.seats.clone()
        }
    }
}

/// Seat rows from the mirror at `path`, while fresh. The read-face helper
/// (health_json); missing file, garbage or staleness all read empty.
pub fn fresh_seats_at(path: &Path, now: i64, max_age: i64) -> Vec<serde_json::Value> {
    MirrorFile::load(path)
        .map(|m| m.fresh_seats(now, max_age))
        .unwrap_or_default()
}

/// Parse a `/v1/health` body and land it as the mirror file. Returns the
/// seat count. Only the `seats` array is kept: alerts are the flagship's
/// own judgments about its local faces and the queue rows behind them are
/// global there — a ship must not re-raise them.
pub fn apply_flagship_body(
    body: &str,
    now: i64,
    flagship: &str,
    path: &Path,
) -> anyhow::Result<usize> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| anyhow::anyhow!("flagship health is not JSON: {e}"))?;
    let seats = v
        .get("seats")
        .and_then(|s| s.as_array())
        .ok_or_else(|| anyhow::anyhow!("flagship health has no seats array"))?;
    let file = MirrorFile {
        fetched_at: now,
        flagship: flagship.to_string(),
        seats: seats.clone(),
    };
    file.save(path)
        .map_err(|e| anyhow::anyhow!("save mirror: {e}"))?;
    Ok(seats.len())
}

/// One pull round: fetch the flagship's health and land it. `Ok(None)` =
/// the ship is not configured for a flagship (no URL) — idle, not an
/// error. Errors carry the reason for the serve log.
pub fn tick_once(target_url: &str, path: &Path, now: i64) -> anyhow::Result<usize> {
    let target = parse_flagship_url(target_url).map_err(anyhow::Error::msg)?;
    let body = http_get(&target, HEALTH_PATH, FETCH_TIMEOUT).map_err(anyhow::Error::msg)?;
    apply_flagship_body(&body, now, target_url, path)
}

/// The serve thread: pull every [`MIRROR_TICK_SECS`], log failures, never
/// die. Not configured as a ship (`Ok(None)` from the liveness env — the
/// flagship itself, whose health is already fleet-wide) exits at once.
pub fn mirror_loop() {
    let cfg = match LivenessCfg::from_env() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("fleetd fleet-health mirror idle: {e}");
            return;
        }
    };
    let path = state_path();
    loop {
        std::thread::sleep(Duration::from_secs(MIRROR_TICK_SECS));
        let now = crate::events::now_secs();
        match tick_once(&cfg.flagship_url, &path, now) {
            Ok(n) => {
                if n > 0 {
                    eprintln!("fleetd fleet-health mirror: {n} fleet seat(s)");
                }
            }
            Err(e) => eprintln!("fleetd fleet-health mirror: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("fleetd-mirror-{}-{}.json", tag, std::process::id()))
    }

    const BODY: &str = r#"{
        "self_host": "flagship",
        "seats": [
            {"seat": "falcon", "host": "flagship", "level": "busy", "session_alive": true,
             "state": null, "idle_min": null, "inflight": 1, "stuck_review": 0,
             "open": 2, "blocked": 0, "load_gate": "open", "reasons": []},
            {"seat": "beacon", "host": "imac", "level": "idle", "session_alive": true,
             "state": null, "idle_min": null, "inflight": 0, "stuck_review": 0,
             "open": 0, "blocked": 0, "load_gate": "open", "reasons": []}
        ],
        "alerts": [],
        "generated_at": 1000
    }"#;

    #[test]
    fn missing_or_garbage_mirror_reads_empty() {
        let p = tmp_path("missing");
        let _ = std::fs::remove_file(&p);
        assert_eq!(
            fresh_seats_at(&p, 2000, MIRROR_STALE_SECS),
            Vec::<serde_json::Value>::new()
        );
        std::fs::write(&p, "not json at all").unwrap();
        assert_eq!(
            fresh_seats_at(&p, 2000, MIRROR_STALE_SECS),
            Vec::<serde_json::Value>::new()
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn apply_lands_flagship_seats_verbatim() {
        let p = tmp_path("apply");
        let _ = std::fs::remove_file(&p);
        let n = apply_flagship_body(BODY, 1000, "http://flagship:3790", &p).unwrap();
        assert_eq!(n, 2);
        let m = MirrorFile::load(&p).unwrap();
        assert_eq!(m.fetched_at, 1000);
        assert_eq!(m.flagship, "http://flagship:3790");
        assert_eq!(m.seats.iter().filter(|s| s["seat"] == "beacon").count(), 1);
        // A body without the seats array is refused, not half-saved.
        let _ = std::fs::remove_file(&p);
        assert!(apply_flagship_body("{\"seats\":1}", 1000, "u", &p).is_err());
        assert_eq!(
            fresh_seats_at(&p, 1000, MIRROR_STALE_SECS),
            Vec::<serde_json::Value>::new()
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn stale_mirror_surfaces_nothing() {
        let p = tmp_path("stale");
        let _ = std::fs::remove_file(&p);
        apply_flagship_body(BODY, 1000, "u", &p).unwrap();
        assert_eq!(fresh_seats_at(&p, 1000 + 60, MIRROR_STALE_SECS).len(), 2);
        assert_eq!(
            fresh_seats_at(&p, 1000 + MIRROR_STALE_SECS, MIRROR_STALE_SECS).len(),
            2,
            "exactly at the horizon is still fresh"
        );
        assert_eq!(
            fresh_seats_at(&p, 1000 + MIRROR_STALE_SECS + 1, MIRROR_STALE_SECS).len(),
            0,
            "one second past the horizon is stale"
        );
        let _ = std::fs::remove_file(&p);
    }
}
