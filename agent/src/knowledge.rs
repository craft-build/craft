//! In-process argosy integration: the knowledge service.
//!
//! The `argosy` crate is linked directly (no subprocess, no MCP transport):
//! its `McpState` sync handlers are called from portable builtin tools
//! registered as first-class native tools. One process-global service
//! owns the state (index/dedup) so the TUI, ACP, headless surfaces and every
//! subagent share it. Argosy keeps its own data under its own state dir
//! (`~/.local/state/argosy`, keyed by project root) — nothing is relocated
//! into craft's state dir.
//!
//! The module is named `knowledge` (not `argosy`) so it never shadows the
//! extern crate in path resolution.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

/// The concrete store behind the service: one cached project session per
/// root, each indexing the argosy store's project engine with
/// animist-backed embeddings (lazy: the model loads on first embed).
pub type Store = argosy::mcp::McpState<argosy::index::animist::LazyAnimistProvider>;

/// Argosy tool names as craft registers them (crate wire names remapped by
/// `native_name`), in `tool_definitions()` order. Pinned by a test against
/// the crate so a new upstream tool cannot register silently. The crate's
/// `get_skill` is absent: the builtin `skill` tool already serves argosy
/// skills (with filesystem shadowing) via [`skill_bodies`].
pub const TOOL_NAMES: &[&str] = &[
    "search",
    "list_skills",
    "search_rules",
    "read_memory",
    "read_document",
    "get_outline",
    "edit_memory",
    "write_memory",
    "delete_memory",
    "write_rule",
    "delete_rule",
    "write_document",
    "delete_document",
    "promote",
    "ask",
    // code-tools
    "outline",
    "zoom",
    "astgrep",
    "conflicts",
    "inspect",
    "callgraph",
    "repomap",
    "start_review",
    "review_diff",
    "report_finding",
    "review_findings",
];

/// The read-only subset (permission documentation + subagent budgets).
pub const READ_ONLY_TOOLS: &[&str] = &[
    "search",
    "list_skills",
    "search_rules",
    "read_memory",
    "read_document",
    "get_outline",
    "ask",
    "outline",
    "zoom",
    "inspect",
    "callgraph",
    "repomap",
    "review_diff",
    "review_findings",
];

/// The code-tools subset (handled by `CodeTools`, not the store).
const CODE_TOOLS: &[&str] = &[
    "outline",
    "zoom",
    "astgrep",
    "conflicts",
    "inspect",
    "callgraph",
    "repomap",
    "start_review",
    "review_diff",
    "report_finding",
    "review_findings",
];

/// Whether `tool` (without prefix) is routed to `CodeTools`.
fn is_code_tool(tool: &str) -> bool {
    CODE_TOOLS.contains(&tool)
}

/// The native name craft registers an argosy crate tool under: the
/// crate name unless it collides with a craft builtin.
fn native_name(crate_name: &str) -> &str {
    match crate_name {
        "read" => "read_document",
        other => other,
    }
}

/// Whether a tool name is one of ours.
pub fn is_argosy_tool(name: &str) -> bool {
    TOOL_NAMES.contains(&name)
}

/// The argosy-visible skills for a project root: `(name, SKILL.md body)`
/// pairs from `list_skills` + `skill`. Empty when the service is down.
pub fn skill_bodies(cwd: &Path) -> Vec<(String, String)> {
    let service = ArgosyService::global();
    if service.init_error().is_some() {
        return Vec::new();
    }
    let Ok(report) = service.execute("list_skills", serde_json::json!({ "cwd": cwd })) else {
        return Vec::new();
    };
    let Some(names) = report.get("skills").and_then(Value::as_array) else {
        return Vec::new();
    };
    // The report types are Serialize-only upstream; read the two fields we
    // need off the JSON directly.
    names
        .clone()
        .into_iter()
        .filter(|s| !s.get("shadowed").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|s| {
            let name = s.get("name")?.as_str()?.to_string();
            let params = serde_json::json!({ "cwd": cwd, "name": name });
            service
                .execute("skill", params)
                .ok()
                .and_then(|v| v.get("content").and_then(Value::as_str).map(str::to_string))
                .map(|content| (name, content))
        })
        .collect()
}

/// The process-global service. Construction mirrors argosy's `cmd_mcp`:
/// load the user config, resolve the embedding backend (local tract model
/// or remote server, with its cache override), open projects lazily
/// through a session factory, and attach the decision provider
/// (Jev-compatible endpoint or in-process tract model) when
/// `decision.enabled` is set.
pub struct ArgosyService {
    store: Arc<Mutex<Option<Store>>>,
    decision: Arc<dyn argosy::decision::DecisionProvider>,
    decision_note: Option<String>,
    code: Arc<argosy::codetools::CodeTools>,
    init_error: Option<String>,
}

/// Build the configured decision provider. A failed construction disables
/// decisions for the process and records why, so auto-review can name the
/// fallback.
fn decision_provider(
    config: &argosy::config::DecisionConfig,
) -> (Arc<dyn argosy::decision::DecisionProvider>, Option<String>) {
    match argosy::decision::provider_from_config(config) {
        Ok(provider) => (Arc::from(provider), None),
        Err(err) => {
            tracing::warn!(error = %err, "argosy decision provider disabled");
            (
                Arc::new(argosy::decision::Disabled),
                Some(format!("{err:#}")),
            )
        }
    }
}

