//! rmcp `ServerHandler` exposing local_* tools. Plan task T9.
//!
//! Tools: `local_ask`, `local_summarize`, `local_explore`, `local_review`, one tool per user
//! manifest, and the vault's read-only tools under their own names. With
//! `features.local_agents` off only `local_ask` and `local_summarize` are offered.
//!
//! Privacy routing (ADR-019): with `features.privacy_routing` on (in any config layer) and a
//! [`PrivacyGuard`] set, no tool hands local-only content back to Claude verbatim. An answer carrying fingerprinted
//! content becomes [`withheld`]; `local_summarize` of local-only input (its label matched on
//! the canonical path) returns the notice and, only when `privacy.allow_summaries` is on, the
//! summary; so does a local agent run that read a local-only file or vault note, quoted or
//! not; vault notes matching a `vault:` or `tag:` label are withheld, and search hits on them
//! list only the path; `local_ask` is not grounded on them unless summaries are allowed.

use crate::browse::{self, Browser};
use crate::browse_files::{Uploads, session_temp};
use crate::draft_pr::DraftPr;
use crate::manifest::{Manifest, load_all};
use crate::vault::{READ_TOOLS, Vault, note_tags, parse_hits};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use turbid_agents::{AgentSpec, ExternalTool, PrivacyGuard};
use turbid_core::client::RpcFailure;
use turbid_core::config::{Layer, Resolved};
use turbid_core::incident::{IncidentKind, IncidentLog, Versions, redact};
use turbid_core::protocol::{InferRequest, InferResponse, Inference, RpcErrorCode};
use turbid_core::types::{Priority, RequestClass};

/// Steps an agent gets when `agents.<name>.max_steps` is not configured.
pub const DEFAULT_MAX_STEPS: u32 = 12;

/// Most tokens a single local call may produce.
const MAX_TOKENS: u32 = 4096;

/// Vault hits prepended to a `local_ask` prompt.
const GROUNDING_HITS: u32 = 5;

/// Sent to Claude as the server's `instructions`.
pub const INSTRUCTIONS: &str = "Turbid runs these tools on a local model on this machine, \
outside your context window: local_ask answers a self-contained question, local_summarize \
condenses a file or text, local_explore investigates the codebase with read-only tools and \
cites path:line, and local_review gives a first-pass review of a diff or files; vault_* tools, \
when present, read the user's knowledge vault. They are cheaper than doing the work yourself \
for broad searches, reading many files and first-pass reviews, so delegate those and verify \
the cited lines that matter; if a tool says the local model is paused or unavailable, do that \
step yourself.";

const SUMMARIZE_SYSTEM: &str = "Summarize the given text faithfully and concisely. Keep \
names, numbers and path:line references exact, and do not invent details that are not in the \
text.";

const GROUNDED_SYSTEM: &str = "Answer the question. Notes from the user's knowledge vault \
are given before it; when you use one, cite it as path:line, and say so when the notes do not \
answer the question.";

/// Turbid's MCP server.
pub struct TurbidMcp {
    inference: Arc<dyn Inference>,
    resolved: Resolved,
    vault: Option<Arc<Vault>>,
    root: PathBuf,
    session: Option<String>,
    manifests: Vec<Manifest>,
    incidents: Incidents,
    /// Whether tools that read files under `root` may run.
    file_tools: bool,
    /// Used only while `features.privacy_routing` is on.
    privacy: Option<Arc<PrivacyGuard>>,
    /// Used only while `features.navigate` is on.
    browser: Option<Arc<dyn Browser>>,
    /// This server's name to the browser: its own current tab and page differences.
    client: String,
    /// Where `browse` saves files, which it may also send.
    saved_files: Option<std::path::PathBuf>,
    /// Set in an auto mode run, the only place `open_draft_pr`, `merge_pr` and `create_issue`
    /// exist.
    draft_pr: Option<Arc<DraftPr>>,
}

/// What Claude gets instead of an answer that used local-only content.
pub fn withheld(sources: &[String]) -> String {
    format!(
        "this answer used local-only files ({}) and stays on this machine; ask the user to read it locally",
        sources.join(", ")
    )
}

/// Fills `repo_dir` on every request that has none.
struct RepoScoped {
    inner: Arc<dyn Inference>,
    repo_dir: String,
}

#[async_trait::async_trait]
impl Inference for RepoScoped {
    async fn infer(&self, mut req: InferRequest) -> anyhow::Result<InferResponse> {
        if req.repo_dir.is_none() {
            req.repo_dir = Some(self.repo_dir.clone());
        }
        self.inner.infer(req).await
    }

    async fn context_limit(&self, backend: &str, repo_dir: Option<String>) -> Option<u32> {
        let repo_dir = repo_dir.or_else(|| Some(self.repo_dir.clone()));
        self.inner.context_limit(backend, repo_dir).await
    }
}

