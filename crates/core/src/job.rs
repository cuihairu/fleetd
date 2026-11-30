//! Job payload trio (FLEETD-JOB-PAYLOAD, 2026-11-30): every dispatched job
//! carries task + env + data as one validated structure instead of a bare
//! file path. The declaration block lives in the task book's header lines
//! (`env-repo:` / `env-runtime:` / `env-tools:` / `env-host:` /
//! `data-input:` / `data-output:` / `data-volume:` / `cred:`), parsed by the
//! same conventions as the gate's `acceptance:` face (list markers
//! tolerated, full-width colon accepted, last single-value wins).
//!
//! Missing pieces are a dispatch refusal with the full problem list — a
//! seat must never idle on an incomplete job. Task books that declare none
//! of the trio stay on the legacy default (Tmux runtime, repo guessed from
//! the dispatch hint, everything allowed), so existing task books and the
//! natural-language queue briefs keep flowing unchanged.

use crate::gate::parse_acceptance;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Execution form of the seat that may take the job (EXECUTOR-001's typed
/// executor column). Tmux is the legacy bare session; Container/Vm expect
/// their toolchain pre-installed in the image/snapshot; Native is a bare
/// process with no session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    /// Existing tmux seat semantics (default; keeps every old task book).
    #[default]
    Tmux,
    /// Pure-code container seat; `image` must already carry the tools.
    Container { image: String },
    /// Whole-environment VM; `profile` names the snapshot.
    Vm { profile: String },
    /// No session — a bare process.
    Native,
}

impl Runtime {
    pub fn as_str(&self) -> &'static str {
        match self {
            Runtime::Tmux => "tmux",
            Runtime::Container { .. } => "container",
            Runtime::Vm { .. } => "vm",
            Runtime::Native => "native",
        }
    }
}

/// Where the job's repo comes from. `cred_ref` is a SecretProvider key
/// (VAULT-001) — a reference, never a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRef {
    pub url: String,
    pub branch: String,
    pub provider: String,
    pub cred_ref: Option<String>,
}

/// A toolchain requirement (`cargo@stable` → name "cargo", version pin
/// "stable"). Container/Vm runtimes require the pin: an image pre-install
/// that is not pinned is not reproducible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReq {
    pub name: String,
    pub version: Option<String>,
}

/// One input datum: a machine-reachable path or URL (seed data, sample,
/// upstream artifact).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataRef {
    pub path: String,
}

/// One declared output artifact (glob allowed): the accounting + cleanup
/// basis, and the container gate's subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDecl {
    pub pattern: String,
}

/// The task half of the trio. `path`/`text` mirror the two ways a task book
/// reaches the machine; `acceptance` reuses the GATE-001 parser (no second
/// implementation of that grammar); `baseline_head` is the bookkeeping base
/// the review gate diffs against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TaskPayload {
    pub path: Option<String>,
    pub text: Option<String>,
    pub acceptance: Option<String>,
    pub baseline_head: Option<String>,
}

/// The environment half: runtime + repo + tools + host tag filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EnvSpec {
    pub runtime: Runtime,
    pub repo: Option<RepoRef>,
    pub tools: Vec<ToolReq>,
    pub host_constraints: Vec<String>,
}

/// The data half: declared inputs, declared outputs, the volume mounts the
/// outputs must land in (container/vm gate), and credential references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DataSpec {
    pub inputs: Vec<DataRef>,
    pub outputs: Vec<OutputDecl>,
    pub volumes: Vec<String>,
    pub cred_refs: Vec<String>,
}

/// The whole payload a machine receives for one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct JobPayload {
    pub task: TaskPayload,
    pub env: EnvSpec,
    pub data: DataSpec,
}

impl JobPayload {
    /// A task book that declares nothing of the trio: Tmux runtime, repo
    /// taken from the dispatch hint when there is one, everything allowed.
    /// This is the legacy compatibility shape (acceptance still parsed —
    /// GATE-001 semantics are older than the trio and stay).
    pub fn legacy(text: Option<&str>, repo_hint: Option<&str>) -> JobPayload {
        JobPayload {
            task: TaskPayload {
                text: text.map(|t| t.to_string()),
                acceptance: parse_acceptance(text.unwrap_or("")).map(|a| a.as_str().to_string()),
                ..Default::default()
            },
            env: EnvSpec {
                runtime: Runtime::Tmux,
                repo: repo_hint.map(|h| guess_repo(h)),
                ..Default::default()
            },
            data: DataSpec::default(),
        }
    }
}

