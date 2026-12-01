//! Backend 1 — the persona Connect API (docs/vault-design.md layer 1):
//! HTTP over a unix socket, scoped `pconn_` bearer token, no master
//! password. The same resolver gateway-fleet's `fleet_apply.py` uses
//! (`ConnectResolver`), down to the two calls:
//!
//! - `GET /api/v1/connect/items` → the items in the token's scope; the
//!   item is matched by `title` or `name`
//! - `GET /api/v1/connect/items/<id>` → `{ data: { ApiKey: { api_key: … } } }`
//!   (or the field directly under `data`)
//!
//! The identity half of a `SecretRef` is bound by the token's scope, not by
//! the request (the API has no identity parameter); a mismatch therefore
//! surfaces as "not in scope". The token comes from the environment only
//! (`PERSONA_CONNECT_TOKEN`, the variable gateway-fleet documents as its
//! `token_env`; `FLEETD_PERSONA_TOKEN` as an alias) and never from a file
//! this crate reads.

use crate::http;
use fleetd_core::cred::{Secret, SecretError, SecretProvider, SecretRef};
use std::path::PathBuf;
use std::time::Duration;

pub const KIND: &str = "persona";
pub const TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_ENV: &str = "PERSONA_CONNECT_TOKEN";
const TOKEN_ENV_ALIAS: &str = "FLEETD_PERSONA_TOKEN";
const SOCKET_ENV: &str = "FLEETD_PERSONA_SOCK";

pub struct PersonaProvider {
    socket: PathBuf,
    token: Option<String>,
}

impl PersonaProvider {
    pub fn new(socket: PathBuf, token: Option<String>) -> PersonaProvider {
        PersonaProvider { socket, token }
    }

    /// Socket: `FLEETD_PERSONA_SOCK`, else `$XDG_RUNTIME_DIR/persona/connect.sock`
    /// (the path gateway-fleet's fleet.yaml names), else `/run/user/<uid>/…`
    /// with the uid read from `/proc/self/status` (no libc dependency).
    pub fn socket_from_env() -> PathBuf {
        if let Some(p) = std::env::var_os(SOCKET_ENV) {
            return PathBuf::from(p);
        }
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| uid().map(|uid| PathBuf::from(format!("/run/user/{uid}"))))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        runtime.join("persona").join("connect.sock")
    }

    pub fn token_from_env() -> Option<String> {
        std::env::var(TOKEN_ENV)
            .ok()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                std::env::var(TOKEN_ENV_ALIAS)
                    .ok()
                    .filter(|t| !t.trim().is_empty())
            })
    }

    pub fn from_env() -> PersonaProvider {
        PersonaProvider::new(Self::socket_from_env(), Self::token_from_env())
    }

    fn get(&self, path: &str, token: &str) -> Result<serde_json::Value, SecretError> {
        let resp =
            http::get(&self.socket, path, token, TIMEOUT).map_err(SecretError::Unreachable)?;
        match resp.status {
            200 => {}
            401 => {
                return Err(SecretError::Refused(
                    "persona connect token rejected (HTTP 401)".into(),
                ))
            }
            403 => {
                return Err(SecretError::Refused(
                    "persona connect token lacks the scope (HTTP 403)".into(),
                ))
            }
            503 => {
                return Err(SecretError::Locked(
                    "persona vault is locked (HTTP 503)".into(),
                ))
            }
            other => {
                return Err(SecretError::Protocol(format!(
                    "GET {path} answered HTTP {other}"
                )))
            }
        }
        let v: serde_json::Value = serde_json::from_str(&resp.body)
            .map_err(|_| SecretError::Protocol(format!("GET {path}: body is not JSON")))?;
        if !v.get("ok").and_then(|ok| ok.as_bool()).unwrap_or(false) {
            return Err(SecretError::Protocol(format!("GET {path}: ok=false")));
        }
        Ok(v.get("data").cloned().unwrap_or(serde_json::Value::Null))
    }

    /// Resolve one field: list → match by title/name → detail → `ApiKey.<field>` or `data.<field>`.
    pub fn resolve(&self, r: &SecretRef) -> Result<Secret, SecretError> {
        let token = self
            .token
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                SecretError::Refused(format!(
                    "no {TOKEN_ENV} in the environment (the token is injected, never read from a file)"
                ))
            })?;
        let listed = self.get("/api/v1/connect/items", token)?;
        let items = listed
            .as_array()
            .ok_or_else(|| SecretError::Protocol("items: expected an array".into()))?;
        let entry = items
            .iter()
            .find(|it| {
                it.get("title").and_then(|t| t.as_str()) == Some(r.item.as_str())
                    || it.get("name").and_then(|n| n.as_str()) == Some(r.item.as_str())
            })
            .ok_or_else(|| SecretError::NotFound(r.to_string()))?;
        let id = entry
            .get("id")
            .filter(|id| id.is_string() || id.is_number())
            .ok_or_else(|| SecretError::Protocol(format!("item {}: no id", r.item)))?;
        let id = id
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| id.to_string());
        // `get` already unwrapped the envelope: the detail's `data` object.
        let fetched = self.get(&format!("/api/v1/connect/items/{id}"), token)?;
        let data = fetched.as_object().ok_or_else(|| {
            SecretError::Protocol(format!("item {}: detail has no data object", r.item))
        })?;
        let variant = data.get("ApiKey").and_then(|v| v.as_object());
        let (fields, where_) = match variant {
            Some(v) => (v, "ApiKey"),
            None => (data, "data"),
        };
        let value = fields
            .get(&r.field)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                SecretError::NotFound(format!(
                    "{}/{}/{} ({where_} has: {})",
                    r.identity,
                    r.item,
                    r.field,
                    keys(fields)
                ))
            })?;
        Ok(Secret::new(value.trim().to_string()))
    }
}