impl TurbidMcp {
    /// `root` is the repo the agents are sandboxed to; `vault` is used only while
    /// `features.vault` is on.
    pub fn new(
        inference: Arc<dyn Inference>,
        resolved: Resolved,
        vault: Option<Arc<Vault>>,
        root: PathBuf,
        session: Option<String>,
    ) -> Self {
        Self {
            inference,
            resolved,
            vault,
            root,
            session,
            manifests: Vec::new(),
            incidents: Incidents(None),
            file_tools: true,
            privacy: None,
            browser: None,
            client: format!(
                "mcp-{}-{}",
                std::process::id(),
                std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos())
            ),
            saved_files: None,
            draft_pr: None,
        }
    }

    /// Offer `browse` through `browser` while `features.navigate` is on.
    pub fn with_browser(mut self, browser: Arc<dyn Browser>) -> Self {
        self.browser = Some(browser);
        self
    }

    pub fn with_saved_files(mut self, dir: std::path::PathBuf) -> Self {
        self.saved_files = Some(dir);
        self
    }

    fn browser(&self) -> Option<&Arc<dyn Browser>> {
        if self.resolved.config.features.navigate {
            self.browser.as_ref()
        } else {
            None
        }
    }

    async fn browse(&self, args: &Map<String, Value>) -> anyhow::Result<Vec<ContentBlock>> {
        let Some(browser) = self.browser() else {
            anyhow::bail!(
                "browse is off; the user can turn it on with `turbid feature navigate on`"
            );
        };
        let mut req = browse::request(&self.client, args)?;
        browse::check_outgoing(self.privacy(), &req.steps.join("\n"))?;
        // A step that does not parse is the daemon's to report.
        if let Ok(steps) = turbid_core::navigate::parse_steps(&req.steps) {
            let mut also = session_temp(&std::env::temp_dir());
            also.extend(self.saved_files.clone());
            req.files = Uploads {
                root: &self.root,
                also,
                local_only: &self.resolved.config.privacy.local_only,
                guard: self.privacy().map(|g| &**g),
            }
            .check(&steps)?;
        }
        let reply = browser.browse(req).await?;
        let mut out = vec![ContentBlock::text(self.screen(reply.text)?)];
        out.extend(
            reply
                .images
                .into_iter()
                .map(|data| ContentBlock::image(data, "image/jpeg")),
        );
        Ok(out)
    }

    /// Offer `open_draft_pr`, `merge_pr` and `create_issue` for this auto mode run.
    pub fn with_draft_pr(mut self, run: Option<DraftPr>) -> Self {
        self.draft_pr = run.map(Arc::new);
        self
    }

    /// Fingerprint local-only content the tools read and keep it from Claude, while
    /// `features.privacy_routing` is on.
    pub fn with_privacy(mut self, guard: Option<Arc<PrivacyGuard>>) -> Self {
        self.privacy = guard;
        self
    }

    fn privacy(&self) -> Option<&Arc<PrivacyGuard>> {
        if self.resolved.privacy_checked() {
            self.privacy.as_ref()
        } else {
            None
        }
    }

    /// The text Claude may see for a tool's successful output: `text` itself, or the
    /// [`withheld`] notice when it carries fingerprinted local-only content.
    fn screen(&self, text: String) -> anyhow::Result<String> {
        let Some(guard) = self.privacy() else {
            return Ok(text);
        };
        let found = guard.store().contains(&text).map_err(|e| {
            anyhow::anyhow!(
                "could not check this answer for local-only content ({e:#}); it stays on this machine; check the turbid data directory or turn privacy_routing off"
            )
        })?;
        Ok(match found {
            Some(source) => withheld(&[source]),
            None => text,
        })
    }

    /// Tag every request to the daemon (agent steps included) with `dir`, so the daemon
    /// resolves backend names with this repo's config.
    pub fn with_repo_dir(mut self, dir: &Path) -> Self {
        self.inference = Arc::new(RepoScoped {
            inner: self.inference,
            repo_dir: dir.display().to_string(),
        });
        self
    }

    /// Refuse every tool that reads files (the sandbox root is the home directory or `/`).
    pub fn without_file_tools(mut self) -> Self {
        self.file_tools = false;
        self
    }

    fn check_file_tools(&self) -> anyhow::Result<()> {
        if self.file_tools {
            return Ok(());
        }
        anyhow::bail!(
            "turbid's file tools are off because Claude Code was started in {} (your home directory or /), not in a project; start Claude Code inside a project to use them",
            self.root.display()
        )
    }

    /// Offer these user tool manifests as tools.
    pub fn with_manifests(mut self, manifests: Vec<Manifest>) -> Self {
        self.manifests = manifests;
        self
    }

    /// Record failed vault calls as `vault_error` incidents in this log.
    pub fn with_incidents(mut self, log: IncidentLog) -> Self {
        self.incidents = Incidents(Some(Arc::new(log)));
        self
    }

    fn agents_on(&self) -> bool {
        self.resolved.config.features.local_agents
    }

    fn vault(&self) -> Option<&Arc<Vault>> {
        if self.resolved.config.features.vault {
            self.vault.as_ref()
        } else {
            None
        }
    }

    async fn tools(&self) -> Vec<Tool> {
        let mut tools = vec![ask_tool(), summarize_tool()];
        if self.browser().is_some() {
            tools.push(browse::tool());
        }
        if self.draft_pr.is_some() {
            tools.push(draft_pr_tool());
            if self.resolved.config.auto.merge {
                tools.push(merge_tool());
            }
            tools.push(issue_tool());
        }
        if !self.agents_on() {
            return tools;
        }
        tools.push(explore_tool());
        tools.push(review_tool());
        // Offered only when it can run: a call that must fail costs a turn.
        if self.browser().is_some() && self.browse_backend().is_ok() {
            tools.push(browse::local_tool());
        }
        for m in &self.manifests {
            tools.push(
                Tool::new(m.name.clone(), m.description.clone(), m.input_schema())
                    .annotate(read_only()),
            );
        }
        if let Some(vault) = self.vault() {
            tools.extend(vault.tools().await);
        }
        tools
    }

    /// `backend`'s prompt limit in tokens: the one the daemon enforces (its configured
    /// `context` and the context its server serves), else the configured `context`.
    async fn context_limit(&self, backend: &str) -> Option<u32> {
        let configured = self
            .resolved
            .config
            .backends
            .get(backend)
            .and_then(|b| b.context);
        match self.inference.context_limit(backend, None).await {
            Some(live) => Some(configured.map_or(live, |c| c.min(live))),
            None => configured,
        }
    }

    /// Characters of input that fit `backend`'s prompt limit.
    async fn budget(&self, backend: &str) -> usize {
        turbid_core::budget::budget_chars(self.context_limit(backend).await)
    }

    /// Where `backend` runs when it is off this machine (see `BackendConfig::leaves_machine`).
    fn remote_reason(&self, backend: &str) -> Option<&'static str> {
        self.resolved
            .config
            .backends
            .get(backend)
            .and_then(|b| b.leaves_machine())
    }

    /// `explicit`, else `agents.<key>.backend`, else the first enabled backend.
    fn backend_for(&self, key: &str, explicit: Option<&str>) -> anyhow::Result<String> {
        if let Some(b) = explicit {
            return Ok(b.to_owned());
        }
        let config = &self.resolved.config;
        if let Some(agent) = config.agents.get(key) {
            return Ok(agent.backend.clone());
        }
        config
            .backends
            .iter()
            .find(|(_, b)| b.enabled)
            .map(|(name, _)| name.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no local backend is enabled; add one with `turbid init` or enable one in the config"
                )
            })
    }

    /// One non-agent call; returns the reply text.
    async fn complete(
        &self,
        backend: String,
        origin: &str,
        system: Option<&str>,
        content: String,
    ) -> anyhow::Result<String> {
        let mut body = json!({
            "messages": [{"role": "user", "content": content}],
            "max_tokens": MAX_TOKENS,
        });
        if let Some(system) = system {
            body["system"] = json!(system);
        }
        let resp = self
            .inference
            .infer(InferRequest {
                backend,
                priority: Priority::Interactive,
                class: RequestClass::Mcp,
                session: self.session.clone(),
                origin: Some(origin.to_owned()),
                repo_dir: None,
                body,
            })
            .await?;
        let text = resp.body["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            anyhow::bail!("the local model returned no text; retry or do this step yourself");
        }
        if resp.truncated {
            return Ok(format!("{text}\n\n{}", turbid_core::budget::TRUNCATED_NOTE));
        }
        Ok(text)
    }

    /// Run the agent loop and append `— local:<backend>, <steps> steps, <ms> ms`, with
    /// `, <n> repaired` after the steps when tool calls were recovered from the model's text.
    async fn agent(
        &self,
        name: &str,
        system: &str,
        default_tools: Vec<String>,
        explicit_backend: Option<&str>,
        task: String,
    ) -> anyhow::Result<String> {
        self.check_file_tools()?;
        let config = &self.resolved.config;
        let backend = self.backend_for(name, explicit_backend)?;
        let agent_cfg = config.agents.get(name);
        let vault = self.vault();
        let tools = match agent_cfg {
            Some(a) => a.tools.clone(),
            None => {
                let mut t = default_tools;
                if vault.is_some() && !t.iter().any(|n| n == "vault_search") {
                    t.push("vault_search".to_owned());
                }
                t
            }
        };
        let spec = AgentSpec {
            name: name.to_owned(),
            backend: backend.clone(),
            system: system.to_owned(),
            tools,
            max_steps: agent_cfg.map_or(DEFAULT_MAX_STEPS, |a| a.max_steps),
            root: self.root.clone(),
            max_bad_tool_calls: config.escalation.max_bad_tool_calls,
            session: self.session.clone(),
            privacy: self.privacy().cloned(),
            remote_backend: self.remote_reason(&backend).map(str::to_owned),
            context: self.context_limit(&backend).await,
        };
        let vault_local_only: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let external: Vec<Arc<dyn ExternalTool>> = match vault {
            Some(v) => vec![Arc::new(VaultSearch {
                vault: v.clone(),
                incidents: self.incidents.clone(),
                privacy: self.privacy().cloned(),
                local_only: vault_local_only.clone(),
                remote: self.remote_reason(&backend).map(str::to_owned),
            })],
            None => Vec::new(),
        };
        let started = Instant::now();
        let outcome = turbid_agents::run(self.inference.as_ref(), &spec, &task, &external).await?;
        // An answer made from local-only content stays here, quoted or not, unless
        // privacy.allow_summaries lets summaries of it through.
        if self.privacy().is_some() && !config.privacy.allow_summaries {
            let mut sources = outcome.local_only.clone();
            sources.extend(
                vault_local_only
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .cloned(),
            );
            if !sources.is_empty() {
                sources.dedup();
                return Ok(withheld(&sources));
            }
        }
        let repaired = if outcome.repaired > 0 {
            format!(", {} repaired", outcome.repaired)
        } else {
            String::new()
        };
        Ok(format!(
            "{}\n\n— local:{backend}, {} steps{repaired}, {} ms",
            outcome.text,
            outcome.steps,
            started.elapsed().as_millis()
        ))
    }

    async fn local_ask(&self, args: &Map<String, Value>) -> anyhow::Result<String> {
        let prompt = required_str(args, "local_ask", "prompt")?;
        let backend = self.backend_for("ask", optional_str(args, "backend").as_deref())?;
        let hits = match self.vault() {
            Some(v) => match v.search(&prompt, GROUNDING_HITS).await {
                Ok(hits) => hits,
                Err(e) => {
                    self.incidents
                        .vault_failed("vault_search", &e, &json!({"query": prompt}));
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        let mut hits = hits;
        if let Some(guard) = self.privacy()
            && let Some(vault) = self.vault()
        {
            // A local-only hit, or one that could not be checked, does not ground the answer
            // (the answer goes back to Claude) unless privacy.allow_summaries lets it.
            let mut kept = Vec::with_capacity(hits.len());
            for hit in hits {
                let local = match note_privacy(vault, guard, &hit.path).await {
                    Ok(local) => local,
                    Err(e) => {
                        tracing::warn!(error = %e, "could not check a vault hit for local-only content; treating it as local-only");
                        true
                    }
                };
                let allowed = self.resolved.config.privacy.allow_summaries
                    && self.remote_reason(&backend).is_none();
                if !local || allowed {
                    kept.push(hit);
                }
            }
            hits = kept;
        }
        if hits.is_empty() {
            return self.complete(backend, "local_ask", None, prompt).await;
        }
        let notes = hits
            .iter()
            .map(|h| format!("- {}:{}: {}", h.path, h.line, h.snippet))
            .collect::<Vec<_>>()
            .join("\n");
        let content = format!(
            "Notes from the knowledge vault (cite as path:line):\n{notes}\n\nQuestion:\n{prompt}"
        );
        self.complete(backend, "local_ask", Some(GROUNDED_SYSTEM), content)
            .await
    }

    /// `path` relative to the canonical repo root, `..` and symlinks resolved. When the
    /// sandbox cannot resolve it (the read will fail too), its lexical form is used.
    fn canonical_rel(&self, path: &str) -> std::path::PathBuf {
        if let Ok(rel) = turbid_agents::tools::Sandbox::new(&self.root)
            .map_err(|e| e.to_string())
            .and_then(|s| s.relative(path).map_err(|e| e.to_string()))
        {
            return rel;
        }
        let given = Path::new(path);
        let joined = if given.is_absolute() {
            given.to_path_buf()
        } else {
            self.root.join(given)
        };
        let mut lexical = std::path::PathBuf::new();
        for c in joined.components() {
            match c {
                std::path::Component::ParentDir => {
                    lexical.pop();
                }
                std::path::Component::CurDir => {}
                other => lexical.push(other),
            }
        }
        lexical
            .strip_prefix(&self.root)
            .map_or(lexical.clone(), Path::to_path_buf)
    }

    async fn local_summarize(&self, args: &Map<String, Value>) -> anyhow::Result<String> {
        let text = optional_str(args, "text");
        let path = optional_str(args, "path");
        if text.is_none() && path.is_none() {
            anyhow::bail!("local_summarize needs a \"text\" or a \"path\" argument; pass one");
        }
        // Local-only sources this summary would be made from.
        let mut private = Vec::new();
        if let Some(guard) = self.privacy() {
            if let Some(path) = &path {
                // Labels match the canonical path the sandbox reads, not the caller's
                // spelling of it (`src/../secrets/x`, an absolute path, a symlink).
                let rel = self.canonical_rel(path);
                if guard.is_local_only(&rel) {
                    private.push(turbid_core::platform::slashed(&rel));
                }
            }
            if let Some(text) = &text
                && let Some(source) = guard.store().contains(text)?
            {
                private.push(source);
            }
        }
        let backend = self.backend_for("summarize", None)?;
        // A model off this machine never gets local-only content, summaries allowed or not.
        let allow =
            self.resolved.config.privacy.allow_summaries && self.remote_reason(&backend).is_none();
        if !private.is_empty() && !allow {
            return Ok(withheld(&private));
        }
        let mut content = String::new();
        if let Some(focus) = optional_str(args, "focus") {
            content.push_str(&format!("Focus on: {focus}\n\n"));
        }
        let budget = self.budget(&backend).await;
        if let Some(path) = path {
            self.check_file_tools()?;
            let sandbox = turbid_agents::tools::Sandbox::new(&self.root)?
                .with_privacy(self.privacy().cloned())
                .with_remote_backend(self.remote_reason(&backend));
            let room = budget
                .saturating_sub(content.len() + path.len() + 8)
                .max(1024);
            let p = path.clone();
            let read = tokio::task::spawn_blocking(move || sandbox.read_whole(&p, room))
                .await?
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            content.push_str(&format!("File {path}:\n{read}\n"));
        }
        if let Some(text) = text {
            let room = budget.saturating_sub(content.len()).max(1024);
            content.push_str(&turbid_core::budget::head_and_tail(&text, room).0);
        }
        let summary = self
            .complete(backend, "local_summarize", Some(SUMMARIZE_SYSTEM), content)
            .await?;
        if private.is_empty() {
            return Ok(summary);
        }
        // allow_summaries is on: the notice, then the summary (still screened as a whole).
        Ok(format!("{}\n\n{summary}", withheld(&private)))
    }

    async fn local_explore(&self, args: &Map<String, Value>) -> anyhow::Result<String> {
        let question = required_str(args, "local_explore", "question")?;
        let (system, tools) = builtin("explore")?;
        self.agent("explore", system, tools, None, question).await
    }

    async fn local_review(&self, args: &Map<String, Value>) -> anyhow::Result<String> {
        let diff = optional_str(args, "diff");
        let paths: Vec<String> = match args.get("paths") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        if diff.is_none() && paths.is_empty() {
            anyhow::bail!("local_review needs a \"diff\" or \"paths\" argument; pass one");
        }
        let mut task = String::from("Review the following change.\n");
        if let Some(diff) = diff {
            let budget = self.budget(&self.backend_for("review", None)?).await;
            if diff.len() > budget {
                let mut end = budget;
                while !diff.is_char_boundary(end) {
                    end -= 1;
                }
                task.push_str(&format!(
                    "\nDiff:\n```diff\n{}\n```\n(The diff was cut at {} KB to fit the local model's context; review what is here.)\n",
                    &diff[..end],
                    budget / 1024
                ));
            } else {
                task.push_str(&format!("\nDiff:\n```diff\n{diff}\n```\n"));
            }
        }
        if !paths.is_empty() {
            task.push_str(&format!(
                "\nFiles to review (read them with the read tool): {}\n",
                paths.join(", ")
            ));
        }
        if let Some(checklist) = optional_str(args, "checklist") {
            task.push_str(&format!("\nAlso check: {checklist}\n"));
        }
        let (system, tools) = builtin("review")?;
        self.agent("review", system, tools, None, task).await
    }

    async fn manifest_tool(
        &self,
        m: &Manifest,
        args: &Map<String, Value>,
    ) -> anyhow::Result<String> {
        let prompt = m.render(args)?;
        if m.agent {
            let (system, defaults) = builtin("explore")?;
            let system = m.system.as_deref().unwrap_or(system);
            let tools = if m.tools.is_empty() {
                defaults
            } else {
                m.tools.clone()
            };
            self.agent(&m.name, system, tools, m.backend.as_deref(), prompt)
                .await
        } else {
            let backend = self.backend_for(&m.name, m.backend.as_deref())?;
            self.complete(backend, &m.name, m.system.as_deref(), prompt)
                .await
        }
    }

    /// The backend `local_browse` runs on, and where that is when off this machine. An error
    /// when there is none or the pages may not be sent to it.
    fn browse_backend(&self) -> anyhow::Result<(String, Option<&'static str>)> {
        let backend = self.backend_for("browse", None)?;
        let remote = self.remote_reason(&backend);
        if let Some(reason) = remote
            && !self.resolved.config.navigate.allow_remote_backend
        {
            anyhow::bail!(
                "local_browse would send the pages it reads to {reason} ({backend}); use browse, or the user can allow it with navigate.allow_remote_backend"
            );
        }
        Ok((backend, remote))
    }

    /// A local model does `task` in the browser; only its answer comes back.
    async fn local_browse(&self, args: &Map<String, Value>) -> anyhow::Result<String> {
        let task = required_str(args, "local_browse", "task")?;
        let Some(browser) = self.browser() else {
            anyhow::bail!(
                "local_browse is off; the user can turn it on with `turbid feature navigate on`"
            );
        };
        browse::check_outgoing(self.privacy(), &task)?;
        let config = &self.resolved.config;
        let (backend, remote) = self.browse_backend()?;
        let agent_cfg = config.agents.get("browse");
        let spec = AgentSpec {
            name: "browse".to_owned(),
            backend: backend.clone(),
            system: browse::LOCAL_SYSTEM.to_owned(),
            // No file tools: nothing on this machine can end up on a website.
            tools: vec!["browse".to_owned()],
            max_steps: agent_cfg.map_or(DEFAULT_MAX_STEPS, |a| a.max_steps),
            root: self.root.clone(),
            max_bad_tool_calls: config.escalation.max_bad_tool_calls,
            session: self.session.clone(),
            privacy: self.privacy().cloned(),
            remote_backend: remote.map(str::to_owned),
            context: self.context_limit(&backend).await,
        };
        let pages: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let started = Instant::now();
        let tool: Arc<dyn ExternalTool> = Arc::new(browse::LocalBrowse {
            browser: browser.clone(),
            // A tab of its own, away from the caller's.
            client: format!("{}-local-{}", self.client, stamp()),
            privacy: self.privacy().cloned(),
            pages: pages.clone(),
        });
        let outcome = turbid_agents::run(self.inference.as_ref(), &spec, &task, &[tool]).await?;
        let pages = pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .join(" ");
        Ok(format!(
            "{}\n\npages: {}\n— local:{backend}, {} steps, {} ms",
            outcome.text,
            if pages.is_empty() { "none" } else { &pages },
            outcome.steps,
            started.elapsed().as_millis()
        ))
    }

    async fn vault_tool(&self, name: &str, args: Map<String, Value>) -> anyhow::Result<String> {
        let Some(vault) = self.vault() else {
            anyhow::bail!("the vault is off; turn on features.vault to use {name}");
        };
        let args = Value::Object(args);
        let out = match vault.call(name, args.clone()).await {
            Ok(out) => out,
            Err(e) => {
                self.incidents.vault_failed(name, &e, &args);
                return Err(e);
            }
        };
        let Some(guard) = self.privacy() else {
            return Ok(out);
        };
        match name {
            "vault_get_note" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
                if guard.record_vault_note(path, &note_tags(&out), &out)? {
                    return Ok(withheld(&[format!("vault:{path}")]));
                }
                Ok(out)
            }
            "vault_search" => {
                let hits = parse_hits(&out, u32::MAX);
                let mut private = Vec::with_capacity(hits.len());
                for hit in &hits {
                    // A note that cannot be checked is treated as local-only.
                    let local = note_privacy(vault, guard, &hit.path)
                        .await
                        .unwrap_or_else(|e| {
                            tracing::warn!(error = %e, "could not check a vault hit for local-only content");
                            true
                        });
                    private.push(local);
                }
                if !private.contains(&true) {
                    return Ok(out);
                }
                Ok(hits
                    .iter()
                    .zip(private)
                    .map(|(h, local)| {
                        if local {
                            format!("{}: local-only", h.path)
                        } else {
                            format!("{}:{}: {}", h.path, h.line, h.snippet)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            _ => Ok(out),
        }
    }

    /// What Claude may not read may not go to GitHub either.
    fn may_be_published(&self, texts: &[&String]) -> anyhow::Result<()> {
        for text in texts {
            anyhow::ensure!(
                self.screen((*text).clone())? == **text,
                "the text quotes a file that privacy.local_only keeps on this machine; rewrite it without that"
            );
        }
        Ok(())
    }

    async fn create_issue(
        &self,
        run: &DraftPr,
        args: &Map<String, Value>,
    ) -> anyhow::Result<String> {
        let title = required_str(args, "create_issue", "title")?;
        let body = required_str(args, "create_issue", "body")?;
        let labels: Vec<String> = match args.get("labels") {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| {
                anyhow::anyhow!("create_issue needs \"labels\" as a list of strings")
            })?,
        };
        let mut texts = vec![&title, &body];
        texts.extend(&labels);
        self.may_be_published(&texts)?;
        run.create_issue(&title, &body, &labels).await
    }

    async fn open_draft_pr(
        &self,
        run: &DraftPr,
        args: &Map<String, Value>,
    ) -> anyhow::Result<String> {
        let title = required_str(args, "open_draft_pr", "title")?;
        let body = required_str(args, "open_draft_pr", "body")?;
        self.may_be_published(&[&title, &body])?;
        let labels = &self.resolved.config.privacy.local_only;
        run.open(&title, &body, labels).await
    }

    async fn dispatch(&self, name: &str, args: Map<String, Value>) -> anyhow::Result<String> {
        match name {
            "local_ask" => return self.local_ask(&args).await,
            "local_summarize" => return self.local_summarize(&args).await,
            "open_draft_pr" => {
                if let Some(run) = &self.draft_pr {
                    return self.open_draft_pr(run, &args).await;
                }
            }
            "merge_pr" if self.resolved.config.auto.merge => {
                if let Some(run) = &self.draft_pr {
                    return run.merge(&self.resolved.config.privacy.local_only).await;
                }
            }
            "create_issue" => {
                if let Some(run) = &self.draft_pr {
                    return self.create_issue(run, &args).await;
                }
            }
            _ => {}
        }
        let known = matches!(name, "local_explore" | "local_review" | "local_browse")
            || self.manifests.iter().any(|m| m.name == name)
            || (READ_TOOLS.contains(&name) && self.vault().is_some());
        if !known {
            anyhow::bail!("unknown tool {name}; list the tools again to see what turbid offers");
        }
        if !self.agents_on() {
            anyhow::bail!(
                "{name} is off because features.local_agents is off; turn it on with `turbid feature local_agents on`"
            );
        }
        match name {
            "local_explore" => self.local_explore(&args).await,
            "local_review" => self.local_review(&args).await,
            "local_browse" => self.local_browse(&args).await,
            _ => {
                if let Some(m) = self.manifests.iter().find(|m| m.name == name) {
                    self.manifest_tool(m, &args).await
                } else {
                    self.vault_tool(name, args).await
                }
            }
        }
    }
}

impl ServerHandler for TurbidMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("turbid", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools().await))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = request.arguments.unwrap_or_default();
        if request.name == "browse" {
            let result = match self.browse(&args).await {
                Ok(content) => CallToolResult::success(content),
                Err(e) => CallToolResult::error(vec![ContentBlock::text(error_text(&e))]),
            };
            return Ok(result.into());
        }
        let output = match self.dispatch(request.name.as_ref(), args).await {
            Ok(text) => self.screen(text),
            Err(e) => Err(e),
        };
        let result = match output {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(error_text(&e))]),
        };
        Ok(result.into())
    }
}

