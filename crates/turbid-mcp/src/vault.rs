//! Read-only vault-mcp client with a direct-file fallback (ADR-014). Plan task T8.
//!
//! Turbid reads the vault through the tools in [`READ_TOOLS`]; those are the only ones
//! listed or callable through [`Vault::call`], and the direct fallback only reads `*.md`
//! files. The one write is [`Vault::learn`] (`vault_learn`), which only vault-mcp serves and
//! which callers use only when `vault.learn` is on; the direct fallback refuses it.

use rmcp::model::Tool;
use serde_json::Value;
use std::path::{Path, PathBuf};
use turbid_core::config::VaultConfig;
use turbid_core::fsutil;

/// The vault-mcp tools Turbid may list and call. Everything else (writes included) is refused.
pub const READ_TOOLS: &[&str] = &[
    "vault_search",
    "vault_get_note",
    "vault_list",
    "vault_backlinks",
    "vault_graph",
    "vault_status",
];

/// The vault-mcp tool that files a learning: the only write Turbid makes (see
/// [`Vault::learn`]).
pub const LEARN_TOOL: &str = "vault_learn";

/// One learning, as vault-mcp's `vault_learn` takes it.
#[derive(Debug, Clone, Copy)]
pub struct Learning<'a> {
    /// Folder under the vault's wiki; created with its first note.
    pub domain: &'a str,
    pub title: &'a str,
    /// The learning itself, in markdown.
    pub insight: &'a str,
    /// Where it came from.
    pub context: &'a str,
}

/// How long vault-mcp gets to start and answer the MCP handshake.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Hits returned by `vault_search` when the caller gives no limit.
const DEFAULT_LIMIT: u32 = 10;

/// One search hit, cited as `path:line`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub line: u32,
    pub snippet: String,
}

/// A connected vault: vault-mcp over stdio, or a read-only direct search of the folder.
pub enum Vault {
    Mcp(McpVault),
    Direct(DirectVault),
}

impl Vault {
    /// Spawn `cfg.command` as an MCP server; when that fails and `cfg.path` is set, fall back to
    /// reading the folder directly.
    pub async fn connect(cfg: &VaultConfig) -> anyhow::Result<Vault> {
        let started = McpVault::spawn(cfg).await;
        match (started, &cfg.path) {
            (Ok(v), _) => Ok(Vault::Mcp(v)),
            (Err(e), Some(path)) => {
                tracing::warn!(error = %e, "vault-mcp did not start; using direct read-only search");
                Ok(Vault::Direct(DirectVault::new(path)))
            }
            (Err(e), None) => Err(anyhow::anyhow!(
                "{e:#}; install vault-mcp or set vault.path to search the vault folder directly"
            )),
        }
    }

    /// The read-only tools this vault offers.
    pub async fn tools(&self) -> Vec<Tool> {
        match self {
            Vault::Mcp(v) => match v.tools().await {
                Ok(tools) => tools,
                Err(e) => {
                    tracing::warn!(error = %e, "could not list vault-mcp tools");
                    Vec::new()
                }
            },
            Vault::Direct(_) => DirectVault::tools(),
        }
    }

    /// Call a read-only vault tool and return its text output.
    pub async fn call(&self, name: &str, args: Value) -> anyhow::Result<String> {
        refuse_writes(name)?;
        match self {
            Vault::Mcp(v) => v.call(name, args).await,
            Vault::Direct(v) => {
                let v = v.clone();
                let name = name.to_owned();
                tokio::task::spawn_blocking(move || v.call(&name, &args)).await?
            }
        }
    }

    /// Files a learning with vault-mcp's `vault_learn` under `domain`, or with `preview`
    /// only shows what it would change; returns the tool's text. Callers use it only when
    /// `vault.learn` is on. The direct-folder fallback stays read-only and returns an error.
    pub async fn learn(&self, learning: Learning<'_>, preview: bool) -> anyhow::Result<String> {
        match self {
            Vault::Mcp(v) => v.learn(learning, preview).await,
            Vault::Direct(d) => anyhow::bail!(
                "learnings need vault-mcp, which did not start; turbid only reads {} directly and never writes to it",
                d.root.display()
            ),
        }
    }

    /// Search the vault, best hit first.
    pub async fn search(&self, query: &str, limit: u32) -> anyhow::Result<Vec<Hit>> {
        match self {
            Vault::Mcp(v) => v.search(query, limit).await,
            Vault::Direct(v) => {
                let v = v.clone();
                let query = query.to_owned();
                tokio::task::spawn_blocking(move || v.search(&query, limit)).await?
            }
        }
    }
}

