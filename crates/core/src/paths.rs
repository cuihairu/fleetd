//! Where fleetd keeps its files, and how it moved out of `~/.hermes`.
//!
//! fleetd was split out of hermes on 2026-11-26 but kept writing under
//! `~/.hermes` (user order 2026-12-01: fleetd has nothing to do with hermes,
//! nothing of it belongs there). Every default here is a two-level
//! fallback: the new `~/.fleetd` location first, the legacy `~/.hermes`
//! one second. An old ship that upgrades keeps reading its config, flags
//! and dispatch ledger with no manual step; a fresh ship only ever creates
//! the new one. The `_under(home)` forms are the testable bodies.

use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    dirs::home_dir().expect("home dir")
}

/// `~/.fleetd` — everything fleetd owns.
pub fn fleetd_home() -> PathBuf {
    fleetd_home_under(&home())
}

pub fn fleetd_home_under(home: &Path) -> PathBuf {
    home.join(".fleetd")
}

/// `~/.hermes`, read-only: files written there before the move are still
/// picked up as the second candidate, nothing new is written there.
pub fn legacy_home() -> PathBuf {
    home().join(".hermes")
}

/// fleet.toml candidates, new location first.
pub fn config_paths() -> Vec<PathBuf> {
    config_paths_under(&home())
}

pub fn config_paths_under(home: &Path) -> Vec<PathBuf> {
    vec![
        fleetd_home_under(home).join("fleet.toml"),
        home.join(".hermes").join("fleet.toml"),
    ]
}

/// The new location itself, `~/.fleetd/fleet.toml` — where a legacy file
/// should be moved to.
pub fn new_config_path() -> PathBuf {
    fleetd_home().join("fleet.toml")
}

/// noauto-nudge kill-switch flag candidates for `name` ("ALL" or a seat).
/// The legacy directory is still where the hermes-side scripts and skills
/// create the flag, so both locations are honoured on read.
pub fn noauto_flag_paths(name: &str) -> Vec<PathBuf> {
    noauto_flag_paths_under(&home(), name)
}

pub fn noauto_flag_paths_under(home: &Path, name: &str) -> Vec<PathBuf> {
    let name = sanitize(name);
    vec![
        fleetd_home_under(home).join("noauto-nudge").join(&name),
        home.join(".hermes").join("noauto-nudge").join(&name),
    ]
}

/// Whether the noauto-nudge flag for `name` is set in any location.
pub fn noauto_flag_set(name: &str) -> bool {
    noauto_flag_paths(name).iter().any(|p| p.exists())
}

pub fn noauto_flag_set_under(home: &Path, name: &str) -> bool {
    noauto_flag_paths_under(home, name)
        .iter()
        .any(|p| p.exists())
}

/// Task-book candidates for a bare tag: `~/.fleetd/tasks/<tag>.md`, then
/// the hermes scratch dir the orchestrator's fire-seat flow still writes
/// to. Callers that accept full paths check those themselves first.
pub fn task_file_paths(tag: &str) -> Vec<PathBuf> {
    task_file_paths_under(&home(), tag)
}

pub fn task_file_paths_under(home: &Path, tag: &str) -> Vec<PathBuf> {
    let tag = sanitize(tag);
    vec![
        fleetd_home_under(home)
            .join("tasks")
            .join(format!("{tag}.md")),
        home.join(".hermes")
            .join("cache")
            .join("scratch")
            .join("tasks")
            .join(format!("{tag}.md")),
    ]
}

/// The legacy dispatch ledger behind `fleetd dispatch` / `dispatch-file`:
/// the new path when it exists, else the old one when it exists (the rows
/// stay where they are), else the new path for a fresh ship.
pub fn dispatch_db_path() -> PathBuf {
    dispatch_db_path_under(&home())
}

pub fn dispatch_db_path_under(home: &Path) -> PathBuf {
    let new = fleetd_home_under(home).join("fleetd.db");
    if new.exists() {
        return new;
    }
    let legacy = home.join(".hermes").join("fleetd.db");
    if legacy.exists() {
        return legacy;
    }
    new
}

