//! Host capability discovery (RES-DISCOVER-001): one full profile per host —
//! compilers, language runtimes, desktop apps, package managers, LLM
//! gateways and hardware. Every probe is read-only; absent facts stay
//! absent, nothing is fabricated. No API key is ever read, sent or printed.
//!
//! The shell probes emit a small labelled line protocol parsed by the pure
//! `parse_facts` function, so the parsers are unit-testable on any OS:
//!   V\t<name>\t<version>\t<path>
//!   K\t<key>\t<value>
//! Gateway facts are collected in Rust over a raw TCP GET with a 2 s timeout
//! (no HTTP dependency); endpoints are sanitized before they reach any
//! output so a credential embedded in a URL cannot leak.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// One labelled fact line from a shell probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fact {
    Version {
        name: String,
        version: String,
        path: String,
    },
    Key {
        key: String,
        value: String,
    },
}

/// Pure parser for the discovery line protocol. Noise lines (banners,
/// warnings on stderr merged into stdout) are skipped.
pub fn parse_facts(out: &str) -> Vec<Fact> {
    let mut out_facts = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.trim_end().split('\t').collect();
        match parts.first().copied() {
            Some("V") if parts.len() >= 4 => out_facts.push(Fact::Version {
                name: parts[1].to_string(),
                version: parts[2].to_string(),
                path: parts[3].to_string(),
            }),
            Some("K") if parts.len() >= 3 => out_facts.push(Fact::Key {
                key: parts[1].to_string(),
                value: parts[2].to_string(),
            }),
            _ => {}
        }
    }
    out_facts
}

/// A discovered binary: version and absolute path when resolveable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToolFact {
    pub name: String,
    pub version: String,
    pub path: String,
}

/// A language runtime: selected version + path, manager, coexisting
/// versions. An empty manager field means "system install".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RuntimeFact {
    pub name: String,
    pub version: String,
    pub path: String,
    pub manager: String,
    pub versions: Vec<String>,
}

/// A desktop application. `present=false` is a recorded honest absence
/// (the catalog names are fixed; the probe reports every one of them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AppFact {
    pub app: String,
    pub version: String,
    pub present: bool,
    pub detail: String,
}

/// A package manager. Installed counts and registries are optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PkgFact {
    pub pkgmgr: String,
    pub version: String,
    pub installed_count: Option<usize>,
    pub registries: Vec<String>,
}

/// An LLM gateway that answered GET /v1/models. Only model names and the
/// sanitized endpoint are stored — never a key or token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GatewayFact {
    pub gateway: String,
    pub endpoint: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiskFact {
    pub mount: String,
    pub total: String,
    pub avail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GpuFact {
    pub model: String,
    pub vram: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HardwareFact {
    pub cpu_model: String,
    pub cpu_cores: String,
    pub cpu_arch: String,
    pub mem_total: String,
    pub mem_avail: String,
    pub disks: Vec<DiskFact>,
    pub gpu: Option<GpuFact>,
    pub product: String,
    pub os: String,
}

/// The full profile emitted by `fleetd resources profile <host>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HostProfile {
    pub host: String,
    pub hardware: HardwareFact,
    pub compilers: Vec<ToolFact>,
    pub runtimes: Vec<RuntimeFact>,
    pub tools: Vec<ToolFact>,
    pub apps: Vec<AppFact>,
    pub pkgmgrs: Vec<PkgFact>,
    pub gateways: Vec<GatewayFact>,
}

/// Catalogs used for honest absence reporting and cap mapping.
pub const COMPILERS: &[&str] = &[
    "gcc", "g++", "clang", "clang++", "javac", "rustc", "go", "python", "python3", "dotnet",
    "make", "cmake", "ninja", "gradle", "maven",
];
pub const APP_CATALOG: &[&str] = &[
    "chrome", "edge", "firefox", "wps", "libreoffice", "7zip", "notepad++", "powertoys",
    "sunlogin", "todesk", "wechat", "dingtalk", "wecom", "ime", "potplayer", "vlc", "vscode",
    "adobe", "office",
];
pub const PKGMGR_CATALOG: &[&str] = &[
    "apt", "dnf", "yum", "pacman", "brew", "apk", "opkg", "snap", "flatpak", "nix", "cargo",
    "pip", "pipx", "uv", "npm", "pnpm", "yarn", "bun", "gem", "bundler", "composer", "nuget",
    "conan", "vcpkg", "conda", "mamba", "winget", "scoop", "choco",
];
pub const RUNTIME_CATALOG: &[&str] = &[
    "go", "python", "python3", "lua", "luajit", "luarocks", "node", "java", "ruby", "php",
    "perl", "ghc", "zig", "dart", "flutter", "julia", "R", "mono",
];

/// Gateway port → canonical type. Unknown endpoints are only probed through
/// explicit environment overrides, never through a fabricated port.
pub fn gateway_type(port: u16) -> Option<&'static str> {
    match port {
        11434 => Some("ollama"),
        8080 => Some("bifrost"),
        4000 => Some("litellm"),
        8000 => Some("vllm"),
        1234 => Some("lmstudio"),
        _ => None,
    }
}

/// Strip userinfo and query/fragment from an endpoint before printing it.
/// A URL such as `http://user:secret@host:8080/v1?key=abc` must never leak
/// `secret` or `abc` into the profile, logs or caps.
pub fn sanitize_endpoint(url: &str) -> String {
    let (base, _) = url.split_once("://").map_or((url, ""), |(s, r)| (s, r));
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(rest)
        .to_string();
    let host = authority.rsplit('@').next().unwrap_or(&authority);
    let mut cleaned = format!("{base}://{host}");
    if let Some(path) = rest.split_once('/').map(|(_, r)| r) {
        let path = path.split(['?', '#']).next().unwrap_or(path);
        if !path.is_empty() {
            cleaned.push('/');
            cleaned.push_str(path);
        }
    }
    cleaned
}

/// Extract up to ten model names from a GET /v1/models JSON body. Non-JSON,
/// error objects and missing `data` arrays are honest absences.
pub fn parse_models(body: &str, limit: usize) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(data) = value.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    data.iter()
        .filter_map(|entry| entry.get("id").and_then(|v| v.as_str()))
        .take(limit)
        .map(str::to_string)
        .collect()
}