fn refuse_writes(name: &str) -> anyhow::Result<()> {
    if READ_TOOLS.contains(&name) {
        Ok(())
    } else {
        anyhow::bail!(
            "{name} is not allowed: vault is read-only in turbid; use one of {}",
            READ_TOOLS.join(", ")
        )
    }
}

/// vault-mcp spoken to as an MCP client.
pub struct McpVault {
    service: rmcp::service::RunningService<rmcp::RoleClient, ()>,
}

impl McpVault {
    /// Run the MCP client handshake over any transport (a child process, or a duplex in tests).
    pub async fn from_transport<T, E, A>(transport: T) -> anyhow::Result<Self>
    where
        T: rmcp::transport::IntoTransport<rmcp::RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        use rmcp::ServiceExt;
        let service = ()
            .serve(transport)
            .await
            .map_err(|e| anyhow::anyhow!("vault-mcp handshake failed: {e}"))?;
        Ok(Self { service })
    }

    /// Spawn `cfg.command` with `VAULT_PATH` set to `cfg.path` and connect to it over stdio.
    pub async fn spawn(cfg: &VaultConfig) -> anyhow::Result<Self> {
        let Some((program, args)) = cfg.command.split_first() else {
            anyhow::bail!("vault.command is empty");
        };
        // On Windows `npx` is `npx.cmd`, which is not found by its bare name.
        let found = cfg!(windows).then(|| which::which(program).ok()).flatten();
        let mut cmd = tokio::process::Command::new(found.unwrap_or_else(|| program.into()));
        cmd.args(args);
        if let Some(path) = &cfg.path {
            cmd.env("VAULT_PATH", path);
        }
        let (child, _) = rmcp::transport::TokioChildProcess::builder(cmd)
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("could not start vault-mcp ({program}): {e}"))?;
        tokio::time::timeout(CONNECT_TIMEOUT, Self::from_transport(child))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "vault-mcp ({program}) did not answer within {}s",
                    CONNECT_TIMEOUT.as_secs()
                )
            })?
    }

    /// The server's tools, filtered to [`READ_TOOLS`].
    pub async fn tools(&self) -> anyhow::Result<Vec<Tool>> {
        let tools = self.service.peer().list_all_tools().await?;
        Ok(tools
            .into_iter()
            .filter(|t| READ_TOOLS.contains(&t.name.as_ref()))
            .collect())
    }

    /// Whether the server lists a tool called `name`, read-only or not.
    pub async fn offers(&self, name: &str) -> anyhow::Result<bool> {
        let tools = self.service.peer().list_all_tools().await?;
        Ok(tools.iter().any(|t| t.name == name))
    }

    /// Whether the server would take a learning under `domain`: asks it for the preview of one,
    /// which writes nothing. A server whose `vault_learn` has no `preview` is not asked.
    pub async fn check_learn(&self, domain: &str) -> anyhow::Result<()> {
        let tools = self.service.peer().list_all_tools().await?;
        let tool = tools.iter().find(|t| t.name == LEARN_TOOL);
        let previews = tool
            .and_then(|t| t.input_schema.get("properties"))
            .is_some_and(|p| p.get("preview").is_some());
        if !previews {
            anyhow::bail!("its {LEARN_TOOL} cannot preview a note");
        }
        let learning = Learning {
            domain,
            title: "Turbid: doctor check",
            insight: "Not filed: only a preview.",
            context: "`turbid doctor`",
        };
        self.learn(learning, true).await.map(|_| ())
    }

    /// `vault_learn`; see [`Vault::learn`].
    pub async fn learn(&self, learning: Learning<'_>, preview: bool) -> anyhow::Result<String> {
        let args = serde_json::json!({
            "domain": learning.domain,
            "title": learning.title,
            "insight": learning.insight,
            "context": learning.context,
            // Without it a new domain is refused; the preview shows that it would be created.
            "confirm_new_domain": true,
            "preview": preview,
        });
        Ok(result_text(&self.call_tool(LEARN_TOOL, args).await?))
    }

    async fn call_raw(
        &self,
        name: &str,
        args: Value,
    ) -> anyhow::Result<rmcp::model::CallToolResult> {
        refuse_writes(name)?;
        self.call_tool(name, args).await
    }

    /// Calls any tool; only [`McpVault::call_raw`] (read tools) and [`McpVault::learn`] get
    /// here.
    async fn call_tool(
        &self,
        name: &str,
        args: Value,
    ) -> anyhow::Result<rmcp::model::CallToolResult> {
        let mut params = rmcp::model::CallToolRequestParams::new(name.to_owned());
        match args {
            Value::Null => {}
            Value::Object(map) => params = params.with_arguments(map),
            _ => anyhow::bail!("arguments for {name} must be a JSON object"),
        }
        let result = self.service.call_tool(params).await?;
        if result.is_error == Some(true) {
            anyhow::bail!("vault tool {name} failed: {}", result_text(&result));
        }
        Ok(result)
    }

    /// Call a read-only tool and return its text content.
    pub async fn call(&self, name: &str, args: Value) -> anyhow::Result<String> {
        Ok(result_text(&self.call_raw(name, args).await?))
    }

    /// `vault_search` with `{query, limit}`; hits are read from structured content when the
    /// server sends it, else from the text (JSON, or `path:line: snippet` lines).
    pub async fn search(&self, query: &str, limit: u32) -> anyhow::Result<Vec<Hit>> {
        let result = self
            .call_raw(
                "vault_search",
                serde_json::json!({"query": query, "limit": limit}),
            )
            .await?;
        if let Some(structured) = &result.structured_content {
            let hits = hits_from_json(structured, limit);
            if !hits.is_empty() {
                return Ok(hits);
            }
        }
        Ok(parse_hits(&result_text(&result), limit))
    }
}