fn keys(obj: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut k: Vec<&str> = obj.keys().map(String::as_str).collect();
    k.sort_unstable();
    k.join(",")
}

impl SecretProvider for PersonaProvider {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn source(&self) -> String {
        self.socket.display().to_string()
    }

    fn fetch(&self, r: &SecretRef) -> Result<Secret, SecretError> {
        self.resolve(r)
    }
}

/// uid from `/proc/self/status` (`Uid:\t1000\t…`); None where there is no procfs.
fn uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1).and_then(|u| u.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    struct Server {
        socket: PathBuf,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// A canned Connect API: `answers` maps a request path to (status, body);
    /// the returned vector records every `path Authorization:` line seen.
    fn serve(
        answers: std::collections::HashMap<&'static str, (u16, &'static str)>,
    ) -> (Server, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-vault-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("connect.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        // The listener is owned by the thread; the loop serves until the
        // process exits (tests are short-lived), so the handle is detached.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    break;
                }
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut auth = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("authorization:") {
                        auth = line.trim().to_string();
                    }
                }
                seen2.lock().unwrap().push(format!("{path} {auth}"));
                let (status, body) = answers
                    .get(path.as_str())
                    .cloned()
                    .unwrap_or((404, "{\"ok\":false}"));
                let _ = s.write_all(format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
            }
        });
        (Server { socket }, seen)
    }

    fn ok_items() -> std::collections::HashMap<&'static str, (u16, &'static str)> {
        [
            ("/api/v1/connect/items", (200, "{\"ok\":true,\"data\":[{\"id\":\"it_1\",\"title\":\"bifrost\"},{\"id\":7,\"name\":\"kimi\"}]}")),
            ("/api/v1/connect/items/it_1", (200, "{\"ok\":true,\"data\":{\"title\":\"bifrost\",\"ApiKey\":{\"api_key\":\"sk-bifrost-123\\n\"}}}")),
            ("/api/v1/connect/items/7", (200, "{\"ok\":true,\"data\":{\"name\":\"kimi\",\"api_key\":\"sk-kimi\"}}")),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn resolves_through_the_two_calls_with_the_bearer_token() {
        let (srv, seen) = serve(ok_items());
        let p = PersonaProvider::new(srv.socket.clone(), Some("pconn_test".into()));
        let s = p
            .fetch(&SecretRef::parse("llm-automation/bifrost/api_key").unwrap())
            .unwrap();
        assert_eq!(s.expose(), "sk-bifrost-123", "trailing newline trimmed");
        // title match, then data.<field> without the ApiKey wrapper.
        let s = p
            .fetch(&SecretRef::parse("llm-automation/kimi/api_key").unwrap())
            .unwrap();
        assert_eq!(s.expose(), "sk-kimi");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            [
                "/api/v1/connect/items Authorization: Bearer pconn_test",
                "/api/v1/connect/items/it_1 Authorization: Bearer pconn_test",
                "/api/v1/connect/items Authorization: Bearer pconn_test",
                "/api/v1/connect/items/7 Authorization: Bearer pconn_test",
            ]
        );
        assert_eq!(p.kind(), "persona");
        assert_eq!(p.source(), srv.socket.display().to_string());
    }

    #[test]
    fn typed_errors_for_refused_locked_missing_and_garbage() {
        let r = SecretRef::parse("llm-automation/bifrost/api_key").unwrap();
        // No token: refused before any connection.
        let p = PersonaProvider::new(PathBuf::from("/nonexistent/connect.sock"), None);
        assert!(matches!(p.fetch(&r), Err(SecretError::Refused(_))));
        // Socket not there.
        let p = PersonaProvider::new(PathBuf::from("/nonexistent/connect.sock"), Some("t".into()));
        assert!(matches!(p.fetch(&r), Err(SecretError::Unreachable(_))));
        // 401 / 503.
        let (srv, _) = serve(
            [("/api/v1/connect/items", (401, "{\"ok\":false}"))]
                .into_iter()
                .collect(),
        );
        let p = PersonaProvider::new(srv.socket.clone(), Some("bad".into()));
        assert!(matches!(p.fetch(&r), Err(SecretError::Refused(_))));
        let (srv, _) = serve(
            [("/api/v1/connect/items", (503, "{\"ok\":false}"))]
                .into_iter()
                .collect(),
        );
        let p = PersonaProvider::new(srv.socket.clone(), Some("t".into()));
        assert!(matches!(p.fetch(&r), Err(SecretError::Locked(_))));
        // Item out of scope.
        let (srv, _) = serve(ok_items());
        let p = PersonaProvider::new(srv.socket.clone(), Some("t".into()));
        assert!(matches!(
            p.fetch(&SecretRef::parse("llm-automation/nope/api_key").unwrap()),
            Err(SecretError::NotFound(_))
        ));
        // Field missing on the item names the fields it has.
        let e = p
            .fetch(&SecretRef::parse("llm-automation/bifrost/token").unwrap())
            .unwrap_err();
        assert!(
            matches!(e, SecretError::NotFound(ref m) if m.contains("ApiKey has: api_key")),
            "{e}"
        );
        // Non-JSON / wrong shape.
        let (srv, _) = serve(
            [("/api/v1/connect/items", (200, "not json"))]
                .into_iter()
                .collect(),
        );
        let p = PersonaProvider::new(srv.socket.clone(), Some("t".into()));
        assert!(matches!(p.fetch(&r), Err(SecretError::Protocol(_))));
        let (srv, _) = serve(
            [(
                "/api/v1/connect/items",
                (200, "{\"ok\":true,\"data\":{\"x\":1}}"),
            )]
            .into_iter()
            .collect(),
        );
        let p = PersonaProvider::new(srv.socket.clone(), Some("t".into()));
        assert!(matches!(p.fetch(&r), Err(SecretError::Protocol(_))));
        // A 500 is reported with its code, body omitted.
        let (srv, _) = serve(
            [("/api/v1/connect/items", (500, "secret-ish body"))]
                .into_iter()
                .collect(),
        );
        let p = PersonaProvider::new(srv.socket.clone(), Some("t".into()));
        let e = p.fetch(&r).unwrap_err().to_string();
        assert!(e.contains("HTTP 500") && !e.contains("secret-ish"), "{e}");
    }

    #[test]
    fn socket_from_env_prefers_the_override() {
        std::env::set_var("FLEETD_PERSONA_SOCK", "/tmp/x.sock");
        assert_eq!(
            PersonaProvider::socket_from_env(),
            PathBuf::from("/tmp/x.sock")
        );
        std::env::remove_var("FLEETD_PERSONA_SOCK");
        let p = PersonaProvider::socket_from_env();
        assert!(p.ends_with("persona/connect.sock"), "{}", p.display());
    }
}