/// Decode an HTTP/1.1 chunked body (used by some gateways). Identity bodies
/// pass through unchanged. A malformed chunk tail is ignored.
pub fn decode_body(raw: &str) -> String {
    if !raw.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        return raw.to_string();
    }
    let Some((_, body)) = raw.split_once("\r\n\r\n") else {
        return String::new();
    };
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, tail)) = rest.split_once("\r\n") else {
            break;
        };
        let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        if size == 0 || tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        rest = &tail[size..];
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
    out
}

/// Parse the HTTP status from a response head; 2xx only counts as a hit.
pub fn http_ok(head: &str) -> bool {
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    (200..300).contains(&code)
}

/// One read-only gateway probe: GET /v1/models with a 2 s connect/read
/// timeout and NO Authorization header. Returns model ids when the gateway
/// answers 2xx; everything else is an honest miss.
pub fn probe_gateway(endpoint: &str) -> Option<GatewayFact> {
    let clean = sanitize_endpoint(endpoint);
    let rest = clean.split_once("://").map(|(_, r)| r).unwrap_or(&clean);
    let authority = rest.split('/').next().unwrap_or(rest);
    let addrs: Vec<SocketAddr> = authority.to_socket_addrs().ok()?.collect();
    for addr in addrs {
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let host = authority.split(':').next().unwrap_or(authority);
        let request = format!(
            "GET /v1/models HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(request.as_bytes()).is_err() {
            continue;
        }
        let mut buf = Vec::new();
        if stream.read_to_end(&mut buf).is_err() {
            continue;
        }
        let response = String::from_utf8_lossy(&buf);
        let (head, raw_body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        if http_ok(head) {
            let body = decode_body(&format!("\r\n\r\n{raw_body}"));
            return Some(GatewayFact {
                gateway: String::new(),
                endpoint: clean,
                models: parse_models(&body, 10),
            });
        }
    }
    None
}

/// Known gateway ports plus explicit env endpoints. Env var VALUES that
/// look like keys are never read — only the endpoint variables below are
/// inspected, and they are sanitized before use.
pub fn gateway_endpoints() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (port, kind) in [
        (11434, "ollama"),
        (8080, "bifrost"),
        (4000, "litellm"),
        (8000, "vllm"),
        (1234, "lmstudio"),
    ] {
        out.push((
            kind.to_string(),
            format!("http://127.0.0.1:{port}"),
        ));
    }
    for var in ["OLLAMA_HOST", "LITELLM_BASE_URL", "LITELLM_API_BASE", "BIFROST_BASE_URL"] {
        if let Ok(v) = std::env::var(var) {
            let v = v.trim();
            if !v.is_empty() {
                let endpoint = if v.starts_with("http") {
                    v.to_string()
                } else {
                    format!("http://{v}")
                };
                let kind = if var.starts_with("OLLAMA") {
                    "ollama"
                } else if var.starts_with("LITELLM") {
                    "litellm"
                } else {
                    "bifrost"
                };
                out.push((kind.to_string(), sanitize_endpoint(&endpoint)));
            }
        }
    }
    out
}

/// Probe all known gateways; mark configured-but-not-probed channels from
/// magpie/persona env flags without touching their credentials.
pub fn probe_gateways() -> Vec<GatewayFact> {
    let mut hits = Vec::new();
    for (kind, endpoint) in gateway_endpoints() {
        if let Some(mut hit) = probe_gateway(&endpoint) {
            hit.gateway = kind.clone();
            if !hits.iter().any(|h: &GatewayFact| h.gateway == kind && h.endpoint == hit.endpoint) {
                hits.push(hit);
            }
        }
    }
    for (var, label) in [
        ("MAGPIE_CONFIGURED", "configured-via-magpie"),
        ("PERSONA_CONFIGURED", "configured-via-persona"),
    ] {
        if std::env::var_os(var).is_some() {
            hits.push(GatewayFact {
                gateway: label.to_string(),
                endpoint: "(not probed)".to_string(),
                models: Vec::new(),
            });
        }
    }
    hits
}

/// Turn a version string into a capability tag such as `lang:go-1.22`.
/// Only major/minor digits are kept; absent versions yield None.
pub fn version_cap(prefix: &str, name: &str, version: &str) -> Option<String> {
    let nums: Vec<&str> = version
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .flat_map(|s| s.split('.'))
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .take(2)
        .collect();
    if nums.is_empty() {
        None
    } else {
        Some(format!("{prefix}{name}-{}", nums.join(".")))
    }
}

/// Capability tags for a profile: compilers/tools by name, language
/// runtimes with version, managers, apps, package managers, gateways.
/// `requires` matches these with the existing all-token coverage rule.
pub fn profile_caps(profile: &HostProfile) -> Vec<String> {
    let mut caps = Vec::new();
    for t in &profile.compilers {
        caps.push(t.name.clone());
        if let Some(c) = version_cap("cc:", &t.name, &t.version) {
            caps.push(c);
        }
    }
    for r in &profile.runtimes {
        if let Some(c) = version_cap("lang:", &r.name, &r.version) {
            caps.push(c);
        }
        if !r.manager.is_empty() {
            caps.push(format!("manager:{}", r.manager));
        }
    }
    for a in &profile.apps {
        if a.present {
            caps.push(format!("app:{}", a.app));
        }
    }
    for p in &profile.pkgmgrs {
        caps.push(format!("pkg:{}", p.pkgmgr));
    }
    for g in &profile.gateways {
        if !g.gateway.starts_with("configured-via-") {
            caps.push(format!("gw:{}", g.gateway));
        }
    }
    caps.sort();
    caps.dedup();
    caps
}