fn result_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read hits from a `vault_search` text reply: a JSON array (or an object with `results`,
/// `hits` or `matches`), else one `path:line: snippet` per line.
pub fn parse_hits(text: &str, limit: u32) -> Vec<Hit> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return hits_from_json(&v, limit);
    }
    text.lines()
        .filter_map(parse_hit_line)
        .take(limit as usize)
        .collect()
}

fn hits_from_json(v: &Value, limit: u32) -> Vec<Hit> {
    let items = match v {
        Value::Array(a) => a,
        Value::Object(o) => match ["results", "hits", "matches"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_array))
        {
            Some(a) => a,
            None => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let first_str = |item: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|k| item.get(*k).and_then(Value::as_str))
            .map(str::to_owned)
    };
    items
        .iter()
        .filter_map(|item| {
            let path = first_str(item, &["path", "file", "note"])?;
            let line = ["line", "line_number", "lineNumber"]
                .iter()
                .find_map(|k| item.get(*k).and_then(Value::as_u64))
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1);
            let snippet =
                first_str(item, &["snippet", "text", "excerpt", "content"]).unwrap_or_default();
            Some(Hit {
                path,
                line,
                snippet,
            })
        })
        .take(limit as usize)
        .collect()
}

fn parse_hit_line(line: &str) -> Option<Hit> {
    let line = line.trim();
    for (i, _) in line.match_indices(':') {
        let (path, rest) = (&line[..i], &line[i + 1..]);
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if path.is_empty() || digits.is_empty() {
            continue;
        }
        let n: u32 = digits.parse().ok()?;
        let snippet = rest[digits.len()..].trim_start_matches(':').trim();
        return Some(Hit {
            path: path.to_owned(),
            line: n,
            snippet: snippet.to_owned(),
        });
    }
    None
}

/// A note's tags, without `#`, in order of first appearance: the `tags` (or `tag`) key of
/// its YAML front matter (inline `[a, b]`, `a, b` or a `- a` list) and inline `#tag` words.
pub fn note_tags(text: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut push = |t: &str| {
        let t = t
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim_start_matches('#');
        if !t.is_empty() && !tags.iter().any(|x| x == t) {
            tags.push(t.to_owned());
        }
    };
    let mut lines = text.lines().peekable();
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        let mut in_list = false;
        for line in lines.by_ref() {
            let trimmed = line.trim();
            if trimmed == "---" || trimmed == "..." {
                break;
            }
            if in_list {
                if let Some(item) = trimmed.strip_prefix('-') {
                    push(item);
                    continue;
                }
                in_list = false;
            }
            let Some((key, value)) = trimmed.split_once(':') else {
                continue;
            };
            if !line.starts_with(char::is_whitespace)
                && (key.trim().eq_ignore_ascii_case("tags")
                    || key.trim().eq_ignore_ascii_case("tag"))
            {
                let value = value.trim().trim_start_matches('[').trim_end_matches(']');
                if value.is_empty() {
                    in_list = true;
                }
                for t in value.split(|c: char| c == ',' || c.is_whitespace()) {
                    push(t);
                }
            }
        }
    }
    for line in lines {
        for word in line.split_whitespace() {
            let Some(rest) = word.strip_prefix('#') else {
                continue;
            };
            if !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let tag: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/'))
                .collect();
            push(&tag);
        }
    }
    tags
}

