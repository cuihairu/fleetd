//! VAULT-002 seal face (docs/vault-design.md layer 2): public-key wrapping
//! for fleet distribution. A ship holds an X25519 keypair
//! (`~/.fleetd/agent.key`, 0600); the flagship learns only the public half
//! (it rides every heartbeat) and seals each secret value into a
//! libsodium-shaped sealed box (ephemeral X25519 + XSalsa20-Poly1305)
//! before the payload goes anywhere near the relay. The flagship never
//! sees — let alone stores — the ship's private half, and the sealed
//! payload is opaque to every hop in between.
//!
//! The sealed-box format is libsodium's own (`crypto_box_seal`/
//! `crypto_box_seal_open` via the crypto_box crate), so an operator can
//! verify a payload with libsodium tooling if they ever need to; nothing
//! here invents a bespoke wire crypto.

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use std::path::{Path, PathBuf};

/// The ship's private half: a 32-byte X25519 secret key, hex-encoded one
/// line, mode 0600. Generated on first use, kept forever after — the
/// flagship's per-seat registered pubkey is only valid while this file
/// stands.
pub struct ShipKey {
    secret: crypto_box::SecretKey,
    path: PathBuf,
}

impl std::fmt::Debug for ShipKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The key material never prints — not even a fingerprint: the
        // private half has no business in any log.
        write!(f, "ShipKey(path={})", self.path.display())
    }
}

impl ShipKey {
    /// `path` if given, else `~/.fleetd/agent.key` (the same HOME the agent
    /// config already uses). Loads the existing key or generates one; the
    /// file is written 0600 and a pre-existing looser mode is tightened.
    pub fn load_or_init(path: Option<PathBuf>) -> Result<ShipKey> {
        let path = path
            .unwrap_or_else(|| fleetd_core::paths::fleetd_home().join("agent.key"));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("mkdir {}", dir.display()))?;
        }
        let secret = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let bytes = hex32(text.trim()).map_err(|e| {
                    anyhow!("{}: {e} (want 64 hex chars — one X25519 secret key)", path.display())
                })?;
                tighten(&path)?;
                crypto_box::SecretKey::from(bytes)
            }
            Err(_) => {
                let secret = crypto_box::SecretKey::generate(&mut crypto_box::aead::OsRng);
                write_keyfile(&path, hex(&secret.to_bytes()))?;
                secret
            }
        };
        Ok(ShipKey { secret, path })
    }

    /// The path the key lives at (for log lines — never the key itself).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The public half, 32 raw bytes.
    pub fn pubkey_bytes(&self) -> [u8; 32] {
        self.secret.public_key().to_bytes()
    }

    /// The public half, hex — the form that rides the heartbeat.
    pub fn pubkey_hex(&self) -> String {
        hex(&self.pubkey_bytes())
    }

    /// Open a sealed payload with this ship's private half
    /// (`crypto_box_seal_open`: the ephemeral half rides the front of the
    /// ciphertext).
    pub fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        self.secret
            .unseal(ciphertext)
            .map_err(|_| anyhow!("sealed payload did not open under this ship's key"))
    }
}