/// Deterministic signature over the fact rows of one host. Only probe
/// facts participate — the profile cache row itself never does — so a
/// re-probe with changed versions invalidates the cache automatically.
pub fn profile_signature(rows: &[(String, String, String, String, String)]) -> String {
    let mut canonical: Vec<String> = rows
        .iter()
        .filter(|(kind, _, name, _, _)| !(kind == "tool" && name == "profile-cache"))
        .map(|(kind, host, name, detail, state)| {
            format!("{kind}\x1f{host}\x1f{name}\x1f{detail}\x1f{state}")
        })
        .collect();
    canonical.sort();
    let mut hash: u64 = 0xcbf29ce484222325;
    for row in canonical {
        for b in row.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0x1e;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Build the profile from parsed facts. `shell_out` is the probe output;
/// gateways are passed in so tests can stub them. Every catalog entry is
/// reported (with present=false when absent) for apps; other categories
/// list only hits.
pub fn profile_from_facts(
    host: &str,
    facts: &[Fact],
    gateways: Vec<GatewayFact>,
) -> HostProfile {
    let mut p = HostProfile {
        host: host.to_string(),
        gateways,
        ..Default::default()
    };
    let app_names: Vec<(String, String)> = facts
        .iter()
        .filter_map(|f| match f {
            Fact::Version { name, version, path } if name.starts_with("app:") => {
                Some((name.trim_start_matches("app:").to_string(), format!("{version} {path}").trim().to_string()))
            }
            _ => None,
        })
        .collect();
    for app in APP_CATALOG {
        let found = app_names.iter().find(|(n, _)| n == app);
        p.apps.push(AppFact {
            app: app.to_string(),
            version: found
                .map(|(_, d)| d.split_whitespace().next().unwrap_or("").to_string())
                .unwrap_or_default(),
            present: found.is_some(),
            detail: found.map(|(_, d)| d.clone()).unwrap_or_default(),
        });
    }
    for f in facts {
        match f {
            Fact::Version { name, version, path } => {
                let tool = ToolFact {
                    name: name.clone(),
                    version: version.clone(),
                    path: path.clone(),
                };
                if let Some(runtime) = name.strip_prefix("run:") {
                    let (base, manager) = runtime
                        .split_once('@')
                        .map_or((runtime, ""), |(b, m)| (b, m));
                    let mut versions = vec![version.clone()];
                    let mut rt_path = path.clone();
                    let mut rt_manager = manager.to_string();
                    if let Some(i) = p.runtimes.iter().position(|r| r.name == base) {
                        let old = p.runtimes.remove(i);
                        versions.extend(old.versions);
                        if rt_path.is_empty() { rt_path = old.path; }
                        if rt_manager.is_empty() { rt_manager = old.manager; }
                    }
                    versions.retain(|v| !v.is_empty());
                    versions.sort();
                    versions.dedup();
                    p.runtimes.push(RuntimeFact {
                        name: base.to_string(),
                        version: if version.is_empty() { versions.first().cloned().unwrap_or_default() } else { version.clone() },
                        path: rt_path,
                        manager: rt_manager,
                        versions,
                    });
                } else if let Some(manager) = name.strip_prefix("manager:") {
                    let mgr = ToolFact { name: manager.to_string(), version: version.clone(), path: path.clone() };
                    if !p.runtimes.is_empty() { p.runtimes[0].manager = manager.to_string(); }
                    p.tools.push(mgr);
                } else if let Some(compiler) = name.strip_prefix("cc:") {
                    if COMPILERS.contains(&compiler) {
                        p.compilers.push(ToolFact {
                            name: compiler.to_string(),
                            version: version.clone(),
                            path: path.clone(),
                        });
                    }
                } else if name.starts_with("app:") {
                    // apps are handled from the catalog above
                } else if name.starts_with("pkg:") {
                    p.pkgmgrs.push(PkgFact {
                        pkgmgr: name.trim_start_matches("pkg:").to_string(),
                        version: version.clone(),
                        installed_count: None,
                        registries: Vec::new(),
                    });
                } else {
                    p.tools.push(tool);
                }
            }
            Fact::Key { key, value } => match key.as_str() {
                "CPU_MODEL" => p.hardware.cpu_model = value.clone(),
                "CPU_CORES" => p.hardware.cpu_cores = value.clone(),
                "CPU_ARCH" => p.hardware.cpu_arch = value.clone(),
                "MEM_TOTAL" => p.hardware.mem_total = value.clone(),
                "MEM_AVAIL" => p.hardware.mem_avail = value.clone(),
                "PRODUCT" => p.hardware.product = value.clone(),
                "OS" => p.hardware.os = value.clone(),
                "GPU_MODEL" => {
                    let gpu = p.hardware.gpu.get_or_insert_with(GpuFact::default);
                    gpu.model = value.clone();
                }
                "GPU_VRAM" => {
                    let gpu = p.hardware.gpu.get_or_insert_with(GpuFact::default);
                    gpu.vram = value.clone();
                }
                k if k.starts_with("DISK:") => p.hardware.disks.push(DiskFact {
                    mount: k.trim_start_matches("DISK:").to_string(),
                    total: value.clone(),
                    avail: String::new(),
                }),
                k if k.starts_with("DISKAVAIL:") => {
                    let mount = k.trim_start_matches("DISKAVAIL:");
                    if let Some(d) = p.hardware.disks.iter_mut().find(|d| d.mount == mount) {
                        d.avail = value.clone();
                    }
                }
                k if k.starts_with("PKGMGR:") => {
                    let name = k.trim_start_matches("PKGMGR:").to_string();
                    let count = value.parse::<usize>().ok();
                    if let Some(pkg) = p.pkgmgrs.iter_mut().find(|p| p.pkgmgr == name) {
                        pkg.installed_count = count;
                    }
                }
                k if k.starts_with("RUNTIMES:") => {
                    let name = k.trim_start_matches("RUNTIMES:").to_string();
                    let versions: Vec<String> = value
                        .split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                        .collect();
                    if let Some(rt) = p.runtimes.iter_mut().find(|r| r.name == name) {
                        rt.versions = versions;
                    }
                }
                _ => {}
            },
        }
    }
    p
}

/// Human-readable rendering of a profile (the default CLI face). Keeps
/// absent facts as explicit `(absent)` in the app catalog only.
pub fn render_profile(p: &HostProfile) -> String {
    let mut out = String::new();
    let h = &p.hardware;
    out.push_str(&format!(
        "host {} | os={} | cpu={} ({} cores, {}) | mem total={} avail={} | product={}\n",
        p.host, h.os, h.cpu_model, h.cpu_cores, h.cpu_arch, h.mem_total, h.mem_avail, h.product
    ));
    for d in &h.disks {
        out.push_str(&format!("  disk {} total={} avail={}\n", d.mount, d.total, d.avail));
    }
    if let Some(g) = &h.gpu {
        out.push_str(&format!("  gpu {} vram={}\n", g.model, g.vram));
    }
    let list = |items: Vec<String>| -> String {
        if items.is_empty() {
            "(none)".to_string()
        } else {
            items.join(", ")
        }
    };
    out.push_str(&format!(
        "compilers: {}\n",
        list(p.compilers.iter().map(|t| format!("{}={}", t.name, t.version)).collect())
    ));
    out.push_str(&format!(
        "runtimes: {}\n",
        list(
            p.runtimes
                .iter()
                .map(|r| format!("{}={} [{}] ({})", r.name, r.version, r.versions.join(","), r.path))
                .collect()
        )
    ));
    out.push_str(&format!(
        "tools: {}\n",
        list(p.tools.iter().map(|t| format!("{}={}", t.name, t.version)).collect())
    ));
    let apps: Vec<String> = p
        .apps
        .iter()
        .map(|a| {
            if a.present {
                format!("{}={}", a.app, a.version)
            } else {
                format!("{}:(absent)", a.app)
            }
        })
        .collect();
    out.push_str(&format!("apps: {}\n", list(apps)));
    out.push_str(&format!(
        "package managers: {}\n",
        list(
            p.pkgmgrs
                .iter()
                .map(|m| format!("{}={}{}", m.pkgmgr, m.version, m.installed_count.map(|n| format!(" ({n} installed)")).unwrap_or_default()))
                .collect()
        )
    ));
    out.push_str(&format!(
        "gateways: {}\n",
        list(
            p.gateways
                .iter()
                .map(|g| format!("{}@{} models=[{}]", g.gateway, g.endpoint, g.models.join(",")))
                .collect()
        )
    ));
    out.push_str(&format!("caps: [{}]\n", profile_caps(p).join(",")));
    out
}

/// Bash discovery script (Unix hosts). All commands are read-only; missing
/// tools produce no V line. The K/V protocol keeps parsing in Rust.
pub const DISCOVER_SH: &str = r#"
emit() { printf 'V\t%s\t%s\t%s\n' "$1" "$2" "$3"; }
kv() { printf 'K\t%s\t%s\n' "$1" "$2"; }
# version capture merges stderr (lua/luarocks print their version there);
# error prose (rustup shim complaints, usage banners) is not a version
vv() { local n="$1" b="$2"; shift 2; local p v; p=$(command -v "$b" 2>/dev/null) || return 0; v=$("$b" "$@" 2>&1 | head -n1); case "$v" in [Ee]rror*|*unrecognized*|*"not configured"*|*"no default"*) v="";; esac; emit "$n" "$v" "$p"; }
for c in gcc g++ clang clang++ javac rustc python python3 dotnet make cmake ninja gradle maven; do vv "cc:$c" "$c" --version; done
# go has no --version flag; `go version` is the only spelling
vv 'cc:go' go version
for t in cargo node pnpm adb docker git gh podman nerdctl incus claude; do vv "$t" "$t" --version; done
# flutter --version may phone home; never let it hang the sweep
command -v flutter >/dev/null 2>&1 && emit 'run:flutter' "$(timeout 5 flutter --version 2>/dev/null | head -n1)" "$(command -v flutter)"
for r in python python3 node java ruby php ghc zig dart julia R Rscript; do vv "run:$r" "$r" --version; done
# lua-family flags: -v (prints to stderr, captured above), not --version
for l in lua lua5.1 lua5.3 lua5.4 luajit luarocks; do vv "run:$l" "$l" -v 2>/dev/null; done
vv 'run:go' go version
# perl --version banner opens with a blank line; $^V renders a clean semver
p=$(command -v perl 2>/dev/null) && emit 'run:perl' "$(perl -e 'printf "%vd", $^V' 2>/dev/null)" "$p"
[ -n "$(go env GOROOT 2>/dev/null)" ] && kv 'GOROOT' "$(go env GOROOT 2>/dev/null)"
[ -n "$JAVA_HOME" ] && kv 'JAVA_HOME' "$JAVA_HOME"
if command -v pyenv >/dev/null 2>&1; then emit 'run:python@pyenv' "$(pyenv version-name 2>/dev/null)" "$(command -v pyenv)"; kv 'RUNTIMES:python' "$(pyenv versions --bare 2>/dev/null | tr '\n' ',' | sed 's/,$//')"; fi
if command -v conda >/dev/null 2>&1; then emit 'run:python@conda' "$(conda --version 2>/dev/null)" "$(command -v conda)"; kv 'RUNTIMES:python' "$(conda env list 2>/dev/null | awk '!/^#/ && NF {print $1}' | tr '\n' ',' | sed 's/,$//')"; fi
if command -v uv >/dev/null 2>&1; then emit 'run:uv' "$(uv --version 2>/dev/null)" "$(command -v uv)"; fi
if command -v nvm >/dev/null 2>&1 || [ -s "$HOME/.nvm/nvm.sh" ]; then kv 'MANAGER:node' 'nvm'; fi
if command -v fnm >/dev/null 2>&1; then emit 'manager:fnm' "$(fnm --version 2>/dev/null)" "$(command -v fnm)"; fi
if command -v volta >/dev/null 2>&1; then emit 'manager:volta' "$(volta --version 2>/dev/null)" "$(command -v volta)"; fi
if [ -d .venv ]; then kv 'VENV' '.venv'; fi
for pkg in apt dnf yum pacman brew apk opkg snap flatpak nix cargo pip pipx uv npm pnpm yarn bun gem bundler composer nuget conan vcpkg conda mamba; do p=$(command -v "$pkg" 2>/dev/null) || continue; v=$("$pkg" --version 2>/dev/null | head -n1); emit "pkg:$pkg" "$v" "$p"; done
kv 'PKGMGR:apt' "$(dpkg -l 2>/dev/null | grep -c '^ii' || true)"
if command -v vcpkg >/dev/null 2>&1; then kv 'PKGMGR:vcpkg' "$(find "$(dirname "$(command -v vcpkg)")"/../installed -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l)"; fi
for app in google-chrome chromium firefox code wps libreoffice vlc; do p=$(command -v "$app" 2>/dev/null) || continue; v=$("$app" --version 2>/dev/null | head -n1); emit "app:$app" "$v" "$p"; done
[ -d /opt/vscode ] && emit 'app:code' '' '/opt/vscode'
for path in /sys/devices/virtual/dmi/id/product_name /proc/cpuinfo /etc/os-release; do :; done
kv 'CPU_MODEL' "$(awk -F: '/^model name/{print $2; exit}' /proc/cpuinfo 2>/dev/null | sed 's/^ //')"
kv 'CPU_CORES' "$(nproc 2>/dev/null)"
kv 'CPU_ARCH' "$(uname -m 2>/dev/null)"
kv 'MEM_TOTAL' "$(awk '/^MemTotal/{print $2}' /proc/meminfo 2>/dev/null) kB"
kv 'MEM_AVAIL' "$(awk '/^MemAvailable/{print $2}' /proc/meminfo 2>/dev/null) kB"
kv 'PRODUCT' "$(cat /sys/devices/virtual/dmi/id/product_name 2>/dev/null)"
kv 'OS' "$(. /etc/os-release 2>/dev/null && printf '%s' "$PRETTY_NAME")"
df -h 2>/dev/null | awk 'NR>1 && /^\// { gsub(/%/,"",$5); printf "K\tDISK:%s\t%s\nK\tDISKAVAIL:%s\t%s\n", $6, $2, $6, $4 }'
if command -v nvidia-smi >/dev/null 2>&1; then kv 'GPU_MODEL' "$(nvidia-smi --query-gpu=name --format=csv,noheader 2>/dev/null | head -n1)"; kv 'GPU_VRAM' "$(nvidia-smi --query-gpu=memory.total --format=csv,noheader 2>/dev/null | head -n1)"; fi
"#;

/// Windows discovery script, shipped through the existing PowerShell file
/// channel. Registry Uninstall keys only — no GUI interaction anywhere.
pub const DISCOVER_PS1: &str = r#"$ErrorActionPreference = 'Continue'
$lines = New-Object System.Collections.Generic.List[string]
function V([string]$n,[string]$v,[string]$p) { $lines.Add("V`t$n`t$v`t$p") }
function K([string]$k,[string]$v) { $lines.Add("K`t$k`t$v") }
$compilers = [ordered]@{gcc='gcc';g++='g++';clang='clang';clang++='clang++';javac='javac';rustc='rustc';go='go';python='python';python3='python';dotnet='dotnet';make='make';cmake='cmake';ninja='ninja';gradle='gradle';maven='maven'}
foreach ($n in $compilers.Keys) { $c = Get-Command $compilers[$n] -ErrorAction SilentlyContinue; if ($null -ne $c) { $v = ''; try { $v = (Invoke-Expression ($c.Source + ' --version') 2>$null | Select-Object -First 1 | Out-String).Trim() } catch {}; V ("cc:"+$n) $v $c.Source } }
foreach ($n in @('go','python','python3','lua','luajit','luarocks','node','java','ruby','php','perl','ghc','zig','dart','flutter','julia','R','mono')) { $c = Get-Command $n -ErrorAction SilentlyContinue; if ($null -ne $c) { $v = ''; try { $v = (Invoke-Expression ($c.Source + ' --version') 2>$null | Select-Object -First 1 | Out-String).Trim() } catch {}; V ("run:"+$n) $v $c.Source } }
foreach ($n in @('winget','scoop','choco','vcpkg','cargo','pip','npm','pnpm','yarn','gem','nuget','conda','mamba')) { $c = Get-Command $n -ErrorAction SilentlyContinue; if ($null -ne $c) { $v = ''; try { $v = (Invoke-Expression ($c.Source + ' --version') 2>$null | Select-Object -First 1 | Out-String).Trim() } catch {}; V ("pkg:"+$n) $v $c.Source } }
$scoopApps = @(); if (Get-Command scoop -ErrorAction SilentlyContinue) { try { $scoopApps = (scoop list 2>$null | Select-Object -Skip 3 | ForEach-Object { ($_ -split '\s+')[0] }) } catch {} }
foreach ($n in @('goroot','javahome')) { if ($n -eq 'goroot') { $val = go env GOROOT 2>$null } else { $val = $env:JAVA_HOME }; if ($val) { K $n.ToUpperInvariant() $val } }
$uninstall = @()
foreach ($root in @('HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*','HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*')) { $uninstall += Get-ItemProperty $root -ErrorAction SilentlyContinue }
$apps = [ordered]@{'chrome'='Google Chrome';'edge'='Microsoft Edge';'wps'='WPS Office';'7zip'='7-Zip';'notepad++'='Notepad++';'powertoys'='PowerToys';'sunlogin'='向日葵';'todesk'='ToDesk';'wechat'='微信';'dingtalk'='钉钉';'wecom'='企业微信';'ime'='搜狗输入法';'potplayer'='PotPlayer';'vlc'='VLC';'vscode'='Visual Studio Code';'adobe'='Adobe';'office'='Microsoft Office'}
foreach ($key in $apps.Keys) { $name = $apps[$key]; $hit = $uninstall | Where-Object { $_.DisplayName -and $_.DisplayName -like "*$name*" } | Select-Object -First 1; if ($hit) { V ("app:"+$key) $hit.DisplayVersion '' } elseif ($scoopApps -contains $name) { V ("app:"+$key) '' 'scoop' } }
$cs = Get-CimInstance Win32_ComputerSystem; $cpu = Get-CimInstance Win32_Processor | Select-Object -First 1; $os = Get-CimInstance Win32_OperatingSystem
K 'CPU_MODEL' $cpu.Name; K 'CPU_CORES' $cs.NumberOfLogicalProcessors; K 'CPU_ARCH' $env:PROCESSOR_ARCHITECTURE
K 'MEM_TOTAL' ([math]::Round($cs.TotalPhysicalMemory/1MB)).ToString()+' MB'; K 'MEM_AVAIL' ([math]::Round($os.FreePhysicalMemory/1024)).ToString()+' MB'
K 'PRODUCT' ($cs.Manufacturer+' '+$cs.Model); K 'OS' $os.Caption
$gpu = Get-CimInstance Win32_VideoController | Where-Object { $_.Name -match 'NVIDIA' } | Select-Object -First 1; if ($gpu) { K 'GPU_MODEL' $gpu.Name; K 'GPU_VRAM' ([math]::Round($gpu.AdapterRAM/1MB)).ToString()+' MB' }
foreach ($d in (Get-CimInstance Win32_LogicalDisk -Filter "DriveType=3")) { K ('DISK:'+$d.DeviceID) ([math]::Round($d.Size/1GB)).ToString()+' GB'; K ('DISKAVAIL:'+$d.DeviceID) ([math]::Round($d.FreeSpace/1GB)).ToString()+' GB' }
[Console]::Out.Write(($lines -join "`n") + "`n")
"#;

// --- collection + cache -------------------------------------------------

/// The cache row's detail is the serialized profile plus a signature tag.
/// A re-probe is skipped only when the underlying resource rows are
/// byte-identical to the signature recorded here (cache invalidation by
/// version signature, per the reference/scan cache discipline).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedProfile {
    signature: String,
    profile: HostProfile,
}