/// Directories of a vault that hold no notes.
const SKIP_DIRS: &[&str] = &[".obsidian", ".git", ".trash"];

/// Read-only search over the `*.md` files of a vault folder.
#[derive(Debug, Clone)]
pub struct DirectVault {
    pub root: PathBuf,
}

impl DirectVault {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// `vault_search` and `vault_get_note`, the two tools the fallback can serve.
    pub fn tools() -> Vec<Tool> {
        let read_only = rmcp::model::ToolAnnotations::new().read_only(true);
        let schema = |v: Value| match v {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        vec![
            Tool::new(
                "vault_search",
                "Search the knowledge vault; returns `path:line: snippet` hits, best first.",
                schema(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"},
                        "limit": {"type": "integer", "minimum": 1}
                    },
                    "required": ["query"]
                })),
            )
            .annotate(read_only.clone()),
            Tool::new(
                "vault_get_note",
                "Read one note of the knowledge vault by its path.",
                schema(serde_json::json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                })),
            )
            .annotate(read_only),
        ]
    }

    fn call(&self, name: &str, args: &Value) -> anyhow::Result<String> {
        refuse_writes(name)?;
        match name {
            "vault_search" => {
                let Some(query) = args.get("query").and_then(Value::as_str) else {
                    anyhow::bail!("vault_search needs a string query");
                };
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(DEFAULT_LIMIT);
                let hits = self.search(query, limit)?;
                if hits.is_empty() {
                    return Ok("no notes match".to_owned());
                }
                Ok(hits
                    .iter()
                    .map(|h| format!("{}:{}: {}", h.path, h.line, h.snippet))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "vault_get_note" => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    anyhow::bail!("vault_get_note needs a string path");
                };
                self.get_note(path)
            }
            other => anyhow::bail!(
                "{other} needs vault-mcp, which is not running; only vault_search and vault_get_note work on the direct fallback"
            ),
        }
    }

    /// Every `*.md` note under the root as (relative path with `/`, absolute path).
    fn notes(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    let name = entry.file_name();
                    if !SKIP_DIRS.iter().any(|s| name == *s) {
                        stack.push(path);
                    }
                } else if kind.is_file()
                    && path.extension().is_some_and(|e| e == "md")
                    && let Ok(rel) = path.strip_prefix(&self.root)
                {
                    let rel = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/");
                    out.push((rel, path));
                }
            }
        }
        out.sort();
        out
    }

    /// Case-insensitive BM25-style scoring over notes; one hit per note, at its best line.
    pub fn search(&self, query: &str, limit: u32) -> anyhow::Result<Vec<Hit>> {
        let mut terms = tokenize(query);
        terms.sort();
        terms.dedup();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let docs: Vec<(String, String)> = self
            .notes()
            .into_iter()
            .filter_map(|(rel, abs)| std::fs::read_to_string(abs).ok().map(|t| (rel, t)))
            .collect();
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let tokens: Vec<Vec<String>> = docs.iter().map(|(_, t)| tokenize(t)).collect();
        let n = docs.len() as f64;
        let avg_len = (tokens.iter().map(Vec::len).sum::<usize>() as f64 / n).max(1.0);
        let df = |term: &String| tokens.iter().filter(|toks| toks.contains(term)).count() as f64;
        let idf: Vec<f64> = terms
            .iter()
            .map(|t| {
                let d = df(t);
                (1.0 + (n - d + 0.5) / (d + 0.5)).ln()
            })
            .collect();
        const K1: f64 = 1.2;
        const B: f64 = 0.75;

        let mut scored = Vec::new();
        for ((rel, text), toks) in docs.iter().zip(&tokens) {
            let len = toks.len() as f64;
            let mut score = 0.0;
            for (term, idf) in terms.iter().zip(&idf) {
                let tf = toks.iter().filter(|t| *t == term).count() as f64;
                if tf > 0.0 {
                    score += idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * len / avg_len));
                }
            }
            if score <= 0.0 {
                continue;
            }
            let (line, snippet) = best_line(text, &terms);
            scored.push((
                score,
                Hit {
                    path: rel.clone(),
                    line,
                    snippet,
                },
            ));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
        Ok(scored
            .into_iter()
            .take(limit as usize)
            .map(|(_, h)| h)
            .collect())
    }

    /// Read one note; only `*.md` files inside the root.
    pub fn get_note(&self, path: &str) -> anyhow::Result<String> {
        let root = fsutil::canonicalize(&self.root).map_err(|e| {
            anyhow::anyhow!(
                "cannot open vault folder {}: {e}; check vault.path",
                self.root.display()
            )
        })?;
        let full = fsutil::canonicalize(root.join(path)).map_err(|_| {
            anyhow::anyhow!("note {path} does not exist; find it with vault_search")
        })?;
        if !full.starts_with(&root) {
            anyhow::bail!("note {path} is outside the vault; use a path inside it");
        }
        if full.extension().is_none_or(|e| e != "md") {
            anyhow::bail!("{path} is not a markdown note; only *.md notes can be read");
        }
        Ok(std::fs::read_to_string(&full)?)
    }
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The 1-based line matching the most distinct terms (then the most occurrences), clipped.
fn best_line(text: &str, terms: &[String]) -> (u32, String) {
    let mut best = (0usize, 0usize, 0usize);
    for (i, line) in text.lines().enumerate() {
        let toks = tokenize(line);
        let distinct = terms.iter().filter(|t| toks.contains(t)).count();
        let total = toks.iter().filter(|t| terms.contains(t)).count();
        if (distinct, total) > (best.1, best.2) {
            best = (i, distinct, total);
        }
    }
    let line = text.lines().nth(best.0).unwrap_or_default().trim();
    let snippet: String = line.chars().take(240).collect();
    (u32::try_from(best.0 + 1).unwrap_or(u32::MAX), snippet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::{
        ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
        model::{
            CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
            PaginatedRequestParams, ServerCapabilities, ServerConfig,
        },
        service::RequestContext,
    };
    use serde_json::json;
    use std::fs;
    use std::sync::{Arc, Mutex};

    fn notes() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        fs::create_dir_all(r.join("rust")).unwrap();
        fs::write(
            r.join("rust/async.md"),
            "# Async Rust\n\nTokio runs futures.\nUse tokio::spawn for tasks; Tokio is the runtime.\n",
        )
        .unwrap();
        fs::write(
            r.join("cooking.md"),
            "# Bread\n\nFlour, water, salt.\nA tokio mention here.\n",
        )
        .unwrap();
        fs::write(r.join("misc.txt"), "tokio tokio tokio\n").unwrap();
        for hidden in [".obsidian", ".git", ".trash"] {
            fs::create_dir_all(r.join(hidden)).unwrap();
            fs::write(r.join(hidden).join("note.md"), "tokio tokio tokio\n").unwrap();
        }
        dir
    }

    fn snapshot(root: &Path) -> Vec<(PathBuf, std::time::SystemTime, u64)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                if m.is_dir() {
                    stack.push(e.path());
                }
                // NTFS writes the time of a folder late.
                let time = if m.is_dir() && cfg!(windows) {
                    std::time::UNIX_EPOCH
                } else {
                    m.modified().unwrap()
                };
                out.push((e.path(), time, m.len()));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn note_tags_come_from_front_matter_and_inline_tags() {
        assert_eq!(
            note_tags("---\ntitle: x\ntags: [finance, \"secret\"]\n---\nbody #todo and #a/b.\n"),
            vec!["finance", "secret", "todo", "a/b"]
        );
        assert_eq!(
            note_tags("---\ntags:\n  - one\n  - '#two'\nother: 1\n---\n"),
            vec!["one", "two"]
        );
        assert_eq!(note_tags("---\nTag: solo\n---\n"), vec!["solo"]);
        assert_eq!(note_tags("---\ntags: a b, c\n---\n"), vec!["a", "b", "c"]);
        assert!(note_tags("# Heading\n## Sub\nC# code\n").is_empty());
        assert!(note_tags("no tags here\n").is_empty());
        assert!(
            note_tags("title: x\ntags: [nope]\n").is_empty(),
            "only front matter counts"
        );
    }

    #[test]
    fn direct_search_ranks_and_cites_best_line() {
        let dir = notes();
        let v = DirectVault::new(dir.path());
        let hits = v.search("TOKIO runtime", 10).unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].path, "rust/async.md");
        assert_eq!(hits[0].line, 4);
        assert!(hits[0].snippet.contains("Tokio is the runtime"));
        assert_eq!(hits[1].path, "cooking.md");
        assert_eq!(hits[1].line, 4);
    }

    #[test]
    fn direct_search_skips_hidden_dirs_non_markdown_and_respects_limit() {
        let dir = notes();
        let v = DirectVault::new(dir.path());
        let hits = v.search("tokio", 1).unwrap();
        assert_eq!(hits.len(), 1);
        let all = v.search("tokio", 50).unwrap();
        assert!(
            all.iter().all(|h| h.path.ends_with(".md")
                && !h.path.starts_with(".obsidian")
                && !h.path.starts_with(".git")
                && !h.path.starts_with(".trash")),
            "{all:?}"
        );
        assert!(v.search("nonexistentterm", 10).unwrap().is_empty());
        assert!(v.search("", 10).unwrap().is_empty());
    }

    #[test]
    fn direct_get_note_reads_inside_root_only() {
        let dir = notes();
        let v = DirectVault::new(dir.path());
        assert!(v.get_note("cooking.md").unwrap().contains("Flour"));
        assert!(v.get_note("../etc/passwd").is_err());
        assert!(v.get_note("missing.md").is_err());
        assert!(v.get_note("misc.txt").is_err());
    }

    #[tokio::test]
    async fn direct_vault_never_writes() {
        let dir = notes();
        let before = snapshot(dir.path());
        let v = Vault::Direct(DirectVault::new(dir.path()));
        let _ = v.search("tokio", 10).await.unwrap();
        let _ = v
            .call("vault_search", json!({"query": "bread"}))
            .await
            .unwrap();
        let _ = v
            .call("vault_get_note", json!({"path": "cooking.md"}))
            .await
            .unwrap();
        let _ = v
            .call("vault_write_note", json!({"path": "x.md", "content": "x"}))
            .await;
        assert_eq!(before, snapshot(dir.path()));
    }

    #[tokio::test]
    async fn direct_tools_are_search_and_get_note() {
        let dir = notes();
        let v = Vault::Direct(DirectVault::new(dir.path()));
        let names: Vec<String> = v.tools().await.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names, vec!["vault_search", "vault_get_note"]);
        let out = v
            .call("vault_search", json!({"query": "bread", "limit": 5}))
            .await
            .unwrap();
        assert!(out.contains("cooking.md:1"), "{out}");
        let e = v
            .call("vault_backlinks", json!({"path": "cooking.md"}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("vault-mcp"), "{e}");
    }

    #[tokio::test]
    async fn write_tools_are_refused() {
        let dir = notes();
        let v = Vault::Direct(DirectVault::new(dir.path()));
        for name in [
            "vault_write_note",
            "vault_edit_note",
            "vault_learn",
            "vault_move",
            "vault_delete",
        ] {
            let e = v.call(name, json!({})).await.unwrap_err();
            assert!(
                e.to_string().contains("vault is read-only in turbid"),
                "{name}: {e}"
            );
        }
    }

    /// The input schema vault-mcp 0.6.0 lists for `vault_learn` (descriptions and patterns
    /// left out).
    fn learn_schema() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/vault_learn.schema.json")).unwrap()
    }

    /// What vault-mcp says to `args`: it refuses unknown and missing fields, and a domain it
    /// does not have (here, any) unless told to create it.
    fn learn_answer(args: &serde_json::Map<String, Value>) -> Result<(), String> {
        let schema = learn_schema();
        for f in schema["required"].as_array().unwrap() {
            if args
                .get(f.as_str().unwrap())
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(format!("{f}: required field"));
            }
        }
        if let Some(k) = args
            .keys()
            .find(|k| schema["properties"].get(k.as_str()).is_none())
        {
            return Err(format!("unknown argument: {k}"));
        }
        if args.get("confirm_new_domain") != Some(&Value::Bool(true)) {
            return Err("the domain does not exist under 02-wiki/".to_owned());
        }
        Ok(())
    }

    /// A fake vault-mcp: lists read and write tools, records every call.
    #[derive(Clone, Default)]
    struct FakeVaultMcp {
        calls: Arc<Mutex<Vec<String>>>,
        args: Arc<Mutex<Vec<Value>>>,
    }

    impl ServerHandler for FakeVaultMcp {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, McpError> {
            let any = json!({"type": "object"});
            let tools = [
                "vault_search",
                "vault_get_note",
                "vault_write_note",
                "vault_learn",
                "vault_status",
            ]
            .into_iter()
            .map(|n| {
                let schema = if n == LEARN_TOOL {
                    learn_schema()
                } else {
                    any.clone()
                };
                Tool::new(n, "fake", schema.as_object().unwrap().clone())
            })
            .collect();
            Ok(ListToolsResult::with_all_items(tools))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, McpError> {
            self.calls.lock().unwrap().push(request.name.to_string());
            self.args
                .lock()
                .unwrap()
                .push(request.arguments.clone().map_or(Value::Null, Value::Object));
            let result = match request.name.as_ref() {
                "vault_search"
                    if request
                        .arguments
                        .as_ref()
                        .and_then(|a| a.get("query"))
                        .is_some_and(|q| q == "structured") =>
                {
                    let mut r = CallToolResult::success(vec![ContentBlock::text("1 hit")]);
                    r.structured_content = Some(json!({
                        "hits": [{"path": "s.md", "line": 7, "snippet": "from structure"}]
                    }));
                    r
                }
                "vault_search" => CallToolResult::success(vec![ContentBlock::text(
                    json!([
                        {"path": "rust/async.md", "line": 4, "snippet": "Tokio is the runtime"},
                        {"path": "cooking.md", "line": 2, "snippet": "A tokio mention"}
                    ])
                    .to_string(),
                )]),
                "vault_status" => CallToolResult::error(vec![ContentBlock::text("index broken")]),
                "vault_learn" => {
                    let args = request.arguments.clone().unwrap_or_default();
                    if let Err(e) = learn_answer(&args) {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(e)]).into());
                    }
                    let preview = args.get("preview").and_then(Value::as_bool) == Some(true);
                    let title = args.get("title").and_then(Value::as_str).unwrap_or("");
                    let text = if preview {
                        format!("would file {title}")
                    } else {
                        format!("filed {title}")
                    };
                    CallToolResult::success(vec![ContentBlock::text(text)])
                }
                other => CallToolResult::success(vec![ContentBlock::text(format!("ok {other}"))]),
            };
            Ok(result.into())
        }
    }

    async fn fake_vault() -> (Vault, FakeVaultMcp) {
        let fake = FakeVaultMcp::default();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server = fake.clone();
        tokio::spawn(async move {
            if let Ok(running) = server.serve(server_io).await {
                let _ = running.waiting().await;
            }
        });
        let vault = McpVault::from_transport(client_io).await.unwrap();
        (Vault::Mcp(vault), fake)
    }

    const LEARNING: Learning<'static> = Learning {
        domain: "turbid",
        title: "Turbid: a title",
        insight: "what",
        context: "where",
    };

    #[tokio::test]
    async fn checking_a_learning_only_previews_it() {
        let (v, fake) = fake_vault().await;
        let Vault::Mcp(m) = &v else {
            panic!("expected an MCP vault");
        };
        m.check_learn("turbid").await.unwrap();
        let args = fake.args.lock().unwrap();
        assert_eq!(args.len(), 1);
        assert_eq!(args[0]["preview"], true);
    }

    #[tokio::test]
    async fn learn_calls_vault_learn_with_preview_first() {
        let (v, fake) = fake_vault().await;
        let out = v.learn(LEARNING, true).await.unwrap();
        assert_eq!(out, "would file Turbid: a title");
        let out = v.learn(LEARNING, false).await.unwrap();
        assert_eq!(out, "filed Turbid: a title");
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec!["vault_learn", "vault_learn"]
        );
        assert_eq!(
            fake.args.lock().unwrap()[0],
            json!({"domain": "turbid", "title": "Turbid: a title", "insight": "what", "context": "where", "confirm_new_domain": true, "preview": true})
        );
        assert_eq!(fake.args.lock().unwrap()[1]["preview"], false);
    }

    #[tokio::test]
    async fn learn_is_refused_by_the_direct_fallback() {
        let dir = notes();
        let before = snapshot(dir.path());
        let v = Vault::Direct(DirectVault::new(dir.path()));
        for preview in [true, false] {
            let e = v.learn(LEARNING, preview).await.unwrap_err();
            assert!(e.to_string().contains("vault-mcp"), "{e}");
        }
        assert_eq!(before, snapshot(dir.path()));
    }

    #[tokio::test]
    async fn offers_reports_every_tool_the_server_lists() {
        let (v, _fake) = fake_vault().await;
        let Vault::Mcp(m) = &v else {
            panic!("expected an MCP vault");
        };
        assert!(m.offers("vault_learn").await.unwrap());
        assert!(!m.offers("vault_move").await.unwrap());
    }

    #[tokio::test]
    async fn mcp_tools_are_filtered_to_read_tools() {
        let (v, _fake) = fake_vault().await;
        let names: Vec<String> = v.tools().await.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(
            names,
            vec!["vault_search", "vault_get_note", "vault_status"]
        );
    }

    #[tokio::test]
    async fn mcp_call_forwards_read_tools_and_refuses_writes() {
        let (v, fake) = fake_vault().await;
        let out = v
            .call("vault_get_note", json!({"path": "cooking.md"}))
            .await
            .unwrap();
        assert_eq!(out, "ok vault_get_note");
        let e = v
            .call("vault_write_note", json!({"path": "x.md"}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("vault is read-only in turbid"));
        let e = v.call("vault_status", json!({})).await.unwrap_err();
        assert!(e.to_string().contains("index broken"), "{e}");
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec!["vault_get_note", "vault_status"]
        );
    }

    #[tokio::test]
    async fn mcp_search_parses_hits() {
        let (v, fake) = fake_vault().await;
        let hits = v.search("tokio", 5).await.unwrap();
        assert_eq!(
            hits,
            vec![
                Hit {
                    path: "rust/async.md".into(),
                    line: 4,
                    snippet: "Tokio is the runtime".into()
                },
                Hit {
                    path: "cooking.md".into(),
                    line: 2,
                    snippet: "A tokio mention".into()
                },
            ]
        );
        assert_eq!(*fake.calls.lock().unwrap(), vec!["vault_search"]);
    }

    #[tokio::test]
    async fn mcp_search_prefers_structured_content() {
        let (v, _fake) = fake_vault().await;
        let hits = v.search("structured", 5).await.unwrap();
        assert_eq!(
            hits,
            vec![Hit {
                path: "s.md".into(),
                line: 7,
                snippet: "from structure".into()
            }]
        );
    }

    #[tokio::test]
    async fn spawn_passes_vault_path_to_the_command() {
        let dir = notes();
        let cfg = VaultConfig {
            command: vec![
                "sh".into(),
                "-c".into(),
                "printf %s \"$VAULT_PATH\" > \"$VAULT_PATH/seen\"".into(),
            ],
            path: Some(dir.path().to_path_buf()),
            learn_domain: "turbid".into(),
            learn: false,
        };
        // The script exits without speaking MCP, so connect falls back to Direct.
        let v = Vault::connect(&cfg).await.unwrap();
        assert!(matches!(v, Vault::Direct(_)));
        let seen = fs::read_to_string(dir.path().join("seen")).unwrap();
        assert_eq!(seen, dir.path().to_string_lossy());
    }

    #[test]
    fn hits_parse_from_text_lines() {
        let hits = parse_hits(
            "rust/async.md:4: Tokio is the runtime\nnoise\ncooking.md:2 A tokio mention\n",
            10,
        );
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].path, "rust/async.md");
        assert_eq!(hits[0].line, 4);
        assert_eq!(hits[0].snippet, "Tokio is the runtime");
        assert_eq!(hits[1].path, "cooking.md");
        assert_eq!(hits[1].snippet, "A tokio mention");
        let hits = parse_hits(
            &json!({"results": [{"file": "a.md", "line_number": 3, "text": "x"}]}).to_string(),
            10,
        );
        assert_eq!(
            hits,
            vec![Hit {
                path: "a.md".into(),
                line: 3,
                snippet: "x".into()
            }]
        );
    }

    #[tokio::test]
    async fn connect_falls_back_to_direct_when_command_fails() {
        let dir = notes();
        let cfg = VaultConfig {
            command: vec!["/nonexistent/turbid-test-vault-mcp".into()],
            path: Some(dir.path().to_path_buf()),
            learn_domain: "turbid".into(),
            learn: false,
        };
        let v = Vault::connect(&cfg).await.unwrap();
        assert!(matches!(v, Vault::Direct(_)));
        let cfg = VaultConfig {
            command: vec![],
            ..cfg
        };
        assert!(matches!(
            Vault::connect(&cfg).await.unwrap(),
            Vault::Direct(_)
        ));
    }

    #[tokio::test]
    async fn connect_without_path_reports_the_failure() {
        let cfg = VaultConfig {
            command: vec!["/nonexistent/turbid-test-vault-mcp".into()],
            path: None,
            learn_domain: "turbid".into(),
            learn: false,
        };
        let e = match Vault::connect(&cfg).await {
            Ok(_) => panic!("connect should fail"),
            Err(e) => e,
        };
        assert!(e.to_string().contains("vault.path"), "{e}");
    }
}