/// The text Claude sees for a failed tool call. A paused GPU tells Claude to do the work.
pub fn error_text(e: &anyhow::Error) -> String {
    let paused = e
        .chain()
        .filter_map(|c| c.downcast_ref::<RpcFailure>())
        .find(|f| f.code == RpcErrorCode::Paused);
    match paused {
        Some(f) => format!(
            "local model is paused ({}); do this step yourself",
            f.message
        ),
        None => format!("{e:#}"),
    }
}

/// The manifests to offer: every `tools` entry of the config plus `<config_dir>/tools` when it
/// exists. Relative entries resolve against the repo file's directory when the repo layer set
/// `tools`, else against `config_dir`; a leading `~/` means `$HOME`.
pub fn manifests_for(resolved: &Resolved, config_dir: &Path) -> (Vec<Manifest>, Vec<String>) {
    let repo_dir = match resolved.provenance.get("tools") {
        Some(Layer::Repo) => resolved
            .repo_file
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf),
        _ => None,
    };
    let base = repo_dir.unwrap_or_else(|| config_dir.to_path_buf());
    let home = turbid_core::platform::home_dir();
    let mut paths = Vec::new();
    let user_dir = config_dir.join("tools");
    if user_dir.is_dir() {
        paths.push(user_dir);
    }
    for entry in &resolved.config.tools {
        let path = match (entry.strip_prefix("~/"), &home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => base.join(entry),
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    load_all(&paths)
}

/// A number no other call of this process gets, for naming browser clients.
fn stamp() -> u128 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos())
}

