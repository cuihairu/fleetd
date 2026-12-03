//! Backend 2 — the ship-side file store (docs/vault-design.md layer 2):
//! `~/.fleetd/secrets/<identity>/<item>/<field>`, one value per file, mode
//! 0600, which is exactly the tree `fleetd tools config sync` will land on
//! a ship. It exists to prove the seam is narrow: the same trait, a
//! different source, no scheduler change. The control box should not carry
//! this tree — the flagship keeps no plaintext secrets on disk — so this
//! backend is opt-in (`FLEETD_CRED_BACKEND=file`) and is what ships read.

use fleetd_core::cred::{Secret, SecretError, SecretProvider, SecretRef};
use std::path::PathBuf;

pub const KIND: &str = "file";
const ROOT_ENV: &str = "FLEETD_SECRETS_DIR";

pub struct FileProvider {
    root: PathBuf,
}

impl FileProvider {
    pub fn new(root: PathBuf) -> FileProvider {
        FileProvider { root }
    }

    /// `FLEETD_SECRETS_DIR`, else `~/.fleetd/secrets`.
    pub fn from_env() -> FileProvider {
        let root = std::env::var_os(ROOT_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| fleetd_core::paths::fleetd_home().join("secrets"));
        FileProvider::new(root)
    }

    pub fn path_for(&self, r: &SecretRef) -> PathBuf {
        self.root.join(&r.identity).join(&r.item).join(&r.field)
    }

    /// The tree root (VAULT-002: the agent lands synced secrets here).
    pub fn root(&self) -> &PathBuf {
        &self.root
    }
}

impl SecretProvider for FileProvider {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn source(&self) -> String {
        self.root.display().to_string()
    }

    fn fetch(&self, r: &SecretRef) -> Result<Secret, SecretError> {
        let path = self.path_for(r);
        let meta = std::fs::metadata(&path).map_err(|_| SecretError::NotFound(r.to_string()))?;
        if !meta.is_file() {
            return Err(SecretError::NotFound(format!(
                "{r} ({} is not a file)",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(SecretError::Backend(format!(
                    "{} is mode {:04o}; a secret file must be 0600 (chmod 600)",
                    path.display(),
                    mode
                )));
            }
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| SecretError::Backend(format!("{}: {e}", path.display())))?;
        let value = text.trim_end_matches(['\r', '\n']).to_string();
        if value.is_empty() {
            return Err(SecretError::NotFound(format!(
                "{r} ({} is empty)",
                path.display()
            )));
        }
        Ok(Secret::new(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-vault-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn put(root: &Path, rel: &str, body: &str, mode: u32) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[test]
    fn reads_identity_item_field_and_trims_the_newline() {
        let root = scratch();
        put(&root, "fleet/github/token", "ghp_dummy\n", 0o600);
        let p = FileProvider::new(root.clone());
        let r = SecretRef::parse("fleet/github/token").unwrap();
        assert_eq!(p.path_for(&r), root.join("fleet/github/token"));
        let s = p.fetch(&r).unwrap();
        assert_eq!(s.expose(), "ghp_dummy");
        assert_eq!(p.kind(), "file");
        assert_eq!(p.source(), root.display().to_string());
        // A file with CRLF ends is trimmed too.
        put(&root, "fleet/github/other", "v\r\n", 0o600);
        assert_eq!(
            p.fetch(&SecretRef::parse("fleet/github/other").unwrap())
                .unwrap()
                .expose(),
            "v"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_empty_and_world_readable_files_are_refused() {
        let root = scratch();
        let p = FileProvider::new(root.clone());
        let missing = SecretRef::parse("fleet/none/token").unwrap();
        assert!(matches!(p.fetch(&missing), Err(SecretError::NotFound(_))));
        put(&root, "fleet/empty/token", "\n", 0o600);
        assert!(matches!(
            p.fetch(&SecretRef::parse("fleet/empty/token").unwrap()),
            Err(SecretError::NotFound(_))
        ));
        #[cfg(unix)]
        {
            put(&root, "fleet/loose/token", "ghp_dummy\n", 0o644);
            let e = p
                .fetch(&SecretRef::parse("fleet/loose/token").unwrap())
                .unwrap_err();
            assert!(
                matches!(e, SecretError::Backend(ref m) if m.contains("0644")),
                "{e}"
            );
            put(&root, "fleet/group/token", "ghp_dummy\n", 0o640);
            assert!(matches!(
                p.fetch(&SecretRef::parse("fleet/group/token").unwrap()),
                Err(SecretError::Backend(_))
            ));
        }
        // A directory where the file should be is "not found", not a crash.
        std::fs::create_dir_all(root.join("fleet/dir/token")).unwrap();
        assert!(matches!(
            p.fetch(&SecretRef::parse("fleet/dir/token").unwrap()),
            Err(SecretError::NotFound(_))
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