/// `true` when `path` is one of the legacy (`~/.hermes`) candidates, for
/// the "move it to ~/.fleetd" hint faces print next to the path.
pub fn is_legacy(path: &Path) -> bool {
    is_legacy_path(&home(), path)
}

pub fn is_legacy_path(home: &Path, path: &Path) -> bool {
    path.starts_with(home.join(".hermes"))
}

/// A seat or tag name becomes one path component: separators and `..`
/// are refused rather than joined (the flag name comes from the ledger,
/// the tag from the queue).
fn sanitize(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == ".." || name == "." {
        "_".to_string()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-paths-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn new_location_always_first() {
        let home = Path::new("/home/x");
        let c = config_paths_under(home);
        assert_eq!(
            c,
            vec![
                PathBuf::from("/home/x/.fleetd/fleet.toml"),
                PathBuf::from("/home/x/.hermes/fleet.toml")
            ]
        );
        assert_eq!(
            noauto_flag_paths_under(home, "fleetd"),
            vec![
                PathBuf::from("/home/x/.fleetd/noauto-nudge/fleetd"),
                PathBuf::from("/home/x/.hermes/noauto-nudge/fleetd"),
            ]
        );
        assert_eq!(
            task_file_paths_under(home, "IROH-008"),
            vec![
                PathBuf::from("/home/x/.fleetd/tasks/IROH-008.md"),
                PathBuf::from("/home/x/.hermes/cache/scratch/tasks/IROH-008.md"),
            ]
        );
    }

    #[test]
    fn new_config_path_and_fleetd_home_are_under_fleetd() {
        assert_eq!(new_config_path(), fleetd_home().join("fleet.toml"));
        assert_eq!(
            fleetd_home_under(Path::new("/home/x")),
            PathBuf::from("/home/x/.fleetd")
        );
    }

    #[test]
    fn noauto_flag_is_read_from_either_location() {
        let home = scratch("noauto");
        assert!(!noauto_flag_set_under(&home, "ALL"));
        fs::create_dir_all(home.join(".hermes/noauto-nudge")).unwrap();
        fs::write(home.join(".hermes/noauto-nudge/ALL"), "").unwrap();
        assert!(noauto_flag_set_under(&home, "ALL"));
        assert!(!noauto_flag_set_under(&home, "fleetd"));
        fs::create_dir_all(home.join(".fleetd/noauto-nudge")).unwrap();
        fs::write(home.join(".fleetd/noauto-nudge/fleetd"), "").unwrap();
        assert!(noauto_flag_set_under(&home, "fleetd"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn flag_and_tag_names_cannot_escape_their_directory() {
        let home = Path::new("/home/x");
        assert_eq!(
            noauto_flag_paths_under(home, "../evil")[0],
            PathBuf::from("/home/x/.fleetd/noauto-nudge/_")
        );
        assert_eq!(
            task_file_paths_under(home, "a/b")[1],
            PathBuf::from("/home/x/.hermes/cache/scratch/tasks/_.md")
        );
        assert_eq!(
            task_file_paths_under(home, "  IROH-008 ")[0],
            PathBuf::from("/home/x/.fleetd/tasks/IROH-008.md")
        );
    }

    #[test]
    fn dispatch_db_stays_where_its_rows_are_until_the_new_one_exists() {
        let home = scratch("db");
        assert_eq!(
            dispatch_db_path_under(&home),
            home.join(".fleetd/fleetd.db")
        );
        fs::create_dir_all(home.join(".hermes")).unwrap();
        fs::write(home.join(".hermes/fleetd.db"), "old").unwrap();
        assert_eq!(
            dispatch_db_path_under(&home),
            home.join(".hermes/fleetd.db")
        );
        fs::create_dir_all(home.join(".fleetd")).unwrap();
        fs::write(home.join(".fleetd/fleetd.db"), "new").unwrap();
        assert_eq!(
            dispatch_db_path_under(&home),
            home.join(".fleetd/fleetd.db")
        );
        assert!(is_legacy_path(&home, &home.join(".hermes/fleetd.db")));
        assert!(!is_legacy_path(&home, &home.join(".fleetd/fleetd.db")));
        let _ = fs::remove_dir_all(&home);
    }
}