fn builtin(name: &str) -> anyhow::Result<(&'static str, Vec<String>)> {
    turbid_agents::builtin(name)
        .ok_or_else(|| anyhow::anyhow!("built-in agent {name} is missing; reinstall turbid"))
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn required_str(args: &Map<String, Value>, tool: &str, key: &str) -> anyhow::Result<String> {
    optional_str(args, key).ok_or_else(|| {
        anyhow::anyhow!("{tool} needs a non-empty string \"{key}\" argument; pass it and retry")
    })
}

fn read_only() -> ToolAnnotations {
    ToolAnnotations::new().read_only(true)
}

fn schema(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn ask_tool() -> Tool {
    Tool::new(
        "local_ask",
        "Ask a local model a self-contained question and get its answer. With the vault on, \
         the answer is grounded in cited vault notes.",
        schema(json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "The full question, with any context the model needs."},
                "backend": {"type": "string", "description": "Local backend name from the turbid config; defaults to the configured one."}
            },
            "required": ["prompt"]
        })),
    )
    .annotate(read_only())
}

fn summarize_tool() -> Tool {
    Tool::new(
        "local_summarize",
        "Summarize a text or a repository file on a local model.",
        schema(json!({
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "Text to summarize."},
                "path": {"type": "string", "description": "File to summarize, relative to the repository root."},
                "focus": {"type": "string", "description": "What the summary should concentrate on."}
            }
        })),
    )
    .annotate(read_only())
}