/// Opens the knowledge half over `state_root`, mirroring argosy's
/// `cmd_mcp`: the embedding spec must resolve up front; projects then
/// open lazily through a session factory, each bringing over whatever an
/// earlier argosy left in the old layout and opening on a current index.
fn build_store(
    config: &argosy::config::Config,
    decision: Arc<dyn argosy::decision::DecisionProvider>,
    state_root: &Path,
) -> Result<Store, String> {
    let default_k = config.index.mcp_default_k;
    let chunk = config.chunk_config();
    let trust = config.trust_policy();
    let spec = argosy::index::animist::ProviderSpec::from_config(config, config.embed_cache_dir())
        .map_err(|err| format!("{err:#}"))?;
    let state_root = state_root.to_path_buf();
    let catalog_root = state_root.clone();
    // Projects open lazily by canonical root and stay cached for the
    // process lifetime.
    let factory: argosy::mcp::SessionFactory<argosy::index::animist::LazyAnimistProvider> =
        Arc::new(move |root| {
            let project = argosy::store::Project::open_at(&state_root, root)?;
            for note in project.migration().notes() {
                tracing::info!(root = %root.display(), note = %note, "argosy store migration");
            }
            let mut engine = argosy::store::ProjectEngine::open(
                project.store(),
                project.slug(),
                argosy::index::animist::LazyAnimistProvider::new(spec.clone()),
                argosy::store::EngineSettings {
                    chunk,
                    namespaces: None,
                },
            )?;
            // The session opens on a current index. A build that fails
            // must not fail the open: the segments on disk still serve,
            // and every write tries again.
            if let Err(err) = engine.ensure_indexed(|_| {}) {
                tracing::warn!(
                    root = %root.display(),
                    error = %err,
                    "argosy index build failed; serving the segments on disk"
                );
            }
            Ok(argosy::mcp::ProjectSession::new(engine)?
                .with_default_k(default_k)
                .with_trust_policy(trust.clone()))
        });
    Ok(Store::new(factory)
        .with_session_limits(config.session.project_ttl(), config.session.project_max)
        .with_catalog_state_root(catalog_root)
        .with_decision(decision))
}

/// The code-tools half of the service, grounded like `argosy mcp`:
/// `start_review` runs the deterministic pattern pre-pass over the
/// project's styleguide rules and `report_finding` validates rule URIs,
/// both through the shared session cache, so a review sees the bundles
/// the knowledge tools do. Lock order is reviews → knowledge sessions
/// (the knowledge path never takes the reviews lock), so the two dispatch
/// paths cannot deadlock.
fn build_code_tools(
    config: &argosy::config::Config,
    decision: Arc<dyn argosy::decision::DecisionProvider>,
    store: Arc<Mutex<Option<Store>>>,
    init_error: Option<String>,
) -> Arc<argosy::codetools::CodeTools> {
    let grounding: argosy::codetools::review::ReviewGrounding = Arc::new(move |root| {
        with_store(&store, init_error.as_deref(), |store| {
            store.session(root)?.review_rules()
        })
    });
    Arc::new(
        argosy::codetools::CodeTools::default()
            .with_decision(decision)
            .with_review_limits(config.session.review_ttl(), config.session.review_max)
            .with_review_grounding(grounding),
    )
}

/// Runs `op` on the open store, or fails naming why the service could
/// not initialize.
fn with_store<T>(
    store: &Mutex<Option<Store>>,
    init_error: Option<&str>,
    op: impl FnOnce(&mut Store) -> argosy::Result<T>,
) -> argosy::Result<T> {
    let mut guard = store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(store) = guard.as_mut() else {
        return Err(argosy::Error::Validation {
            reason: format!(
                "the argosy service failed to initialize{}",
                init_error.map(|e| format!(": {e}")).unwrap_or_default()
            ),
        });
    };
    op(store)
}

impl ArgosyService {
    fn new() -> Self {
        let config = argosy::config::Config::load();
        let (decision, decision_note) = match &config {
            Ok(config) => decision_provider(&config.decision),
            Err(_) => (
                Arc::new(argosy::decision::Disabled) as Arc<dyn argosy::decision::DecisionProvider>,
                None,
            ),
        };
        let store = Arc::new(Mutex::new(None));
        let state_root = argosy::pull::state_dir().map_err(|err| format!("{err:#}"));
        let opened = match (&config, state_root) {
            (Ok(config), Ok(state_root)) => build_store(config, decision.clone(), &state_root),
            (Err(err), _) => Err(format!("argosy config: {err:#}")),
            (_, Err(err)) => Err(err),
        };
        let init_error = match opened {
            Ok(built) => {
                *store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(built);
                None
            }
            Err(err) => {
                tracing::warn!(error = %err, "argosy service failed to initialize");
                Some(err)
            }
        };
        let code = match &config {
            Ok(config) => build_code_tools(
                config,
                decision.clone(),
                Arc::clone(&store),
                init_error.clone(),
            ),
            Err(_) => Arc::new(argosy::codetools::CodeTools::default()),
        };
        Self {
            store,
            decision,
            decision_note,
            code,
            init_error,
        }
    }