/// Collect a fresh profile for one host through the existing probe channel
/// (bash one-liner for Unix, PowerShell file channel for Windows) and
/// merge in gateway probes. No key material is read at any point.
/// `None` when the script did not answer — unreachable, failed, or killed
/// by the script deadline — which is not "a host with nothing installed":
/// the caller must keep the previous cache instead of storing an empty
/// profile (PROFILE-TIMEOUT-NOSTORE).
pub fn collect_profile<G>(
    host: &str,
    os: crate::probe::HostOs,
    run_shell: impl Fn(&str, &str) -> Option<String>,
    gateway_probe: G,
) -> Option<HostProfile>
where
    G: Fn() -> Vec<GatewayFact>,
{
    let script = match os {
        crate::probe::HostOs::Windows => DISCOVER_PS1,
        _ => DISCOVER_SH,
    };
    let facts = parse_facts(run_shell(host, script)?.as_str());
    Some(profile_from_facts(host, &facts, gateway_probe()))
}

/// Fetch a cached profile when its signature still matches the current
/// resource rows. Stale/missing cache returns None (caller re-probes).
pub fn cached_profile(
    c: &rusqlite::Connection,
    host: &str,
    signature: &str,
) -> Option<HostProfile> {
    let detail: String = c
        .query_row(
            "SELECT detail FROM resources WHERE kind='tool' AND host=?1 AND name='profile-cache'",
            rusqlite::params![host],
            |r| r.get(0),
        )
        .ok()?;
    let cached: CachedProfile = serde_json::from_str(&detail).ok()?;
    if cached.signature == signature {
        Some(cached.profile)
    } else {
        None
    }
}