fn explore_tool() -> Tool {
    Tool::new(
        "local_explore",
        "Investigate a question about this codebase with a local agent that can read, grep, \
         glob and list files (read-only). Answers cite path:line.",
        schema(json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "What to find out about the codebase."}
            },
            "required": ["question"]
        })),
    )
    .annotate(read_only())
}

fn review_tool() -> Tool {
    Tool::new(
        "local_review",
        "First-pass review of a diff or files by a local agent: correctness, error handling, \
         security, tests and naming, as `severity path:line — issue — suggestion` findings.",
        schema(json!({
            "type": "object",
            "properties": {
                "diff": {"type": "string", "description": "Unified diff to review."},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Files to review, relative to the repository root."},
                "checklist": {"type": "string", "description": "Extra points to check."}
            }
        })),
    )
    .annotate(read_only())
}

fn draft_pr_tool() -> Tool {
    Tool::new(
        "open_draft_pr",
        "Finish an auto mode run: check the commits, run the quality gates, push the run's own \
         branch and open a draft pull request. Commit everything first. It is the only way to \
         push here; when it refuses, it says what to fix.",
        schema(json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "One line."},
                "body": {"type": "string", "description": "Markdown: what changed and why, how it was checked, and each assumption made because nobody was there to ask. No credit to an AI."}
            },
            "required": ["title", "body"]
        })),
    )
}

