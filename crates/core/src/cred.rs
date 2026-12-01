//! Credential seam (VAULT-001, docs/vault-design.md): a *reference* goes
//! in, a secret comes out, through one trait. The scheduler side depends
//! on the trait only — never on a vault client — so swapping the backend
//! (persona Connect API, the ship-side file store, anything later) is a
//! crate swap at the wiring point, not a scheduler change.
//!
//! Two shapes travel through the seam:
//!
//! - [`SecretRef`] — `IDENTITY/ITEM/FIELD`, the persona SecretRef the
//!   gateway-fleet renderer already uses; a reference, never a value.
//! - [`Secret`] — the resolved value. Its `Debug` prints the length and a
//!   sha256 prefix, never the bytes; the memory is cleared on drop.
//!
//! The errors are typed so the CLI can say "token refused", "vault locked",
//! "unreachable" without a string match, and none of them ever carries the
//! value. `job::validate_cred_ref` stays the gate for the opaque job-side
//! keys (`cred: github-push`); this module is the resolver those keys feed
//! once a task names a real reference.

use std::fmt;

/// One credential reference: `IDENTITY/ITEM/FIELD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub identity: String,
    pub item: String,
    pub field: String,
}

const MAX_PART: usize = 64;

/// Well-known value prefixes: a part that starts with one of these is a
/// pasted token, not a name. A blocklist can never be complete — it only
/// has to catch the common paste before it reaches the ledger.
const VALUE_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "sk-ant-",
    "pconn_",
    "xoxb-",
    "xoxa-",
    "xoxp-",
    "akia",
    "aiza",
];

impl SecretRef {
    /// Parse `IDENTITY/ITEM/FIELD`. Each part is a short word (`[A-Za-z0-9._-]`,
    /// first char alphanumeric); anything else is a bad reference — a pasted
    /// token here would leak a secret into the ledger, so it is refused, not
    /// trimmed into shape.
    pub fn parse(raw: &str) -> Result<SecretRef, SecretError> {
        let parts: Vec<&str> = raw.split('/').collect();
        if parts.len() != 3 {
            return Err(SecretError::BadRef(format!(
                "{raw}: want IDENTITY/ITEM/FIELD (three parts)"
            )));
        }
        let mut cleaned = Vec::with_capacity(3);
        for p in parts {
            let ok = !p.is_empty()
                && p.len() <= MAX_PART
                && !p.chars().any(|c| c.is_whitespace())
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                && p.chars()
                    .next()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false);
            if !ok
                || VALUE_PREFIXES
                    .iter()
                    .any(|prefix| p.to_ascii_lowercase().starts_with(prefix))
            {
                return Err(SecretError::BadRef(format!(
                    "{raw}: not a reference (want a short key like fleet/github/token; never a value)"
                )));
            }
            cleaned.push(p.to_string());
        }
        Ok(SecretRef {
            identity: cleaned[0].clone(),
            item: cleaned[1].clone(),
            field: cleaned[2].clone(),
        })
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.identity, self.item, self.field)
    }
}

/// A resolved secret value. Printed as its length and a sha256 prefix only.
pub struct Secret {
    inner: String,
}

impl Secret {
    pub fn new(value: String) -> Secret {
        Secret { inner: value }
    }

    /// The value, for the one caller that needs it (an env var, a header).
    pub fn expose(&self) -> &str {
        &self.inner
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// First 12 hex chars of the sha256 — enough to tell two resolutions
    /// apart in a log, not enough to recover anything.
    pub fn fingerprint(&self) -> String {
        let digest = hmac_sha256::Hash::hash(self.inner.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        hex[..12].to_string()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Secret(len={}, sha256:{}…)",
            self.inner.len(),
            self.fingerprint()
        )
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // Overwrite before release; String's deallocation does not zero.
        let mut bytes = std::mem::take(&mut self.inner).into_bytes();
        bytes.fill(0);
        drop(bytes);
    }
}

/// Why a reference did not resolve. `Display` is safe to print: no variant
/// holds a value, only a reference or a transport detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    /// Not `IDENTITY/ITEM/FIELD`, or a part that is not a short word.
    BadRef(String),
    /// The backend answered, the item (or field) is not in scope.
    NotFound(String),
    /// The backend refused the credential (persona: HTTP 401).
    Refused(String),
    /// The backend is up but sealed (persona: HTTP 503 vault_locked).
    Locked(String),
    /// Socket / file / network not there.
    Unreachable(String),
    /// The backend answered something that is not the documented shape.
    Protocol(String),
    /// Anything else a backend wants to say (no value, ever).
    Backend(String),
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::BadRef(s) => write!(f, "bad credential reference: {s}"),
            SecretError::NotFound(s) => write!(f, "not in scope: {s}"),
            SecretError::Refused(s) => write!(f, "credential refused: {s}"),
            SecretError::Locked(s) => write!(f, "vault locked: {s}"),
            SecretError::Unreachable(s) => write!(f, "credential backend unreachable: {s}"),
            SecretError::Protocol(s) => write!(f, "credential backend protocol: {s}"),
            SecretError::Backend(s) => write!(f, "credential backend: {s}"),
        }
    }
}