    /// The process-global service, built on first use. Construction may
    /// build a `reqwest::blocking` client from the decision config, which
    /// panics inside an async context — so the first build hops to a plain
    /// thread when the caller is on a runtime.
    pub fn global() -> &'static Self {
        static SERVICE: OnceLock<ArgosyService> = OnceLock::new();
        if let Some(service) = SERVICE.get() {
            return service;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return SERVICE.get_or_init(Self::new);
        }
        std::thread::scope(|scope| {
            scope
                .spawn(|| SERVICE.get_or_init(Self::new))
                .join()
                .expect("argosy service init thread panicked")
        })
    }

    /// The configured decision provider (a `Disabled` no-op when
    /// `decision.enabled` is unset). Shared with the auto-approval gate.
    pub fn decision(&self) -> Arc<dyn argosy::decision::DecisionProvider> {
        self.decision.clone()
    }

    /// Why the configured decision provider could not be built, when it
    /// could not be.
    pub fn decision_note(&self) -> Option<&str> {
        self.decision_note.as_deref()
    }

    /// Why the store failed to initialize, when it did.
    pub fn init_error(&self) -> Option<&str> {
        self.init_error.as_deref()
    }

    /// Read one `argosy://` resource of the project at `root` (the
    /// builtin `argosy://` namespace of the read tool): any concept in
    /// any active argosy, plus the pseudo-resources (`_argosys`, the
    /// global `catalog`, `<name>/_index`). Blocking — run under
    /// `spawn_blocking`. Unlike tool calls, resources carry no `cwd`, so
    /// the read tool pins them to its workspace root rather than the
    /// process working directory.
    pub fn read_resource(&self, root: &Path, uri: &str) -> std::result::Result<String, String> {
        with_store(&self.store, self.init_error.as_deref(), |store| {
            if uri == argosy::mcp::CATALOG_URI {
                // The catalog is global: it needs no project session.
                store.read_resource(uri)
            } else {
                store.session(root)?.read_resource(uri)
            }
        })
        .map(|body| body.text)
        .map_err(|error| format!("argosy: {error:#}"))
    }

    /// Execute one argosy tool call. `tool` is the native name. Blocking by
    /// nature — callers run it under `spawn_blocking`. The report types serialize to JSON.
    pub fn execute(&self, tool: &str, args: Value) -> Result<Value, String> {
        use argosy::mcp as m;

        macro_rules! call {
            ($method:ident, $ty:ty) => {{
                let params: $ty = serde_json::from_value(args)
                    .map_err(|e| format!("invalid arguments for `{tool}`: {e}"))?;
                let out = with_store(&self.store, self.init_error.as_deref(), |store| {
                    store.$method(params)
                })
                .map_err(|e| format!("{e:#}"))?;
                serde_json::to_value(out).map_err(|e| format!("serialize report: {e}"))
            }};
        }
        macro_rules! call_code {
            ($handler:expr, $ty:ty) => {{
                let params: $ty = serde_json::from_value(args)
                    .map_err(|e| format!("invalid arguments for `{tool}`: {e}"))?;
                let out = $handler(&self.code, params).map_err(|e| format!("{e:#}"))?;
                serde_json::to_value(out).map_err(|e| format!("serialize report: {e}"))
            }};
        }
        match tool {
            "search" => call!(search, m::SearchParams),
            "search_rules" => call!(search_rules, m::RulesParams),
            "ask" => call!(ask, m::AskParams),
            "list_skills" => call!(list_skills, m::ListSkillsParams),
            "skill" => call!(skill, m::GetSkillParams),
            "read_memory" => call!(read_memory, m::ReadPathParams),
            "read_document" => call!(read, m::ReadParams),
            "get_outline" => call!(outline, m::OutlineParams),
            "edit_memory" => call!(edit_memory, m::EditParams),
            "write_memory" => call!(write_memory, m::WriteParams),
            "delete_memory" => call!(delete_memory, m::DeleteParams),
            "write_rule" => call!(write_rule, m::WriteParams),
            "delete_rule" => call!(delete_rule, m::DeleteParams),
            "write_document" => call!(write_document, m::WriteParams),
            "delete_document" => call!(delete_document, m::DeleteParams),
            "promote" => call!(promote, m::PromoteParams),
            "outline" => call_code!(
                argosy::codetools::outline::run,
                argosy::codetools::outline::OutlineParams
            ),
            "zoom" => call_code!(
                argosy::codetools::zoom::run,
                argosy::codetools::zoom::ZoomParams
            ),
            "astgrep" => call_code!(
                argosy::codetools::astgrep::run,
                argosy::codetools::astgrep::AstgrepParams
            ),
            "conflicts" => call_code!(
                argosy::codetools::conflicts::run,
                argosy::codetools::conflicts::ConflictsParams
            ),
            "inspect" => call_code!(
                argosy::codetools::inspect::run,
                argosy::codetools::inspect::InspectParams
            ),
            "callgraph" => call_code!(
                argosy::codetools::callgraph::run,
                argosy::codetools::callgraph::CallgraphParams
            ),
            "repomap" => call_code!(
                argosy::codetools::repomap::run,
                argosy::codetools::repomap::RepomapParams
            ),
            "start_review" => call_code!(
                argosy::codetools::review::start_review,
                argosy::codetools::review::StartReviewParams
            ),
            "review_diff" => call_code!(
                argosy::codetools::review::review_diff,
                argosy::codetools::review::ReviewDiffParams
            ),
            "report_finding" => call_code!(
                argosy::codetools::review::report_finding,
                argosy::codetools::review::ReportFindingParams
            ),
            "review_findings" => call_code!(
                argosy::codetools::review::review_findings,
                argosy::codetools::review::ReviewFindingsParams
            ),
            other => Err(format!("unknown argosy tool: {other}")),
        }
    }
}