fn merge_tool() -> Tool {
    Tool::new(
        "merge_pr",
        "Merge the pull request of this auto mode run into the branch the run started from. Call \
         open_draft_pr first. It marks the PR as ready, waits for the checks on GitHub, and \
         merges only when all of them pass and the repository's rules allow it; otherwise it \
         says why. Do not call it when the user wants to review or merge the PR.",
        schema(json!({"type": "object", "properties": {}})),
    )
}

fn issue_tool() -> Tool {
    Tool::new(
        "create_issue",
        "Create one issue in this repository's GitHub, when the user asked for issues. Labels that \
         do not exist are created. An open issue with the same title is returned instead of making \
         another. It is the only way to create issues or labels here.",
        schema(json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "One line."},
                "body": {"type": "string", "description": "Markdown. No credit to an AI."},
                "labels": {"type": "array", "items": {"type": "string"}, "description": "Names of labels."}
            },
            "required": ["title", "body"]
        })),
    )
}

/// Records failed vault calls as incidents (metadata and redacted arguments only).
#[derive(Clone)]
struct Incidents(Option<Arc<IncidentLog>>);

impl Incidents {
    fn vault_failed(&self, tool: &str, error: &anyhow::Error, args: &Value) {
        let kind = vault_error_kind(error);
        tracing::warn!(tool, kind, "vault call failed");
        let Some(log) = &self.0 else { return };
        let versions = Versions {
            turbid: env!("CARGO_PKG_VERSION").to_owned(),
            ..Versions::default()
        };
        let fixture = redact(&json!({"input": args}));
        if let Err(e) = log.record(
            IncidentKind::VaultError,
            &format!("{tool}:{kind}"),
            &format!("vault tool {tool} failed ({kind})"),
            versions,
            Some(fixture),
        ) {
            tracing::warn!(error = %e, "could not record the vault incident");
        }
    }
}