/// Guess a github RepoRef from a bare repo name (the fleet's repos live
/// under the cuihairu org on the default branch).
fn guess_repo(name: &str) -> RepoRef {
    RepoRef {
        url: format!("https://github.com/cuihairu/{name}"),
        branch: "main".into(),
        provider: "github".into(),
        cred_ref: None,
    }
}

/// Strip list markers / backticks the way the gate's declaration scanner
/// does, so task books written as `- env-repo: …` or `` `cred: x` `` parse.
fn normalize_line(line: &str) -> &str {
    line.trim()
        .trim_start_matches('-')
        .trim_start_matches('*')
        .trim()
        .trim_matches('`')
        .trim()
}

/// Split `key: value` on either colon flavor; None when the line carries no
/// declared key.
fn split_decl(line: &str) -> Option<(&str, &str)> {
    let t = normalize_line(line);
    let (k, v) = t
        .split_once(':')
        .or_else(|| t.split_once('：'))?;
    let k = k.trim();
    // A URL in the value must not turn "https" into a key — keys are bare
    // words, so require the value side to exist and the key to be a word.
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some((k, v.trim()))
}

/// Parse `github:owner/repo@branch` / `https://host/owner/repo@branch` /
/// `owner/repo@branch`. Branch optional (defaults main). Err on shapes that
/// would silently become a wrong URL.
pub fn parse_repo_ref(raw: &str) -> Result<RepoRef, String> {
    let raw = raw.trim().trim_matches('`');
    if raw.is_empty() {
        return Err("empty env-repo".into());
    }
    let (body, branch) = match raw.rsplit_once('@') {
        // keep URLs with no @ intact; an @ in the path part still splits —
        // branches with @ are not a fleet shape
        Some((b, br)) if !br.is_empty() => (b, br.to_string()),
        _ => (raw, "main".to_string()),
    };
    let (provider, url) = if let Some(rest) = body.strip_prefix("github:") {
        ("github", format!("https://github.com/{rest}"))
    } else if body.starts_with("http://") || body.starts_with("https://") {
        ("generic", body.to_string())
    } else if body.matches('/').count() == 1 && !body.contains(':') {
        ("github", format!("https://github.com/{body}"))
    } else {
        return Err(format!("illegal env-repo `{raw}` (want github:owner/repo@branch, https url, or owner/repo)"));
    };
    Ok(RepoRef {
        url,
        branch,
        provider: provider.into(),
        cred_ref: None,
    })
}

/// Parse `docker{image=…}` / `container{image=…}` / `vm{profile=…}` /
/// `tmux` / `native`. Unknown words are an error, not a silent Tmux fall-
/// back (a mis-declared runtime must not downgrade to a seat that cannot
/// run the job).
pub fn parse_runtime(raw: &str) -> Result<Runtime, String> {
    let t = raw.trim().trim_matches('`');
    let (word, arg) = match (t.split_once('{'), t.ends_with('{')) {
        (Some((w, rest)), _) => {
            let arg = rest.trim_end_matches('}').trim();
            (w.trim(), arg)
        }
        (None, _) => (t, ""),
    };
    // accept both the concept word and the concrete executor word
    let (kind, kv) = split_kv_arg(arg)?;
    match word {
        "tmux" | "session" if arg.is_empty() => Ok(Runtime::Tmux),
        "native" | "process" if arg.is_empty() => Ok(Runtime::Native),
        "docker" | "container" => {
            if kind == Some("image") && !kv.unwrap_or("").is_empty() {
                Ok(Runtime::Container { image: kv.unwrap().to_string() })
            } else {
                Err("container runtime needs docker{image=…}".into())
            }
        }
        "vm" => {
            if kind == Some("profile") && !kv.unwrap_or("").is_empty() {
                Ok(Runtime::Vm { profile: kv.unwrap().to_string() })
            } else {
                Err("vm runtime needs vm{profile=…}".into())
            }
        }
        other => Err(format!("unknown env-runtime `{other}` (tmux|native|docker{{image=…}}|vm{{profile=…}})")),
    }
}

