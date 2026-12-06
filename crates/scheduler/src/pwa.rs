//! FLEET-MOBILE-001 phase 2: the board's PWA install faces.
//!
//! The manifest answers at the site root (`/manifest.webmanifest`) — a web
//! app manifest's default scope is its own directory, so a root-level
//! manifest is what makes the installed app open `/`, the board. The icons
//! are true binary (PNG): the String-payload HTTP pipeline would corrupt
//! them with a lossy re-encode, so `events::handle_stream` ships them
//! through a side channel to the writer instead. Read faces like the board
//! page itself — open to any connected peer; the bind address decides
//! exposure. The icons embed at compile time (`include_bytes!`), exactly
//! like the board HTML (`include_str!`): the runtime stays one binary with
//! zero external assets.

/// The web app manifest: installed as "fleetd", standalone, dark — the
/// board's own palette (`app.css` :root), so the splash and the page agree.
pub const MANIFEST: &str = r##"{
  "name": "fleetd board",
  "short_name": "fleetd",
  "description": "fleet control board",
  "start_url": "/",
  "scope": "/",
  "display": "standalone",
  "background_color": "#0d1117",
  "theme_color": "#0d1117",
  "icons": [
    {"src": "/v1/pwa/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any"},
    {"src": "/v1/pwa/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any maskable"}
  ]
}"##;

/// One PWA face: the manifest text, or an embedded icon.
pub enum Face {
    Manifest,
    Icon(&'static [u8]),
}

/// Route a GET path (query already stripped by the caller) to its PWA face.
/// Exact names only — the icon directory is not a file server, so traversal
/// shapes and every other path get `None`.
pub fn face(path: &str) -> Option<Face> {
    match path {
        "/manifest.webmanifest" => Some(Face::Manifest),
        "/v1/pwa/icon-192.png" => Some(Face::Icon(include_bytes!("assets/pwa/icon-192.png"))),
        "/v1/pwa/icon-512.png" => Some(Face::Icon(include_bytes!("assets/pwa/icon-512.png"))),
        "/v1/pwa/apple-touch-icon.png" => Some(Face::Icon(include_bytes!(
            "assets/pwa/apple-touch-icon.png"
        ))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_names_the_app_and_lists_the_icons() {
        let m: serde_json::Value = serde_json::from_str(MANIFEST).unwrap();
        assert_eq!(m["name"], "fleetd board");
        assert_eq!(m["short_name"], "fleetd");
        // Root scope + start URL: the installed app opens the board.
        assert_eq!(m["start_url"], "/");
        assert_eq!(m["scope"], "/");
        assert_eq!(m["display"], "standalone");
        assert_eq!(m["background_color"], "#0d1117");
        let icons = m["icons"].as_array().unwrap();
        assert_eq!(icons.len(), 2);
        assert_eq!(icons[0]["src"], "/v1/pwa/icon-192.png");
        assert_eq!(icons[0]["sizes"], "192x192");
        assert_eq!(icons[1]["src"], "/v1/pwa/icon-512.png");
        assert_eq!(icons[1]["sizes"], "512x512");
        // Maskable needs the glyph inside the center safe zone; the pulse
        // spans ~62% of the canvas, so both entries may claim it.
        assert_eq!(icons[1]["purpose"], "any maskable");
    }

    #[test]
    fn routes_exact_paths_and_refuses_everything_else() {
        assert!(matches!(
            face("/manifest.webmanifest"),
            Some(Face::Manifest)
        ));
        for p in [
            "/v1/pwa/icon-192.png",
            "/v1/pwa/icon-512.png",
            "/v1/pwa/apple-touch-icon.png",
        ] {
            match face(p) {
                Some(Face::Icon(bytes)) => {
                    // PNG signature: these octets must reach the wire raw.
                    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{p}");
                    assert!(bytes.len() > 1000, "{p}");
                }
                _ => panic!("{p} must route to an icon"),
            }
        }
        // Not a file server: traversal, suffixes, neighbours — nothing.
        assert!(face("/v1/pwa/../ledger.db").is_none());
        assert!(face("/v1/pwa/icon-192.png/x").is_none());
        assert!(face("/v1/pwa/").is_none());
        assert!(face("/manifest.webmanifest2").is_none());
        // The board page keeps its own arm; pwa never shadows it.
        assert!(face("/").is_none());
        assert!(face("/index.html").is_none());
    }
}