/// A coarse, content-free classification of a vault error for incident signatures.
pub fn vault_error_kind(error: &anyhow::Error) -> &'static str {
    let msg = format!("{error:#}").to_lowercase();
    if msg.contains("read-only") {
        "refused"
    } else if msg.contains("did not answer") || msg.contains("timed out") {
        "timeout"
    } else if msg.contains("could not start") {
        "spawn"
    } else if msg.contains("handshake") {
        "handshake"
    } else if msg.contains("does not exist") || msg.contains("not found") {
        "not_found"
    } else if msg.contains("needs") || msg.contains("must be") {
        "bad_arguments"
    } else {
        "error"
    }
}

/// Whether the vault note at `path` matches a `vault:` or `tag:` label; when it does, its
/// text is fingerprinted under `vault:<path>`. The note is fetched only when a label needs it.
async fn note_privacy(vault: &Vault, guard: &PrivacyGuard, path: &str) -> anyhow::Result<bool> {
    if !guard.has_vault_labels()
        || (!guard.has_tag_labels() && !guard.vault_note_local_only(path, &[]))
    {
        return Ok(false);
    }
    let text = vault.call("vault_get_note", json!({"path": path})).await?;
    guard.record_vault_note(path, &note_tags(&text), &text)
}

/// `vault_search` offered to local agents. Hits on local-only notes reach the local model
/// as they are; with a guard their notes are fingerprinted.
struct VaultSearch {
    vault: Arc<Vault>,
    incidents: Incidents,
    privacy: Option<Arc<PrivacyGuard>>,
    /// `vault:<note>` for every local-only note among the hits so far.
    local_only: Arc<std::sync::Mutex<Vec<String>>>,
    /// Where the agent's model runs when it is off this machine: local-only hits are left out.
    remote: Option<String>,
}