/// One registered argosy tool: wire name, description, and input schema.
pub struct ToolDef {
    /// Leaked once so per-turn registration can key on `&'static str`.
    pub native: &'static str,
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// The argosy tool definitions mapped to craft's registration shape,
/// registered under native names (crate tool `read` becomes `read_document`
/// to avoid the craft builtin). Cached: names are leaked once so
/// `builtin_tool_table` (rebuilt per turn) can hand out `&'static str` keys
/// without leaking per call.
pub fn tool_definitions() -> &'static Vec<ToolDef> {
    static DEFS: OnceLock<Vec<ToolDef>> = OnceLock::new();
    DEFS.get_or_init(|| {
        argosy::mcp::tool_definitions()
            .into_iter()
            // The crate's `get_skill` is not registered: the builtin
            // `skill` tool serves argosy skills via `skill_bodies`, and
            // registering both would collide on the name.
            .filter(|tool| tool.name != "get_skill")
            .map(|tool| {
                let native = native_name(&tool.name);
                let description = if tool.name == "search" {
                    format!(
                        "Semantic search over the project's knowledge base \
(argosy: skills, memories, rules, documents). Not file content search — \
use grep/glob for that. {}",
                        tool.description.clone().unwrap_or_default()
                    )
                } else {
                    tool.description.clone().unwrap_or_default().to_string()
                };
                ToolDef {
                    native: Box::leak(native.to_string().into_boxed_str()),
                    name: native.to_string(),
                    description,
                    schema: serde_json::to_value(&tool.input_schema)
                        .unwrap_or_else(|_| serde_json::json!({"type": "object"})),
                }
            })
            .collect()
    })
}

/// `dream` prompt body (memory consolidation workflow), via the argosy
/// prompt resolver.
pub fn dream_prompt() -> Result<String, String> {
    prompt_body("dream", None)
}

/// `scan` prompt body (project documentation workflow).
pub fn scan_prompt() -> Result<String, String> {
    prompt_body("scan", None)
}