/// Publish a profile into the cache row and write the probe-derived caps
/// onto the host row. The cache row is a tool fact; the host row keeps its
/// existing state/holder (never overwritten by a profile write).
pub fn store_profile(
    c: &rusqlite::Connection,
    profile: &HostProfile,
    signature: &str,
) -> Result<()> {
    let wrapper = CachedProfile {
        signature: signature.to_string(),
        profile: profile.clone(),
    };
    store::resources::upsert(
        c,
        store::resources::ResourceKind::Tool,
        &profile.host,
        "profile-cache",
        &serde_json::to_string(&wrapper)?,
        store::resources::DeviceState::Online,
        "",
    )?;
    store::resources::set_caps(
        c,
        store::resources::ResourceKind::Host,
        &profile.host,
        &profile.host,
        &profile_caps(profile),
    )?;
    Ok(())
}

/// Signature input: every non-cache row of this host, rendered as
/// (kind, host, name, detail, state) tuples. The CLI collects these from
/// the store and passes them to `profile_signature`.
pub fn signature_rows(c: &rusqlite::Connection, host: &str) -> Result<Vec<(String, String, String, String, String)>> {
    let rows = store::resources::query(c, None, Some(host))?;
    Ok(rows
        .into_iter()
        .map(|r| (r.kind, r.host, r.name, r.detail, r.state))
        .collect())
}