#[async_trait::async_trait]
impl ExternalTool for VaultSearch {
    fn name(&self) -> &str {
        "vault_search"
    }
    fn description(&self) -> &str {
        "Search the user's knowledge vault; returns `path:line: snippet` hits, best first."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1}
            },
            "required": ["query"]
        })
    }
    async fn call(&self, input: Value) -> anyhow::Result<String> {
        match self.vault.call("vault_search", input.clone()).await {
            Ok(out) => {
                if let (Some(guard), Some(reason)) = (&self.privacy, &self.remote) {
                    // The model is off this machine: local-only hits are not sent at all.
                    let mut kept = Vec::new();
                    let mut left_out = 0usize;
                    for hit in parse_hits(&out, u32::MAX) {
                        match note_privacy(&self.vault, guard, &hit.path).await {
                            Ok(false) => kept.push(hit),
                            Ok(true) => left_out += 1,
                            Err(e) => {
                                tracing::warn!(error = %e, "could not check a vault hit for local-only content; leaving it out");
                                left_out += 1;
                            }
                        }
                    }
                    if left_out == 0 {
                        return Ok(out);
                    }
                    let mut text: String = kept
                        .iter()
                        .map(|h| format!("{}:{}: {}\n", h.path, h.line, h.snippet))
                        .collect();
                    text.push_str(&format!(
                        "({left_out} local-only notes left out: the model runs on {reason})"
                    ));
                    return Ok(text);
                }
                if let Some(guard) = &self.privacy {
                    for hit in parse_hits(&out, u32::MAX) {
                        match note_privacy(&self.vault, guard, &hit.path).await {
                            Ok(true) => self
                                .local_only
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(format!("vault:{}", hit.path)),
                            Ok(false) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "could not check a vault hit for local-only content; treating it as local-only");
                                self.local_only
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(format!("vault:{}", hit.path));
                            }
                        }
                    }
                }
                Ok(out)
            }
            Err(e) => {
                self.incidents.vault_failed("vault_search", &e, &input);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_failures_become_do_it_yourself_text() {
        let e = anyhow::Error::new(RpcFailure {
            code: RpcErrorCode::Paused,
            message: "steam holds the GPU".into(),
        })
        .context("local_explore failed");
        assert_eq!(
            error_text(&e),
            "local model is paused (steam holds the GPU); do this step yourself"
        );
        let other = anyhow::Error::new(RpcFailure {
            code: RpcErrorCode::BackendUnavailable,
            message: "ollama is down".into(),
        });
        assert_eq!(error_text(&other), "ollama is down");
    }

    #[test]
    fn vault_error_kinds() {
        let k = |m: &str| vault_error_kind(&anyhow::anyhow!(m.to_owned()));
        assert_eq!(
            k("x is not allowed: vault is read-only in turbid"),
            "refused"
        );
        assert_eq!(k("vault-mcp (npx) did not answer within 20s"), "timeout");
        assert_eq!(k("could not start vault-mcp (npx): nope"), "spawn");
        assert_eq!(k("note a.md does not exist; find it"), "not_found");
        assert_eq!(k("vault_search needs a string query"), "bad_arguments");
        assert_eq!(k("boom"), "error");
    }
}