/// Seal `plaintext` to `pubkey` (the ship's registered public half). The
/// ephemeral key is fresh per call: two syncs of the same value never
/// produce the same ciphertext.
pub fn seal(pubkey: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>> {
    let pk = crypto_box::PublicKey::from(*pubkey);
    pk.seal(&mut crypto_box::aead::OsRng, plaintext)
        .map_err(|_| anyhow!("seal failed"))
}

/// b64 the sealed payload for the JSON wire.
pub fn seal_b64(pubkey: &[u8; 32], plaintext: &[u8]) -> Result<String> {
    Ok(B64.encode(seal(pubkey, plaintext)?))
}

/// The inverse of [`seal_b64`] (ship side, before writing the value out).
pub fn open_b64(key: &ShipKey, sealed_b64: &str) -> Result<Vec<u8>> {
    let ct = B64
        .decode(sealed_b64.trim())
        .map_err(|_| anyhow!("sealed payload is not valid base64"))?;
    key.open(&ct)
}

fn write_keyfile(path: &Path, body: String) -> Result<()> {
    std::fs::write(path, body).with_context(|| format!("write {}", path.display()))?;
    tighten(path)
}

/// chmod 0600 — a private key (or anything next to it) never sits loose on
/// a shared box. Best effort on non-unix.
fn tighten(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse a registered public half (64 hex chars) back to raw bytes —
/// the flagship-side half of `pubkey_hex`.
pub fn pubkey_from_hex(text: &str) -> Result<[u8; 32]> {
    hex32(text.trim().to_ascii_lowercase().as_str())
}

fn hex32(text: &str) -> Result<[u8; 32]> {
    if text.len() != 64 || !text.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("not a 64-hex-char key");
    }
    let mut out = [0u8; 32];
    for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16).unwrap() as u8;
        let lo = (chunk[1] as char).to_digit(16).unwrap() as u8;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-vault-seal-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn seal_open_round_trips_and_ephemeral_keys_differ() {
        let ship = ShipKey::load_or_init(Some(scratch("rt").join("agent.key"))).unwrap();
        let pk = ship.pubkey_bytes();
        let a = seal(&pk, b"sk-abc").unwrap();
        let b = seal(&pk, b"sk-abc").unwrap();
        assert_ne!(a, b, "fresh ephemeral key per seal");
        assert_eq!(ship.open(&a).unwrap(), b"sk-abc");
        assert_eq!(open_b64(&ship, &seal_b64(&pk, b"sk-abc").unwrap()).unwrap(), b"sk-abc");
    }

    #[test]
    fn wrong_key_and_tampered_ciphertext_never_open() {
        let ship = ShipKey::load_or_init(Some(scratch("wrong").join("agent.key"))).unwrap();
        let impostor = ShipKey::load_or_init(Some(scratch("wrong2").join("agent.key"))).unwrap();
        let ct = seal(&ship.pubkey_bytes(), b"sk-secret-value").unwrap();
        assert!(impostor.open(&ct).is_err());
        let mut tampered = ct.clone();
        tampered[10] ^= 0x01;
        assert!(ship.open(&tampered).is_err());
        // Truncated input refuses at the b64/sized layer, not with a panic.
        assert!(open_b64(&ship, "not-base64!!").is_err());
    }

    #[test]
    fn keyfile_persists_is_hex_and_is_0600() {
        let dir = scratch("persist");
        let path = dir.join("nested").join("agent.key");
        let first = ShipKey::load_or_init(Some(path.clone())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "fresh keyfile is 0600");
        }
        let hex_line = std::fs::read_to_string(&path).unwrap();
        assert_eq!(hex_line.trim().len(), 64, "hex secret key, one line");
        let second = ShipKey::load_or_init(Some(path.clone())).unwrap();
        assert_eq!(first.pubkey_hex(), second.pubkey_hex(), "same file, same key");
        assert_eq!(second.path(), path.as_path());
        // A loosened mode is tightened back on load.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let _ = ShipKey::load_or_init(Some(path.clone())).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "loose keyfile tightened on load");
        }
        // Garbage in the file is an error naming the path, not a panic.
        std::fs::write(&path, "zzzz").unwrap();
        let e = ShipKey::load_or_init(Some(path.clone())).unwrap_err().to_string();
        assert!(e.contains("agent.key") && e.contains("hex"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pubkey_hex_is_64_lowercase_chars() {
        let ship = ShipKey::load_or_init(Some(scratch("hex").join("agent.key"))).unwrap();
        let hx = ship.pubkey_hex();
        assert_eq!(hx.len(), 64);
        assert!(hx.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // The flagship-side parse is the exact inverse, case-insensitive.
        assert_eq!(pubkey_from_hex(&hx).unwrap(), ship.pubkey_bytes());
        let upper = hx.to_ascii_uppercase();
        assert_eq!(pubkey_from_hex(&upper).unwrap(), ship.pubkey_bytes());
        assert!(pubkey_from_hex("zz").is_err());
    }
}