/// Upsert every discovered fact as a resource row so `resources list` and
/// `resources summary` see them. Namespaces: cc:<name>, run:<name>[@mgr],
/// app:<name>, pkg:<name>, gw:<type>; hardware goes into the host row as
/// structured JSON (RES-DISCOVER-001 1c upgrade of the plain text detail).
pub fn store_profile_facts(c: &rusqlite::Connection, profile: &HostProfile) -> Result<()> {
    use store::resources::{upsert, DeviceState, ResourceKind};
    for t in &profile.compilers {
        upsert(c, ResourceKind::Tool, &profile.host, &format!("cc:{}", t.name), &format!("{} ({})", t.version, t.path), DeviceState::Online, "")?;
    }
    for r in &profile.runtimes {
        let name = if r.manager.is_empty() {
            format!("run:{}", r.name)
        } else {
            format!("run:{}@{}", r.name, r.manager)
        };
        let detail = format!("{} ({}) versions=[{}]", r.version, r.path, r.versions.join(","));
        upsert(c, ResourceKind::Tool, &profile.host, &name, &detail, DeviceState::Online, "")?;
    }
    for a in &profile.apps {
        let name = format!("app:{}", a.app);
        if a.present {
            upsert(c, ResourceKind::Tool, &profile.host, &name, &a.detail, DeviceState::Online, "")?;
        } else {
            // record the honest absence with an offline marker row
            upsert(c, ResourceKind::Tool, &profile.host, &name, "not installed", DeviceState::Offline, "")?;
        }
    }
    for m in &profile.pkgmgrs {
        let detail = format!(
            "{}{}",
            m.version,
            m.installed_count.map(|n| format!(" ({n} installed)")).unwrap_or_default()
        );
        upsert(c, ResourceKind::Tool, &profile.host, &format!("pkg:{}", m.pkgmgr), &detail, DeviceState::Online, "")?;
    }
    // gateway state is volatile: drop stale gw:* rows this sweep can no
    // longer see, so a dead gateway never keeps advertising itself online
    let live: Vec<String> = profile
        .gateways
        .iter()
        .filter(|g| !g.gateway.starts_with("configured-via-"))
        .map(|g| format!("gw:{}", g.gateway))
        .collect();
    {
        let mut st = c.prepare("SELECT name FROM resources WHERE kind='tool' AND host=?1 AND name LIKE 'gw:%'")?;
        let stale: Vec<String> = st
            .query_map(rusqlite::params![profile.host], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .filter(|n| !live.contains(n))
            .collect();
        drop(st);
        for n in stale {
            c.execute(
                "DELETE FROM resources WHERE kind='tool' AND host=?1 AND name=?2",
                rusqlite::params![profile.host, n],
            )?;
        }
    }
    for g in &profile.gateways {
        if g.gateway.starts_with("configured-via-") {
            continue; // markers live in the profile JSON only, never as rows
        }
        upsert(
            c,
            ResourceKind::Tool,
            &profile.host,
            &format!("gw:{}", g.gateway),
            &format!("{} models=[{}]", g.endpoint, g.models.join(",")),
            DeviceState::Online,
            "",
        )?;
    }
    let hw = serde_json::to_string(&profile.hardware)?;
    upsert(c, ResourceKind::Host, &profile.host, &profile.host, &hw, DeviceState::Online, "")?;
    Ok(())
}

/// The full `resources profile <host>` face: cache read → collect → store →
/// cache write. Returns the profile and whether it came from the cache.
/// Host caps end up as profile caps UNION bare tool names, so requires
/// matching keeps working for both discovery-derived and probe-derived tags.
pub fn profile_face(
    c: &rusqlite::Connection,
    host: &str,
    os: crate::probe::HostOs,
    fresh: bool,
) -> Result<(HostProfile, bool)> {
    use store::resources::{query, set_caps, ResourceKind};
    let sig_before = profile_signature(&signature_rows(c, host)?);
    if !fresh {
        if let Some(p) = cached_profile(c, host, &sig_before) {
            return Ok((p, true));
        }
    }
    let profile = collect_profile(host, os, |h, script| match os {
        crate::probe::HostOs::Windows => crate::probe::run_ps1_script(h, script),
        _ => crate::probe::run_bash_script(h, script),
    }, probe_gateways)
    .ok_or_else(|| {
        anyhow::anyhow!(
            "profile on {host}: the discover script did not answer (unreachable, failed or timed out); cache left untouched"
        )
    })?;
    store_profile_facts(c, &profile)?;
    // host caps = discovery tags ∪ bare tool names from the resource rows
    let mut caps = profile_caps(&profile);
    for r in query(c, Some(ResourceKind::Tool), Some(host))? {
        if !r.name.contains(':') && r.name != "profile-cache" && !caps.contains(&r.name) {
            caps.push(r.name);
        }
    }
    caps.sort();
    caps.dedup();
    // signature AFTER all fact writes: the cache must key on the final row
    // state, or the next call would always miss.
    let sig_after = profile_signature(&signature_rows(c, host)?);
    let wrapper = CachedProfile { signature: sig_after, profile: profile.clone() };
    store::resources::upsert(
        c,
        store::resources::ResourceKind::Tool,
        host,
        "profile-cache",
        &serde_json::to_string(&wrapper)?,
        store::resources::DeviceState::Online,
        "",
    )?;
    let _ = set_caps(c, ResourceKind::Host, host, host, &caps)?;
    Ok((profile, false))
}

// --- tests --------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_facts_reads_version_and_key_lines() {
        let facts = parse_facts(
            "banner noise\n\
             V\tgcc\t13.2.0\t/usr/bin/gcc\n\
             K\tCPU_MODEL\tIntel Xeon\n\
             V\tapp:wechat\t3.9\t/usr/bin/wechat\n",
        );
        assert_eq!(facts.len(), 3);
        assert_eq!(
            facts[0],
            Fact::Version { name: "gcc".into(), version: "13.2.0".into(), path: "/usr/bin/gcc".into() }
        );
        assert_eq!(facts[1], Fact::Key { key: "CPU_MODEL".into(), value: "Intel Xeon".into() });
    }

    #[test]
    fn gateway_type_covers_the_ratified_port_table() {
        assert_eq!(gateway_type(11434), Some("ollama"));
        assert_eq!(gateway_type(8080), Some("bifrost"));
        assert_eq!(gateway_type(4000), Some("litellm"));
        assert_eq!(gateway_type(8000), Some("vllm"));
        assert_eq!(gateway_type(1234), Some("lmstudio"));
        assert_eq!(gateway_type(6333), None);
    }

    #[test]
    fn sanitize_endpoint_strips_userinfo_and_query() {
        let raw = "http://user:supersecret@127.0.0.1:8080/v1/models?api_key=leakme#frag";
        let clean = sanitize_endpoint(raw);
        assert!(!clean.contains("supersecret"), "userinfo must be dropped: {clean}");
        assert!(!clean.contains("leakme"), "query key must be dropped: {clean}");
        assert_eq!(clean, "http://127.0.0.1:8080/v1/models");
    }

    #[test]
    fn parse_models_takes_first_ten_ids() {
        let body = r#"{"data":[{"id":"m1"},{"id":"m2"},{"id":"m3"}]}"#;
        assert_eq!(parse_models(body, 2), vec!["m1".to_string(), "m2".to_string()]);
        assert!(parse_models("not json", 10).is_empty());
        assert!(parse_models(r#"{"error":"denied"}"#, 10).is_empty());
    }

    #[test]
    fn http_and_chunked_decoding() {
        assert!(http_ok("HTTP/1.1 200 OK\r\nContent-Type: application/json"));
        assert!(!http_ok("HTTP/1.1 401 Unauthorized"));
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let body = decode_body(raw);
        assert_eq!(body.trim_end(), "hello world");
        let identity = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert!(decode_body(identity).contains("{}"));
    }

    #[test]
    fn version_cap_builds_lang_and_cc_tags() {
        assert_eq!(version_cap("lang:", "go", "go version go1.22.3 linux/amd64"), Some("lang:go-1.22".into()));
        assert_eq!(version_cap("cc:", "gcc", "gcc (Ubuntu) 13.2.0"), Some("cc:gcc-13.2".into()));
        assert_eq!(version_cap("lang:", "lua", "unknown"), None);
    }

    #[test]
    fn profile_from_facts_maps_missing_apps_to_absent() {
        let facts = parse_facts(
            "V\tcc:gcc\t13.2.0\t/usr/bin/gcc\n\
             V\trun:go\tgo1.22.3\t/usr/local/go/bin/go\n\
             V\tapp:wechat\t3.9\t/usr/bin/wechat\n\
             V\tpkg:vcpkg\t2025.01\t/usr/bin/vcpkg\n\
             K\tCPU_MODEL\tIntel Xeon\n\
             K\tCPU_CORES\t16\n\
             K\tCPU_ARCH\tx86_64\n\
             K\tMEM_TOTAL\t64000 kB\n\
             K\tOS\tUbuntu 26.04\n",
        );
        let gateways = vec![GatewayFact { gateway: "ollama".into(), endpoint: "http://127.0.0.1:11434".into(), models: vec!["qwen".into()] }];
        let p = profile_from_facts("local", &facts, gateways.clone());
        assert_eq!(p.compilers.len(), 1);
        assert_eq!(p.compilers[0].name, "gcc");
        assert_eq!(p.runtimes[0].name, "go");
        assert_eq!(p.runtimes[0].version, "go1.22.3");
        let wechat = p.apps.iter().find(|a| a.app == "wechat").unwrap();
        assert!(wechat.present);
        let chrome = p.apps.iter().find(|a| a.app == "chrome").unwrap();
        assert!(!chrome.present, "absent apps are honest");
        assert_eq!(p.pkgmgrs[0].pkgmgr, "vcpkg");
        assert_eq!(p.hardware.cpu_cores, "16");
        let caps = profile_caps(&p);
        assert!(caps.contains(&"gcc".to_string()));
        assert!(caps.contains(&"app:wechat".to_string()));
        assert!(caps.contains(&"pkg:vcpkg".to_string()));
        assert!(caps.contains(&"gw:ollama".to_string()));
        assert!(caps.contains(&"lang:go-1.22".to_string()));
        assert_eq!(p.gateways, gateways);
    }

    #[test]
    fn absent_gateway_is_honest() {
        // A closed loopback port must never be reported as a gateway hit.
        let hit = probe_gateway("http://127.0.0.1:1/v1/models");
        assert!(hit.is_none(), "absent gateway must stay absent");
    }

    #[test]
    fn signature_changes_when_facts_drift() {
        let a = vec![("tool".into(), "local".into(), "gcc".into(), "13.2".into(), "online".into())];
        let mut b = a.clone();
        b[0].3 = "14.0".into();
        assert_ne!(profile_signature(&a), profile_signature(&b));
        assert_eq!(profile_signature(&a), profile_signature(&a));
    }

    #[test]
    fn cache_hit_and_invalidation() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        store::resources::upsert(
            &c, store::resources::ResourceKind::Host, "local", "local", "facts",
            store::resources::DeviceState::Online, "",
        ).unwrap();
        let profile = HostProfile { host: "local".into(), ..Default::default() };
        store_profile(&c, &profile, "sig-v1").unwrap();
        assert_eq!(cached_profile(&c, "local", "sig-v1"), Some(profile));
        assert_eq!(cached_profile(&c, "local", "sig-v2"), None, "drift invalidates cache");
        // profile write never touches host occupancy facts
        let rows = store::resources::query(&c, Some(store::resources::ResourceKind::Host), None).unwrap();
        assert_eq!(rows[0].state, "online");
    }

    #[test]
    fn collector_stubs_shell_and_gateway() {
        let out = "V\tcc:clang\t17.0\t/usr/bin/clang\nK\tOS\tTest Linux\n";
        let p = collect_profile("local", crate::probe::HostOs::Linux, |h, script| {
            assert_eq!(h, "local");
            assert!(script.contains("clang") && script.contains("cc:"));
            Some(out.to_string())
        }, || vec![])
        .expect("the script answered");
        assert_eq!(p.compilers[0].name, "clang");
        assert_eq!(p.hardware.os, "Test Linux");
        assert!(p.gateways.is_empty());
    }

    #[test]
    fn collector_separates_no_answer_from_an_empty_host() {
        // No answer (unreachable, failed, timed out): None, so the profile
        // face keeps the old cache instead of storing an empty profile.
        let none = collect_profile("wr", crate::probe::HostOs::Linux, |_, _| None, || vec![]);
        assert!(none.is_none());
        // An answer with no recognized lines IS a profile: a bare host.
        let bare = collect_profile("wr", crate::probe::HostOs::Linux, |_, _| Some("\n".to_string()), || vec![])
            .expect("the script answered");
        assert!(bare.compilers.is_empty());
        assert!(bare.hardware.os.is_empty());
        assert_eq!(bare.host, "wr");
    }

    #[test]
    fn dead_gateway_rows_are_swept() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        // yesterday's gateway row lingers online
        store::resources::upsert(
            &c, store::resources::ResourceKind::Tool, "local", "gw:ollama", "old",
            store::resources::DeviceState::Online, "",
        ).unwrap();
        let p = HostProfile { host: "local".into(), ..Default::default() };
        store_profile_facts(&c, &p).unwrap();
        let rows = store::resources::query(&c, Some(store::resources::ResourceKind::Tool), Some("local")).unwrap();
        assert!(rows.iter().all(|r| r.name != "gw:ollama"), "dead gateway must not stay online");
    }

    #[test]
    fn no_key_material_in_serialized_profile() {
        let p = HostProfile {
            host: "local".into(),
            gateways: vec![GatewayFact {
                gateway: "bifrost".into(),
                endpoint: sanitize_endpoint("http://u:secret@127.0.0.1:8080/v1?key=leakme"),
                models: vec!["m".into()],
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("secret") && !json.contains("leakme"), "no key in JSON: {json}");
        let human = render_profile(&p);
        assert!(!human.contains("secret") && !human.contains("leakme"), "no key in human output: {human}");
    }
}
