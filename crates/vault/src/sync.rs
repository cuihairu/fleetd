//! VAULT-002 ship-side apply face: the fill path of the `file` backend
//! (docs/vault-design.md layer 2). The flagship's sync command queues a
//! set of per-item sealed payloads; the ship's agent opens each under its
//! own [`ShipKey`](crate::seal::ShipKey) and lands the value at exactly the
//! path `FileProvider` reads: `~/.fleetd/secrets/<identity>/<item>/<field>`,
//! mode 0600, directories 0700.
//!
//! Errors are safe to log and to send back to the flagship: they carry the
//! reference and the failure shape, never the value.

use crate::file::FileProvider;
use crate::seal::{open_b64, ShipKey};
use fleetd_core::cred::SecretRef;
use std::path::Path;

/// One applied item: open, land, and count. The reference must parse (the
/// flagship validated it, but the ship trusts nothing on the wire), the
/// sealed payload must open under this ship's key, and the value must not
/// be empty. The error string names the stage — b64, seal, parse, empty —
/// without ever quoting the payload.
pub fn apply_one(key: &ShipKey, reference: &str, sealed_b64: &str, root: &Path) -> Result<(), String> {
    let r = SecretRef::parse(reference).map_err(|e| e.to_string())?;
    let value = open_b64(key, sealed_b64).map_err(|e| format!("{reference}: {e}"))?;
    if value.is_empty() {
        return Err(format!("{reference}: sealed payload is empty"));
    }
    let path = FileProvider::new(root.to_path_buf()).path_for(&r);
    let dir = path
        .parent()
        .ok_or_else(|| format!("{reference}: path has no parent"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    std::fs::write(&path, &value).map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 600 {}: {e}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::FileProvider;
    use crate::seal::seal_b64;
    use fleetd_core::cred::SecretProvider;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-vault-sync-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The full flagship→ship shape: seal to the ship's pubkey, apply on
    /// the ship, then read it back through the `file` backend at the very
    /// same reference — the fill path proves itself by its own consumer.
    #[test]
    fn applied_items_are_readable_by_the_file_backend_at_0600() {
        let dir = scratch("apply");
        let root = dir.join("secrets");
        let ship = ShipKey::load_or_init(Some(dir.join("agent.key"))).unwrap();
        let sealed = seal_b64(&ship.pubkey_bytes(), b"sk-bifrost-live-value").unwrap();
        let reference = "llm-automation/bifrost/api_key";

        apply_one(&ship, reference, &sealed, &root).unwrap();

        let r = SecretRef::parse(reference).unwrap();
        let path = FileProvider::new(root.clone()).path_for(&r);
        assert_eq!(path, root.join("llm-automation/bifrost/api_key"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "landed secret is 0600");
            let dir_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode & 0o077, 0, "secret directories are group/world-tight");
        }
        std::fs::set_permissions(&path, {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::Permissions::from_mode(0o600)
            }
            #[cfg(not(unix))]
            {
                std::fs::Permissions::default()
            }
        })
        .ok();
        let got = FileProvider::new(root.clone()).fetch(&r).unwrap();
        assert_eq!(got.expose(), "sk-bifrost-live-value");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_name_the_stage_and_never_the_value() {
        let dir = scratch("fail");
        let root = dir.join("secrets");
        let ship = ShipKey::load_or_init(Some(dir.join("agent.key"))).unwrap();
        let other = ShipKey::load_or_init(Some(dir.join("other.key"))).unwrap();

        // Sealed for a different ship.
        let sealed = seal_b64(&other.pubkey_bytes(), b"sk-never-see-this").unwrap();
        let e = apply_one(&ship, "a/b/c", &sealed, &root).unwrap_err();
        assert!(e.contains("did not open"), "{e}");
        assert!(!e.contains("sk-never"), "{e}");

        // Not base64 / a corrupted payload refuses at one of the two
        // stages; either way the value never appears.
        let e = apply_one(&ship, "a/b/c", "!!", &root).unwrap_err();
        assert!(e.contains("base64"), "{e}");
        let sealed = seal_b64(&ship.pubkey_bytes(), b"junk").unwrap();
        let e = apply_one(&ship, "a/b/c", &sealed[..sealed.len() - 8], &root)
            .unwrap_err();
        assert!(
            e.contains("base64") || e.contains("did not open"),
            "{e}"
        );

        // A pasted value where a reference belongs is refused on the ship
        // too (the flagship validated, the ship still trusts nothing).
        let sealed = seal_b64(&ship.pubkey_bytes(), b"sk-paste").unwrap();
        let e = apply_one(&ship, "a/sk-ant-api03-xxxxx/c", &sealed, &root).unwrap_err();
        assert!(e.contains("not a reference"), "{e}");

        // Empty payload is refused.
        let sealed = seal_b64(&ship.pubkey_bytes(), b"").unwrap();
        let e = apply_one(&ship, "a/b/c", &sealed, &root).unwrap_err();
        assert!(e.contains("empty"), "{e}");

        // Nothing landed.
        assert!(!root.join("a").exists(), "no tree on failures");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Re-apply is an overwrite: a re-handed sync (stale-reclaim) lands the
    /// same value again, not a duplicate or an error.
    #[test]
    fn reapply_overwrites_in_place() {
        let dir = scratch("reapply");
        let root = dir.join("secrets");
        let ship = ShipKey::load_or_init(Some(dir.join("agent.key"))).unwrap();
        let s1 = seal_b64(&ship.pubkey_bytes(), b"v-one").unwrap();
        let s2 = seal_b64(&ship.pubkey_bytes(), b"v-two").unwrap();
        apply_one(&ship, "fleet/kimi/api_key", &s1, &root).unwrap();
        apply_one(&ship, "fleet/kimi/api_key", &s2, &root).unwrap();
        let r = SecretRef::parse("fleet/kimi/api_key").unwrap();
        assert_eq!(FileProvider::new(root).fetch(&r).unwrap().expose(), "v-two");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
