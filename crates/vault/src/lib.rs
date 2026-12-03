//! fleetd-vault: credential backends behind `fleetd_core::cred::SecretProvider`
//! (VAULT-001). Two backends prove the seam is narrow — the persona Connect
//! API on the control box, the ship-side file store on the ships — and the
//! scheduler depends on neither, only on the trait.
//!
//! Wiring is explicit: [`from_env`] picks the backend from
//! `FLEETD_CRED_BACKEND` (`persona`, the default, or `file`); nothing here
//! is called by the scheduler on its own.

pub mod file;
pub mod http;
pub mod persona;
pub mod seal;
pub mod sync;

use fleetd_core::cred::SecretProvider;

/// The backend the environment asks for: `FLEETD_CRED_BACKEND=persona|file`
/// (default `persona`). An unknown name is an error, not a silent default —
/// a typo must not quietly read the wrong vault.
pub fn from_env() -> anyhow::Result<Box<dyn SecretProvider>> {
    let name = std::env::var("FLEETD_CRED_BACKEND").unwrap_or_else(|_| persona::KIND.to_string());
    match name.trim() {
        n if n == persona::KIND => Ok(Box::new(persona::PersonaProvider::from_env())),
        n if n == file::KIND => Ok(Box::new(file::FileProvider::from_env())),
        other => anyhow::bail!("unknown FLEETD_CRED_BACKEND {other:?} (want persona or file)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_is_chosen_by_name_and_typos_are_errors() {
        std::env::set_var("FLEETD_CRED_BACKEND", "persona");
        assert_eq!(from_env().unwrap().kind(), "persona");
        std::env::set_var("FLEETD_CRED_BACKEND", " file ");
        assert_eq!(from_env().unwrap().kind(), "file");
        std::env::set_var("FLEETD_CRED_BACKEND", "vaultify");
        let e = match from_env() {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a typo must not pick a backend"),
        };
        assert!(
            e.contains("vaultify") && e.contains("persona or file"),
            "{e}"
        );
        std::env::remove_var("FLEETD_CRED_BACKEND");
    }
}