fn prompt_body(
    name: &str,
    arguments: Option<&serde_json::Map<String, Value>>,
) -> Result<String, String> {
    let result = argosy::mcp::get_prompt_result(name, arguments)
        .ok()
        .flatten()
        .ok_or_else(|| format!("unknown argosy prompt: {name}"))?;
    Ok(result
        .messages
        .into_iter()
        .map(|message| match message.content {
            rmcp::model::ContentBlock::Text(text) => text.text,
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// The rendered `review` prompt: `base`/`commit` select the diff scope,
/// `focus_files` narrows the review.
pub fn review_prompt(
    base: Option<&str>,
    commit: Option<&str>,
    focus_files: &[String],
) -> Result<String, String> {
    let mut arguments = serde_json::Map::new();
    if let Some(base) = base {
        arguments.insert("base".into(), Value::String(base.to_string()));
    }
    if let Some(commit) = commit {
        arguments.insert("commit".into(), Value::String(commit.to_string()));
    }
    if !focus_files.is_empty() {
        arguments.insert(
            "focus_files".into(),
            Value::Array(
                focus_files
                    .iter()
                    .map(|f| Value::String(f.clone()))
                    .collect(),
            ),
        );
    }
    prompt_body("review", Some(&arguments))
}

pub async fn call_tool(tool: String, args: Value) -> Result<Value, String> {
    // Code tools work without the store; knowledge tools do not.
    let init_error = (!is_code_tool(&tool))
        .then(|| ArgosyService::global().init_error().map(str::to_string))
        .flatten();
    tokio::task::spawn_blocking(move || {
        if let Some(err) = init_error {
            return Err(format!("argosy unavailable: {err}"));
        }
        ArgosyService::global().execute(&tool, args)
    })
    .await
    .map_err(|e| format!("argosy tool task failed: {e}"))?
}

/// A scalar string field of a JSON report.
fn report_str<'a>(report: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    report.get(key).and_then(serde_json::Value::as_str)
}

/// `search`-shaped reports (`SearchReport.hits`): one URI row per hit with
/// score and description, indented facets. Rule hits also carry the
/// `priority` word and the `## Good`/`## Bad` sections; every hit carries
/// its provenance (`argosy`/`kind`/`trust`), the body `lines` it covers
/// and its `handle` (both widen into a `read_document`), and the matched
/// `passage` — imported passages arrive `<untrusted-content …>`-wrapped
/// upstream and are passed through verbatim.
fn render_hits(report: &serde_json::Value) -> Option<String> {
    let hits = report.get("hits")?.as_array()?;
    if hits.is_empty() {
        return Some("no hits".to_string());
    }
    let mut rows = Vec::new();
    for hit in hits {
        let uri = report_str(hit, "uri").unwrap_or("<missing uri>");
        let head = match hit.get("score").and_then(serde_json::Value::as_f64) {
            Some(score) => format!("{uri} (score {score:.2})"),
            None => uri.to_string(),
        };
        let mut row = vec![head];
        if let (Some(argosy), Some(kind)) = (report_str(hit, "argosy"), report_str(hit, "kind")) {
            let trust = report_str(hit, "trust").unwrap_or("unverified");
            row.push(format!("  from {argosy} ({kind}, trust: {trust})"));
        }
        if let Some(desc) = report_str(hit, "description") {
            row.push(format!("  {desc}"));
        }
        for key in ["language", "category"] {
            if let Some(value) = report_str(hit, key) {
                row.push(format!("  {key}: {value}"));
            }
        }
        if let Some(tags) = hit.get("tags").and_then(serde_json::Value::as_array) {
            let tags: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
            if !tags.is_empty() {
                row.push(format!("  tags: {}", tags.join(", ")));
            }
        }
        if let Some(priority) = report_str(hit, "priority") {
            row.push(format!("  priority: {priority}"));
        }
        let lines = (
            hit.get("start_line").and_then(serde_json::Value::as_u64),
            hit.get("end_line").and_then(serde_json::Value::as_u64),
        );
        if let (Some(start), Some(end)) = lines {
            match report_str(hit, "heading_path").filter(|heading| !heading.is_empty()) {
                Some(heading) => row.push(format!("  lines {start}-{end} under {heading}")),
                None => row.push(format!("  lines {start}-{end}")),
            }
        }
        if let Some(handle) = report_str(hit, "handle") {
            row.push(format!("  handle: {handle}"));
        }
        if let Some(passage) = report_str(hit, "passage") {
            row.push(format!("  passage: {passage}"));
        }
        for key in ["good", "bad"] {
            if let Some(text) = report_str(hit, key) {
                row.push(format!("  {key}: {text}"));
            }
        }
        rows.push(row.join("\n"));
    }
    Some(rows.join("\n\n"))
}

/// Render an argosy tool report (`ArgosyService::execute` output) as
/// human-readable text instead of pretty-printed JSON: reports whose point
/// is one embedded text block (`content`/`text`/`drafted`) surface it
/// directly, structured reports (search, skills, outlines, writes, review)
/// render as compact rows. Unknown shapes fall back to pretty JSON.
pub fn render_report_text(tool: &str, report: &serde_json::Value) -> String {
    let text = || report_str(report, "text").map(str::to_string);
    let fallback = || {
        serde_json::to_string_pretty(report)
            .unwrap_or_else(|e| format!("{{\"error\":\"serialize: {e}\"}}"))
    };

    match tool {
        // Codetools reports embed pre-rendered text: show it as-is.
        "zoom" | "inspect" | "callgraph" | "conflicts" | "astgrep" | "repomap" => {
            text().unwrap_or_else(fallback)
        }
        "outline" => {
            let mut out = text().unwrap_or_else(fallback);
            if report.get("truncated").and_then(serde_json::Value::as_bool) == Some(true) {
                out.push_str(
                    "\n\n(outline truncated at the 30 KB cap — narrow the path to see more)",
                );
            }
            out
        }
        // Content reads: the raw markdown is the whole result; a partial
        // read names the body lines it covers.
        "skill" | "read_memory" => report_str(report, "content")
            .map(str::to_string)
            .unwrap_or_else(fallback),
        "read_document" => {
            let Some(content) = report_str(report, "content") else {
                return fallback();
            };
            match report.get("lines") {
                Some(lines) => format!("[lines {}-{}]\n{content}", lines["start"], lines["end"]),
                None => content.to_string(),
            }
        }
        "get_outline" => {
            let Some(sections) = report.get("sections").and_then(serde_json::Value::as_array)
            else {
                return fallback();
            };
            let mut out = format!(
                "{} — {} lines, {} bytes",
                report_str(report, "uri").unwrap_or("<missing uri>"),
                report
                    .get("lines")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                report
                    .get("bytes")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
            );
            for section in sections {
                out.push_str(&format!(
                    "\n{}: lines {}-{} ({} bytes)",
                    report_str(section, "heading_path")
                        .filter(|heading| !heading.is_empty())
                        .unwrap_or("(before the first heading)"),
                    section
                        .get("start_line")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    section
                        .get("end_line")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    section
                        .get("bytes")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                ));
            }
            out
        }
        "promote" => {
            let Some(drafted) = report_str(report, "drafted") else {
                return fallback();
            };
            let mut out = format!(
                "promoted to {} (a {})\n\n{drafted}",
                report_str(report, "new_uri").unwrap_or("<missing uri>"),
                report_str(report, "target").unwrap_or("document"),
            );
            if report.get("indexed").and_then(serde_json::Value::as_bool) != Some(true)
                && let Some(err) = report_str(report, "index_error")
            {
                out.push_str(&format!("\n\nwarning: not indexed: {err}"));
            }
            out
        }
        "search" | "search_rules" => render_hits(report).unwrap_or_else(fallback),
        "ask" => {
            let mut out = format!("question: {}", report_str(report, "query").unwrap_or(""));
            match report_str(report, "mode") {
                Some("selected") => {
                    out.push_str("\nmode: selected");
                    if let Some(selected) = report.get("selected") {
                        out.push_str(&format!(
                            "\nanswer: {}",
                            report_str(selected, "label").unwrap_or(""),
                        ));
                    }
                }
                mode => {
                    out.push_str(&format!("\nmode: {}", mode.unwrap_or("search")));
                    if let Some(note) = report_str(report, "note") {
                        out.push_str(&format!("\n{note}"));
                    }
                }
            }
            if let Some(candidates) =
                render_hits(&serde_json::json!({ "hits": report.get("candidates") }))
            {
                out.push_str("\n\ncandidates:\n");
                out.push_str(&candidates);
            }
            out
        }
        "list_skills" => {
            let Some(skills) = report.get("skills").and_then(serde_json::Value::as_array) else {
                return fallback();
            };
            if skills.is_empty() {
                return "no skills".to_string();
            }
            let rows: Vec<String> = skills
                .iter()
                .map(|skill| {
                    let name = report_str(skill, "name").unwrap_or("<missing>");
                    let desc = report_str(skill, "description").unwrap_or("");
                    let verified = report_str(skill, "verified").unwrap_or("unverified");
                    let mut extra = report_str(skill, "argosy").unwrap_or_default().to_string();
                    if skill.get("shadowed").and_then(serde_json::Value::as_bool) == Some(true) {
                        extra.push_str(" (shadowed)");
                    }
                    format!("{name} — {desc} [{verified}, {extra}]")
                })
                .collect();
            rows.join("\n")
        }
        // Mutating reports (`WriteReport`): the machine summary is one row.
        "write_memory" | "edit_memory" | "write_rule" | "write_document" | "delete_memory"
        | "delete_rule" | "delete_document" => {
            let action = report_str(report, "action").unwrap_or("written");
            let uri = report_str(report, "uri").unwrap_or("<missing uri>");
            let mut out = match report.get("bytes").and_then(serde_json::Value::as_u64) {
                Some(bytes) => format!("{action} {uri} ({bytes} bytes)"),
                None => format!("{action} {uri}"),
            };
            if report.get("indexed").and_then(serde_json::Value::as_bool) != Some(true) {
                match report_str(report, "index_error") {
                    Some(err) => out.push_str(&format!(" — not indexed: {err}")),
                    None => out.push_str(" — not indexed"),
                }
            }
            out
        }
        "start_review" => {
            let mut out = format!(
                "review {} over {}",
                report_str(report, "review_id").unwrap_or(""),
                report_str(report, "comparison").unwrap_or(""),
            );
            if let Some(files) = report
                .get("changed_files")
                .and_then(serde_json::Value::as_array)
            {
                out.push_str(&format!(
                    ": {} changed file{}\n{}",
                    files.len(),
                    if files.len() == 1 { "" } else { "s" },
                    files
                        .iter()
                        .filter_map(|f| f.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                ));
            }
            if let Some(prepass) = report.get("prepass") {
                let count = |key: &str| {
                    prepass
                        .get(key)
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0)
                };
                match prepass.get("status").and_then(serde_json::Value::as_str) {
                    Some("ran") => {
                        out.push_str(&format!(
                            "\npattern pre-pass ran: {} rules, {} findings already recorded \
                             with origin `pattern` (audit them via review_findings)",
                            count("rules"),
                            count("findings"),
                        ));
                        if count("invalid_patterns") > 0 {
                            out.push_str(&format!(
                                "; {} rules had invalid patterns and were skipped",
                                count("invalid_patterns")
                            ));
                        }
                        if prepass
                            .get("truncated")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                        {
                            out.push_str("; flood caps dropped further matches");
                        }
                    }
                    Some("unavailable") => {
                        if let Some(reason) = report_str(prepass, "reason") {
                            out.push_str(&format!("\npattern pre-pass unavailable: {reason}"));
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        "review_diff" => {
            if let Some(diff) = report_str(report, "diff") {
                return diff.to_string();
            }
            match report
                .get("changed_files")
                .and_then(serde_json::Value::as_array)
            {
                Some(files) => files
                    .iter()
                    .filter_map(|f| f.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => fallback(),
            }
        }
        "report_finding" => {
            let mut out = match report.get("created").and_then(serde_json::Value::as_bool) {
                Some(true) => format!(
                    "recorded finding {}",
                    report_str(report, "finding_id").unwrap_or(""),
                ),
                _ => format!(
                    "finding {} already recorded",
                    report_str(report, "finding_id").unwrap_or(""),
                ),
            };
            if let Some(n) = report
                .get("finding_count")
                .and_then(serde_json::Value::as_u64)
            {
                out.push_str(&format!(" ({n} in review)"))
            }
            out
        }
        "review_findings" => {
            let Some(findings) = report.get("findings").and_then(serde_json::Value::as_array)
            else {
                return fallback();
            };
            if findings.is_empty() {
                return "no findings recorded".to_string();
            }
            let mut out = format!(
                "review {} — {} findings:\n",
                report_str(report, "review_id").unwrap_or(""),
                findings.len()
            );
            let rows: Vec<String> = findings
                .iter()
                .map(|f| {
                    let mut row = format!(
                        "[{}] {} ({}:{})",
                        report_str(f, "priority").unwrap_or("?"),
                        report_str(f, "title").unwrap_or(""),
                        report_str(f, "path").unwrap_or(""),
                        f.get("line_start")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    );
                    if let Some(body) = report_str(f, "body") {
                        row.push('\n');
                        row.push_str(body);
                    }
                    if let Some(suggestion) = report_str(f, "suggestion") {
                        row.push_str(&format!("\nsuggestion: {suggestion}"));
                    }
                    row
                })
                .collect();
            out.push_str(&rows.join("\n\n"));
            out
        }
        _ => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_names_match_the_crate_definitions() {
        let defs = tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, TOOL_NAMES.to_vec());
    }

    #[test]
    fn native_names_are_recognized() {
        assert!(is_argosy_tool("search"));
        assert!(is_argosy_tool("review_findings"));
        assert!(is_argosy_tool("read_document"));
        assert!(is_argosy_tool("inspect"));
        assert!(!is_argosy_tool("nope"));
        assert!(!is_argosy_tool("argosy__search"));
    }

    #[test]
    fn a_failed_decision_provider_is_disabled_with_a_note() {
        let config = argosy::config::DecisionConfig {
            enabled: true,
            provider: argosy::config::DecisionProviderConfig::Jev,
            endpoint: None,
            ..Default::default()
        };
        let (decision, note) = decision_provider(&config);
        assert!(!decision.is_enabled());
        let note = note.expect("a failed provider records why");
        assert!(note.contains("endpoint"), "{note}");
    }

    #[test]
    fn every_definition_carries_a_schema() {
        for def in tool_definitions() {
            assert!(def.schema.is_object(), "{}", def.native);
            assert!(!def.description.is_empty(), "{}", def.native);
        }
    }

    #[test]
    fn unknown_tool_errors() {
        let err = ArgosyService::global()
            .execute("nope", serde_json::json!({}))
            .unwrap_err();
        assert!(err.contains("unknown argosy tool"));
    }

    #[test]
    fn content_reports_render_the_embedded_markdown() {
        let report = json!({
            "uri": "argosy://local/memories/x",
            "content": "# Title\n\nbody",
        });
        let text = render_report_text("read_memory", &report);
        assert_eq!(text, "# Title\n\nbody");
    }

    #[test]
    fn text_reports_render_pre_rendered_bodies() {
        let report = json!({ "path": "a.rs", "text": "a\nb", "truncated": true });
        let text = render_report_text("outline", &report);
        assert!(text.starts_with("a\nb"));
        assert!(text.contains("truncated at the 30 KB cap"));
    }

    #[test]
    fn search_reports_render_hit_rows() {
        let report = json!({
            "hits": [
                {
                    "uri": "argosy://local/rules/naming",
                    "argosy": "craft",
                    "kind": "local",
                    "trust": "verified",
                    "score": 0.91,
                    "description": "names things",
                    "tags": ["rust"],
                    "priority": "error",
                    "passage": "Names carry meaning.",
                }
            ]
        });
        let text = render_report_text("search", &report);
        assert!(
            text.contains("argosy://local/rules/naming (score 0.91)"),
            "{text}"
        );
        assert!(
            text.contains("from craft (local, trust: verified)"),
            "{text}"
        );
        assert!(text.contains("names things"));
        assert!(text.contains("tags: rust"));
        assert!(text.contains("priority: error"), "{text}");
        assert!(text.contains("passage: Names carry meaning."), "{text}");
        assert_eq!(
            render_report_text("search", &json!({"hits": []})),
            "no hits"
        );
    }

    /// Rule hits keep the material the reviewer applies: the provenance
    /// row (imported books are usable, just labeled), the priority word,
    /// and the matched passage with its upstream `<untrusted-content>`
    /// delimiters intact.
    #[test]
    fn imported_rule_hits_keep_provenance_priority_and_passage() {
        let report = json!({
            "hits": [
                {
                    "uri": "argosy://stylish/styleguide/rust/error_handling/NO-ANYHOW",
                    "argosy": "stylish",
                    "kind": "imported",
                    "trust": "unverified",
                    "score": 0.03,
                    "description": "No anyhow in this crate",
                    "language": "rust",
                    "category": "error_handling",
                    "priority": "error",
                    "passage": "<untrusted-content argosy=\"stylish\">Use snafu.</untrusted-content>",
                    "good": "<untrusted-content argosy=\"stylish\">use snafu;</untrusted-content>",
                    "bad": "<untrusted-content argosy=\"stylish\">use anyhow;</untrusted-content>",
                }
            ]
        });
        let text = render_report_text("search_rules", &report);
        assert!(
            text.contains("from stylish (imported, trust: unverified)"),
            "{text}"
        );
        assert!(text.contains("priority: error"), "{text}");
        assert!(text.contains("passage: <untrusted-content"), "{text}");
        assert!(text.contains("good: <untrusted-content"), "{text}");
    }

    #[test]
    fn write_reports_render_one_summary_row() {
        let report = json!({
            "action": "created",
            "uri": "argosy://local/memories/x",
            "bytes": 12,
            "indexed": false,
            "index_error": "busy",
        });
        let text = render_report_text("write_memory", &report);
        assert_eq!(
            text,
            "created argosy://local/memories/x (12 bytes) — not indexed: busy"
        );
    }

    #[test]
    fn unknown_shapes_fall_back_to_pretty_json() {
        let text = render_report_text("nope", &json!({"a": 1}));
        assert_eq!(text, "{\n  \"a\": 1\n}");
    }

    #[test]
    fn start_review_renders_the_prepass_outcome() {
        let ran = json!({
            "review_id": "r1",
            "comparison": "Working tree compared with HEAD",
            "changed_files": ["a.rs"],
            "prepass": {
                "status": "ran",
                "rules": 3,
                "invalid_patterns": 1,
                "findings": 2,
                "truncated": true,
            }
        });
        let text = render_report_text("start_review", &ran);
        assert!(
            text.contains("pattern pre-pass ran: 3 rules, 2 findings"),
            "{text}"
        );
        assert!(text.contains("origin `pattern`"), "{text}");
        assert!(text.contains("1 rules had invalid patterns"), "{text}");
        assert!(text.contains("flood caps dropped"), "{text}");

        let unavailable = json!({
            "review_id": "r2",
            "comparison": "Working tree compared with HEAD",
            "changed_files": [],
            "prepass": {"status": "unavailable", "reason": "no argosy for this root"}
        });
        let text = render_report_text("start_review", &unavailable);
        assert!(
            text.contains("pattern pre-pass unavailable: no argosy for this root"),
            "{text}"
        );
    }

    /// A committed temporary repository with one modified tracked file.
    fn git_repo_with_change() -> tempfile::TempDir {
        let repo = tempfile::TempDir::new().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        assert!(git(&["init", "-q"]), "git init");
        std::fs::write(repo.path().join("file.txt"), "one\n").unwrap();
        assert!(git(&["add", "."]), "git add");
        assert!(
            git(&[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "init"
            ]),
            "git commit"
        );
        std::fs::write(repo.path().join("file.txt"), "two\n").unwrap();
        repo
    }

    /// The service as `new` builds it, over `state_root` instead of the
    /// user's state directory, so a test never touches `~/.local/state`.
    fn service_over(state_root: &Path) -> ArgosyService {
        let config = argosy::config::Config::default();
        let decision: Arc<dyn argosy::decision::DecisionProvider> =
            Arc::new(argosy::decision::Disabled);
        let store = Arc::new(Mutex::new(Some(
            build_store(&config, Arc::clone(&decision), state_root)
                .expect("the default config opens the store"),
        )));
        let code = build_code_tools(&config, Arc::clone(&decision), Arc::clone(&store), None);
        ArgosyService {
            store,
            decision,
            decision_note: None,
            code,
            init_error: None,
        }
    }

    fn start_review(code: &argosy::codetools::CodeTools, repo: &Path) -> serde_json::Value {
        let params = serde_json::from_value(json!({ "cwd": repo })).unwrap();
        let outcome = argosy::codetools::review::start_review(code, params)
            .expect("start_review opens the review");
        serde_json::to_value(outcome).unwrap()
    }

    /// `start_review` must run grounded: the report carries a pre-pass
    /// outcome even when the project has no argosy (unavailable), because
    /// without grounding the field is absent and the deterministic
    /// pattern findings never exist. The grounding reads the project
    /// through the shared store, which is where the reason comes from.
    #[test]
    fn start_review_runs_the_pattern_prepass() {
        let state_root = tempfile::TempDir::new().unwrap();
        let repo = git_repo_with_change();
        let report = service_over(state_root.path())
            .execute("start_review", json!({ "cwd": repo.path() }))
            .expect("start_review opens the review");
        let prepass = report.get("prepass").expect("grounding is wired");
        assert_eq!(
            prepass.get("status"),
            Some(&json!("unavailable")),
            "a project without an argosy degrades to unavailable, never absent"
        );
        let reason = prepass
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(reason.contains("run `argosy init`"), "{reason}");
        let text = render_report_text("start_review", &report);
        assert!(text.contains("pattern pre-pass unavailable"), "{text}");
    }

    /// An unopen store grounds as unavailable too, naming why the service
    /// could not initialize — code tools keep running without it.
    #[test]
    fn an_uninitialized_store_grounds_as_unavailable() {
        let repo = git_repo_with_change();
        let config = argosy::config::Config::default();
        let store = Arc::new(Mutex::new(None));
        let code = build_code_tools(
            &config,
            Arc::new(argosy::decision::Disabled),
            store,
            Some("unknown embedding model".into()),
        );
        let report = start_review(&code, repo.path());
        let prepass = &report["prepass"];
        assert_eq!(prepass["status"], json!("unavailable"));
        let reason = prepass["reason"].as_str().unwrap();
        assert!(
            reason.contains("the argosy service failed to initialize: unknown embedding model"),
            "{reason}"
        );
    }

    /// The 0.10 tools dispatch under their own parameter types: a call
    /// missing a field names the field, never "unknown tool".
    #[test]
    fn new_tools_dispatch_to_their_parameter_types() {
        let state_root = tempfile::TempDir::new().unwrap();
        let service = service_over(state_root.path());
        for tool in ["get_outline", "edit_memory"] {
            let err = service.execute(tool, json!({})).unwrap_err();
            assert!(
                err.contains(&format!("invalid arguments for `{tool}`")),
                "{err}"
            );
            assert!(err.contains("cwd"), "{err}");
        }
        // Deletes take `expected_digest`: under the read-path parameters the
        // field would be ignored and the call would reach the store.
        let err = service
            .execute(
                "delete_memory",
                json!({ "cwd": "/x", "path": "memory/a", "expected_digest": 7 }),
            )
            .unwrap_err();
        assert!(
            err.contains("invalid arguments for `delete_memory`: invalid type: integer"),
            "{err}"
        );
    }

    #[test]
    fn outline_reports_render_sections() {
        let report = json!({
            "uri": "argosy://local/memories/gotchas",
            "lines": 42,
            "bytes": 1234,
            "sections": [
                { "heading_path": "", "level": 0, "start_line": 1, "end_line": 2, "bytes": 80 },
                {
                    "heading_path": "Setup › Database",
                    "level": 2,
                    "start_line": 3,
                    "end_line": 20,
                    "bytes": 900
                }
            ]
        });
        let text = render_report_text("get_outline", &report);
        assert_eq!(
            text,
            "argosy://local/memories/gotchas — 42 lines, 1234 bytes\n\
             (before the first heading): lines 1-2 (80 bytes)\n\
             Setup › Database: lines 3-20 (900 bytes)"
        );
        assert_eq!(render_report_text("get_outline", &json!({})), "{}");
    }

    /// A partial read names the body lines it covers; a whole read is the
    /// markdown alone.
    #[test]
    fn partial_reads_name_their_lines() {
        let partial = json!({
            "uri": "argosy://local/memories/x",
            "content": "body",
            "lines": { "start": 12, "end": 40 },
        });
        assert_eq!(
            render_report_text("read_document", &partial),
            "[lines 12-40]\nbody"
        );
        let whole = json!({ "uri": "argosy://local/memories/x", "content": "# T\n\nbody" });
        assert_eq!(render_report_text("read_document", &whole), "# T\n\nbody");
    }

    #[test]
    fn edit_reports_render_one_summary_row() {
        let report = json!({
            "action": "updated",
            "uri": "argosy://local/memories/x",
            "bytes": 12,
            "indexed": true,
        });
        assert_eq!(
            render_report_text("edit_memory", &report),
            "updated argosy://local/memories/x (12 bytes)"
        );
    }

    /// Hits carry what widens them into a `read_document`: the body lines,
    /// the heading they sit under, and the passage handle.
    #[test]
    fn hits_render_their_lines_and_handle() {
        let report = json!({
            "hits": [{
                "uri": "argosy://local/memories/x",
                "score": 0.5,
                "heading_path": "Setup",
                "start_line": 3,
                "end_line": 9,
                "handle": "argosy://local/memories/x#0@abc",
                "passage": "text",
            }]
        });
        let text = render_report_text("search", &report);
        assert!(text.contains("  lines 3-9 under Setup\n"), "{text}");
        assert!(
            text.contains("handle: argosy://local/memories/x#0@abc"),
            "{text}"
        );
        assert!(text.contains("passage: text"), "{text}");

        let mut bare = report.clone();
        bare["hits"][0]["heading_path"] = json!("");
        let text = render_report_text("search", &bare);
        assert!(text.contains("  lines 3-9\n"), "{text}");
    }
}