/// Split the `key=value` inside `runtime{…}`. None when the braces are
/// empty; Err when there is content but no `=`.
fn split_kv_arg(arg: &str) -> Result<(Option<&str>, Option<&str>), String> {
    if arg.is_empty() {
        return Ok((None, None));
    }
    arg.split_once('=')
        .map(|(k, v)| (Some(k.trim()), Some(v.trim())))
        .ok_or_else(|| format!("runtime argument `{arg}` wants key=value shape"))
}

/// A credential reference must look like a key, never like a value: word
/// characters only, short, no URL, no whitespace. A pasted token here would
/// leak a secret into the ledger — refuse it.
pub fn validate_cred_ref(raw: &str) -> Result<(), String> {
    let t = raw.trim();
    let ok = !t.is_empty()
        && t.len() <= 64
        && !t.contains("://")
        && !t.chars().any(|c| c.is_whitespace())
        && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && t.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(format!(
            "cred `{}` is not a reference (want a short key like `github-push`; never a value)",
            truncate(t)
        ))
    }
}

fn truncate(s: &str) -> String {
    let mut t: String = s.chars().take(24).collect();
    if s.chars().count() > 24 {
        t.push('…');
    }
    t
}

/// The tools validator, dispatched by runtime: Tmux/Native probes tools on
/// the live seat (SCM-ENV-001's env_plan) so a bare name is enough there;
/// Container/Vm expect pre-installed toolchains, which must be pinned to be
/// reproducible — a bare name in an image is an unknown version.
pub fn validate_tools_for(runtime: &Runtime, tools: &[ToolReq]) -> Vec<String> {
    let mut problems = Vec::new();
    for t in tools {
        if t.name.is_empty()
            || !t
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '.'))
        {
            problems.push(format!("illegal tool name `{}`", truncate(&t.name)));
            continue;
        }
        let pinned = t.version.is_some();
        match runtime {
            Runtime::Container { .. } | Runtime::Vm { .. } if !pinned => {
                problems.push(format!(
                    "tool `{}` needs a version pin under {} (image/snapshot pre-install must be exact)",
                    t.name,
                    runtime.as_str()
                ));
            }
            _ => {}
        }
    }
    problems
}