impl std::error::Error for SecretError {}

/// The seam. Implementations live outside core (`crates/vault`); the
/// scheduler and the CLI take `&dyn SecretProvider`.
pub trait SecretProvider: Send + Sync {
    /// `persona`, `file`, … — for the `fleetd cred` lines and the events.
    fn kind(&self) -> &'static str;
    /// Where this backend reads (socket path, root dir) — no secrets in it.
    fn source(&self) -> String;
    fn fetch(&self, r: &SecretRef) -> Result<Secret, SecretError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_ref_parses_three_short_words_and_refuses_values() {
        let r = SecretRef::parse("llm-automation/bifrost/api_key").unwrap();
        assert_eq!(
            (r.identity.as_str(), r.item.as_str(), r.field.as_str()),
            ("llm-automation", "bifrost", "api_key")
        );
        assert_eq!(r.to_string(), "llm-automation/bifrost/api_key");
        for bad in [
            "bifrost",
            "a/b",
            "a/b/c/d",
            "/b/c",
            "a//c",
            "a/b/",
            "a b/c/d",
            "a/b/c d",
            "-a/b/c",
            ".a/b/c",
            "a/b/c://x",
            "https://example.com/x/y",
            // Values pasted where a reference belongs: the ledger must never
            // see them, shape alone cannot tell, the prefix can.
            "ghp_abcdefghijklmnopqrstuvwx/y/z",
            "llm-automation/sk-ant-api03-abcdefghijklmnop/q",
            "llm-automation/bifrost/pconn_abcdefghijklmnopqrstuvwxyz",
            "AKIAIOSFODNN7EXAMPLE/b/c",
        ] {
            assert!(
                matches!(SecretRef::parse(bad), Err(SecretError::BadRef(_))),
                "{bad}"
            );
        }
        let long = format!("a/{}/c", "x".repeat(65));
        assert!(matches!(
            SecretRef::parse(&long),
            Err(SecretError::BadRef(_))
        ));
    }

    #[test]
    fn secret_debug_and_display_never_show_the_value() {
        let s = Secret::new("sk-live-ABCDEFGHIJKLMNOPQRSTUVWXYZ".into());
        let shown = format!("{s:?} {s}");
        assert!(!shown.contains("sk-live"), "{shown}");
        assert!(shown.contains("len=34"), "{shown}");
        assert!(shown.contains("sha256:"), "{shown}");
        assert_eq!(s.expose(), "sk-live-ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(s.fingerprint().len(), 12);
        assert!(s.fingerprint().chars().all(|c| c.is_ascii_hexdigit()));
        // Same value → same fingerprint; the log line is comparable.
        assert_eq!(
            s.fingerprint(),
            Secret::new("sk-live-ABCDEFGHIJKLMNOPQRSTUVWXYZ".into()).fingerprint()
        );
        assert!(Secret::new(String::new()).is_empty());
    }

    #[test]
    fn secret_error_display_is_safe_to_print() {
        let e = SecretError::Refused("persona connect token rejected (HTTP 401)".into());
        assert_eq!(
            e.to_string(),
            "credential refused: persona connect token rejected (HTTP 401)"
        );
        for e in [
            SecretError::BadRef("x".into()),
            SecretError::NotFound("llm-automation/nope/api_key".into()),
            SecretError::Locked("HTTP 503".into()),
            SecretError::Unreachable("/run/user/1000/persona/connect.sock: no such file".into()),
            SecretError::Protocol("items: expected an array".into()),
            SecretError::Backend("file mode 0644".into()),
        ] {
            assert!(!e.to_string().is_empty());
        }
    }
}