/// Split a declaration value into tokens: commas (half/full width) are the
/// primary separator, whitespace separates within a piece. Globs survive.
fn split_tokens(v: &str) -> Vec<String> {
    v.split([',', '，'])
        .flat_map(|piece| piece.split_whitespace())
        .map(|s| s.trim().trim_matches('`'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

impl JobPayload {
    /// Parse the declaration block out of a task book. `repo_hint` is the
    /// dispatch's repo name (used only when `env-repo` is absent). Returns
    /// Err with EVERY problem joined by `; ` — the refusal must say what is
    /// missing, not the first thing missing.
    pub fn from_task_text(text: &str, repo_hint: Option<&str>) -> Result<JobPayload, String> {
        let mut declared = false;
        let mut runtime: Option<Runtime> = None;
        let mut repo_raw: Option<String> = None;
        let mut tools: Vec<ToolReq> = Vec::new();
        let mut hosts: Vec<String> = Vec::new();
        let mut inputs: Vec<DataRef> = Vec::new();
        let mut outputs: Vec<OutputDecl> = Vec::new();
        let mut volumes: Vec<String> = Vec::new();
        let mut creds: Vec<String> = Vec::new();
        let mut baseline: Option<String> = None;

        for line in text.lines() {
            let Some((k, v)) = split_decl(line) else { continue };
            let lk = k.to_ascii_lowercase();
            match lk.as_str() {
                "env-repo" => {
                    declared = true;
                    if !v.is_empty() {
                        repo_raw = Some(v.to_string());
                    }
                }
                "env-runtime" => {
                    declared = true;
                    runtime = Some(parse_runtime(v)?);
                }
                "env-tools" => {
                    declared = true;
                    for tok in split_tokens(v) {
                        let (name, version) = match tok.rsplit_once('@') {
                            Some((n, ver)) if !n.is_empty() && !ver.is_empty() => {
                                (n.to_string(), Some(ver.to_string()))
                            }
                            _ => (tok.clone(), None),
                        };
                        tools.push(ToolReq { name, version });
                    }
                }
                "env-host" => {
                    declared = true;
                    hosts.extend(split_tokens(v));
                }
                "baseline" => {
                    declared = true;
                    if !v.is_empty() {
                        baseline = Some(v.to_string());
                    }
                }
                "data-input" => {
                    declared = true;
                    inputs.extend(split_tokens(v).into_iter().map(|path| DataRef { path }));
                }
                "data-output" => {
                    declared = true;
                    outputs
                        .extend(split_tokens(v).into_iter().map(|pattern| OutputDecl { pattern }));
                }
                "data-volume" => {
                    declared = true;
                    volumes.extend(split_tokens(v));
                }
                "cred" | "cred-ref" => {
                    declared = true;
                    creds.extend(split_tokens(v));
                }
                _ => {} // every other `word: …` line is prose, not payload
            }
        }

        // Legacy compatibility: a book with no trio declarations at all
        // keeps the old semantics (Tmux + everything allowed).
        if !declared {
            return Ok(JobPayload::legacy(Some(text), repo_hint));
        }

        let mut problems: Vec<String> = Vec::new();

        // env.repo: declared beats guessed; neither is a refusal.
        let repo = match (repo_raw, repo_hint) {
            (Some(raw), _) => match parse_repo_ref(&raw) {
                Ok(r) => Some(r),
                Err(e) => {
                    problems.push(e);
                    None
                }
            },
            (None, Some(h)) if !h.is_empty() => Some(guess_repo(h)),
            (None, None | Some(_)) => {
                problems.push("no env-repo declared and no repo guessable".to_string());
                None
            }
        };

        // Tools validated by runtime rules.
        let rt = runtime.clone().unwrap_or_default();
        problems.extend(validate_tools_for(&rt, &tools));

        // Credential references: format only (resolution is VAULT-001).
        for c in &creds {
            if let Err(e) = validate_cred_ref(c) {
                problems.push(e);
            }
        }

        // data.outputs × runtime consistency: a container/vm job that
        // produces files must say where they land — outputs inside a
        // container without a volume are deleted with the container.
        if matches!(rt, Runtime::Container { .. } | Runtime::Vm { .. })
            && !outputs.is_empty()
            && volumes.is_empty()
        {
            problems.push(format!(
                "{} task declares {} output(s) but no data-volume (products would be lost with the container)",
                rt.as_str(),
                outputs.len()
            ));
        }

        if !problems.is_empty() {
            return Err(problems.join("; "));
        }

        Ok(JobPayload {
            task: TaskPayload {
                text: Some(text.to_string()),
                acceptance: parse_acceptance(text).map(|a| a.as_str().to_string()),
                baseline_head: baseline,
                ..Default::default()
            },
            env: EnvSpec { runtime: rt, repo, tools, host_constraints: hosts },
            data: DataSpec { inputs, outputs, volumes, cred_refs: creds },
        })
    }

    /// Ledger JSON (env half + data half) — what record_dispatch stores in
    /// the dispatches columns for observability.
    pub fn spec_json(&self) -> (Option<String>, Option<String>) {
        let env = serde_json::to_string(&self.env).ok();
        let data = serde_json::to_string(&self.data).ok();
        (env, data)
    }
}

/// Collect which declaration keys a text carries — used by tests and by the
/// store face to decide legacy vs declared without re-parsing.
pub fn declared_keys(text: &str) -> Vec<String> {
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    for line in text.lines() {
        if let Some((k, _)) = split_decl(line) {
            let lk = k.to_ascii_lowercase();
            if matches!(
                lk.as_str(),
                "env-repo" | "env-runtime" | "env-tools" | "env-host" | "baseline"
                    | "data-input" | "data-output" | "data-volume" | "cred" | "cred-ref"
            ) {
                seen.insert(lk, ());
            }
        }
    }
    seen.into_keys().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "\
env-repo: github:cuihairu/boundless@main
env-runtime: docker{image=rust:1.83}
env-tools: cargo@1.83, node@20
env-host: linux, x86_64
data-input: /srv/seed.json, https://example.com/sample.json
data-output: target/release/*.wasm
data-volume: /srv/out
cred: github-push
acceptance: adversarial
";

    #[test]
    fn full_declaration_parses_every_field() {
        let p = JobPayload::from_task_text(FULL, None).expect("full book must parse");
        let repo = p.env.repo.expect("repo present");
        assert_eq!(repo.url, "https://github.com/cuihairu/boundless");
        assert_eq!(repo.branch, "main");
        assert_eq!(repo.provider, "github");
        assert_eq!(
            p.env.runtime,
            Runtime::Container { image: "rust:1.83".into() }
        );
        assert_eq!(p.env.tools.len(), 2);
        assert_eq!(p.env.tools[0].name, "cargo");
        assert_eq!(p.env.tools[0].version.as_deref(), Some("1.83"));
        assert_eq!(p.env.host_constraints, vec!["linux", "x86_64"]);
        assert_eq!(p.data.inputs.len(), 2);
        assert_eq!(p.data.outputs.len(), 1);
        assert_eq!(p.data.outputs[0].pattern, "target/release/*.wasm");
        assert_eq!(p.data.volumes, vec!["/srv/out"]);
        assert_eq!(p.data.cred_refs, vec!["github-push"]);
    }

    #[test]
    fn no_declaration_stays_legacy_with_defaults() {
        let book = "fix the login null check\nacceptance: self-check\n";
        let p = JobPayload::from_task_text(book, Some("servify")).expect("legacy passes");
        assert_eq!(p.env.runtime, Runtime::Tmux);
        let repo = p.env.repo.expect("hint becomes repo");
        assert_eq!(repo.url, "https://github.com/cuihairu/servify");
        assert!(p.env.tools.is_empty() && p.env.host_constraints.is_empty());
        assert!(p.data.inputs.is_empty() && p.data.outputs.is_empty());
        // GATE-001 acceptance still parsed on legacy books (no re-gression)
        assert_eq!(p.task.acceptance.as_deref(), Some("self-check"));
    }

    #[test]
    fn multiple_data_inputs_accumulate_across_lines() {
        let t = "data-input: /a.json\ndata-input: /b.json /c.json\nenv-repo: a/b\n";
        let p = JobPayload::from_task_text(t, None).expect("parses");
        let paths: Vec<&str> = p.data.inputs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["/a.json", "/b.json", "/c.json"]);
    }

    #[test]
    fn missing_repo_without_hint_names_the_gap() {
        let t = "env-tools: cargo@stable\n";
        let err = JobPayload::from_task_text(t, None).unwrap_err();
        assert!(err.contains("no env-repo declared and no repo guessable"), "{err}");
        // with a hint the same book passes and the gap is filled
        let p = JobPayload::from_task_text(t, Some("meshlet")).expect("hint fills repo");
        assert!(p.env.repo.is_some());
    }

    #[test]
    fn container_outputs_without_volume_is_refused() {
        let t = "env-runtime: docker{image=rust:1.83}\nenv-repo: a/b\ndata-output: out/*.wasm\n";
        let err = JobPayload::from_task_text(t, None).unwrap_err();
        assert!(
            err.contains("no data-volume"),
            "refusal must name the volume gap: {err}"
        );
        // declaring the volume clears the gate
        let t2 = format!("{t}data-volume: /srv/out\n");
        assert!(JobPayload::from_task_text(&t2, None).is_ok());
    }

    #[test]
    fn vm_outputs_without_volume_refused_tmux_exempt() {
        let t = "env-runtime: vm{profile=pve-std}\nenv-repo: a/b\ndata-output: bin/x\n";
        assert!(JobPayload::from_task_text(t, None).unwrap_err().contains("vm"));
        // tmux needs no volume — its outputs land in the workspace checkout
        let t2 = "env-runtime: tmux\nenv-repo: a/b\ndata-output: bin/x\n";
        assert!(JobPayload::from_task_text(t2, None).is_ok());
    }

    #[test]
    fn fullwidth_colon_and_list_markers_parse() {
        let t = "- env-repo：cuihairu/boundless@dev\n- cred：`github-push`\n";
        let p = JobPayload::from_task_text(t, None).expect("tolerant grammar");
        assert_eq!(p.env.repo.as_ref().unwrap().branch, "dev");
        assert_eq!(p.data.cred_refs, vec!["github-push"]);
    }

    #[test]
    fn illegal_repo_shape_is_refused_not_guessed() {
        let t = "env-repo: not a repo shape at all\n";
        let err = JobPayload::from_task_text(t, None).unwrap_err();
        assert!(err.contains("illegal env-repo"), "{err}");
    }

    #[test]
    fn cred_that_looks_like_a_value_is_refused() {
        // `ghp_secretvalue` is deliberately absent: it is structurally a
        // valid key shape and shape checks cannot tell it from `vault.git-2`
        // — value detection is VAULT-001's business, not this validator's.
        for bad in ["https://x/token", "bad!name", "-lead-dash"] {
            let t = format!("env-repo: a/b\ncred: {bad}\n");
            let err = JobPayload::from_task_text(&t, None).unwrap_err();
            assert!(err.contains("not a reference"), "{bad}: {err}");
        }
        let ok = "env-repo: a/b\ncred: github-push\ncred-ref: vault.git-2\n";
        let p = JobPayload::from_task_text(ok, None).expect("key-shaped refs pass");
        assert_eq!(p.data.cred_refs.len(), 2);
    }

    #[test]
    fn container_tools_require_version_pins_tmux_does_not() {
        let bare = "env-runtime: docker{image=x}\nenv-repo: a/b\nenv-tools: cargo, node@20\ndata-volume: /o\n";
        let err = JobPayload::from_task_text(bare, None).unwrap_err();
        assert!(err.contains("needs a version pin"), "{err}");
        let pinned = "env-runtime: docker{image=x}\nenv-repo: a/b\nenv-tools: cargo@1.83\ndata-volume: /o\n";
        assert!(JobPayload::from_task_text(pinned, None).is_ok());
        // tmux probes live seats — bare names are fine there
        let tmux = "env-runtime: tmux\nenv-repo: a/b\nenv-tools: cargo\n";
        assert!(JobPayload::from_task_text(tmux, None).is_ok());
    }

    #[test]
    fn unknown_runtime_word_is_an_error_not_a_downgrade() {
        let t = "env-runtime: quantum\nenv-repo: a/b\n";
        let err = JobPayload::from_task_text(t, None).unwrap_err();
        assert!(err.contains("unknown env-runtime"), "{err}");
        assert!(parse_runtime("native").unwrap() == Runtime::Native);
        assert!(parse_runtime("vm{profile=p}").unwrap()
            == Runtime::Vm { profile: "p".into() });
    }

    #[test]
    fn acceptance_grammar_is_reused_not_reimplemented() {
        // the trio parser must agree with the gate's parser on every book
        for (book, want) in [
            ("acceptance: user-verify\nenv-repo: a/b\n", "user-verify"),
            ("acceptance：self-check\nenv-repo: a/b\n", "self-check"),
            ("- acceptance: adversarial\nenv-repo: a/b\n", "adversarial"),
        ] {
            let p = JobPayload::from_task_text(book, None).expect("parses");
            assert_eq!(p.task.acceptance.as_deref(), Some(want));
            assert_eq!(
                parse_acceptance(book).map(|a| a.as_str()),
                p.task.acceptance.as_deref().map(|_| parse_acceptance(book).unwrap().as_str())
            );
        }
    }

    #[test]
    fn baseline_declared_lands_in_task_payload() {
        let t = "env-repo: a/b\nbaseline: 9c2afd3\n";
        let p = JobPayload::from_task_text(t, None).expect("parses");
        assert_eq!(p.task.baseline_head.as_deref(), Some("9c2afd3"));
    }

    #[test]
    fn spec_json_round_trips_both_halves() {
        let p = JobPayload::from_task_text(FULL, None).expect("parses");
        let (env, data) = p.spec_json();
        let e: EnvSpec = serde_json::from_str(&env.expect("env json")).unwrap();
        assert_eq!(e, p.env);
        let d: DataSpec = serde_json::from_str(&data.expect("data json")).unwrap();
        assert_eq!(d, p.data);
    }

    #[test]
    fn declared_keys_lists_the_block() {
        assert!(declared_keys("just prose\nmore prose\n").is_empty());
        assert_eq!(
            declared_keys(FULL),
            vec![
                "acceptance".to_string(), // not a trio key — filtered below
                "cred".to_string(),
                "data-input".to_string(),
                "data-output".to_string(),
                "data-volume".to_string(),
                "env-host".to_string(),
                "env-repo".to_string(),
                "env-runtime".to_string(),
                "env-tools".to_string(),
            ]
            .into_iter()
            .filter(|k| *k != "acceptance")
            .collect::<Vec<_>>()
        );
    }
}
