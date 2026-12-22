//! Read-only tools for local agents, sandboxed to a repo root (ADR-016).
//!
//! Every path is resolved against the root and canonicalized; anything that lands outside it
//! (including through a symlink) is refused, and so are secret-looking files.
//!
//! With a [`PrivacyGuard`], `read` and `grep` record fingerprints of every `local_only` file
//! whose content they return (ADR-019), so the proxy and the MCP server can recognise that
//! content later without storing it.
//!
//! `grep` groups matches by file and names each match's enclosing definition, found with
//! per-language regexes, and within one sandbox (one agent run, clones included) it collapses
//! matches on lines `read` or `grep` already returned into a count.
//! Design adapted from jcode's `src/crates/jcode-app-core/src/tool/agentgrep.rs` (MIT, (c) 2025 Jeremy Huang).

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use turbid_core::fsutil;
use turbid_core::platform::slashed;
use turbid_core::privacy::{self, FingerprintStore};

/// Records fingerprints of `local_only` content the tools read (ADR-019). Built only while
/// `features.privacy_routing` is on.
#[derive(Debug)]
pub struct PrivacyGuard {
    /// `privacy.local_only`: path globs, `vault:<glob>` and `tag:<name>` labels.
    pub labels: Vec<String>,
    pub store: FingerprintStore,
}

impl PartialEq for PrivacyGuard {
    fn eq(&self, other: &Self) -> bool {
        self.labels == other.labels && self.store.path() == other.store.path()
    }
}

impl PrivacyGuard {
    /// File name of the fingerprint database inside the data directory; the daemon opens
    /// the same file, so what the tools record is seen by privacy routing.
    pub const STORE_FILE: &'static str = "fingerprints.db";

    pub fn new(labels: Vec<String>, store: FingerprintStore) -> Self {
        Self { labels, store }
    }

    /// Open the store at `path` (see [`PrivacyGuard::store_path`]).
    pub fn open(labels: Vec<String>, path: &Path) -> anyhow::Result<Self> {
        Ok(Self::new(labels, FingerprintStore::open(path)?))
    }

    /// `<data dir>/fingerprints.db`.
    pub fn store_path(paths: &turbid_core::paths::Paths) -> PathBuf {
        paths.data_dir.join(Self::STORE_FILE)
    }

    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    pub fn store(&self) -> &FingerprintStore {
        &self.store
    }

    /// Whether the repo-relative `rel` matches a path label.
    pub fn is_local_only(&self, rel: &Path) -> bool {
        privacy::is_local_only(rel, &self.labels)
    }

    /// Whether a vault note matches a `vault:` or `tag:` label.
    pub fn vault_note_local_only(&self, note_path: &str, tags: &[String]) -> bool {
        privacy::label_matches_vault(note_path, tags, &self.labels)
    }

    /// Whether any label can match a vault note.
    pub fn has_vault_labels(&self) -> bool {
        self.labels
            .iter()
            .any(|l| l.starts_with("vault:") || l.starts_with("tag:"))
    }

    /// Whether any label needs the note's tags (and so its text) to decide.
    pub fn has_tag_labels(&self) -> bool {
        self.labels.iter().any(|l| l.starts_with("tag:"))
    }

    /// Record `text` read from the repo file `rel` when that file is local-only. Returns
    /// whether it was.
    pub fn record_file(&self, rel: &Path, text: &str) -> anyhow::Result<bool> {
        if !self.is_local_only(rel) {
            return Ok(false);
        }
        self.store.record(&slashed(rel), text)?;
        Ok(true)
    }

    /// Record a vault note's `text` under `vault:<note_path>` when the note matches a
    /// `vault:` or `tag:` label. Returns whether it did.
    pub fn record_vault_note(
        &self,
        note_path: &str,
        tags: &[String],
        text: &str,
    ) -> anyhow::Result<bool> {
        if !self.vault_note_local_only(note_path, tags) {
            return Ok(false);
        }
        self.store.record(&format!("vault:{note_path}"), text)?;
        Ok(true)
    }
}

/// Names of the built-in tools, in the order they are offered to the model.
pub const BUILTIN_TOOLS: &[&str] = &["read", "grep", "glob", "list"];

/// Most lines `read` returns in one call.
pub const READ_MAX_LINES: usize = 400;
/// Most bytes `read` returns in one call.
pub const READ_MAX_BYTES: usize = 64 * 1024;
/// The most `read` loads of one file, and the size above which `grep` skips a file.
pub const FILE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Most matches `grep` prints; matches collapsed as already shown do not count.
pub const GREP_MAX_MATCHES: usize = 200;
/// How far up from a match `grep` looks for its enclosing definition.
pub const GREP_DEFINITION_SCAN_LINES: usize = 400;
/// Most characters of a definition line `grep` shows after `in`.
const GREP_DEFINITION_MAX_CHARS: usize = 120;
/// Most paths `glob` returns.
pub const GLOB_MAX_PATHS: usize = 500;

/// A tool call the model got wrong or that could not be served. It goes back to the model
/// as an `is_error: true` tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError(pub String);

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

fn err<T>(msg: impl Into<String>) -> Result<T, ToolError> {
    Err(ToolError(msg.into()))
}

/// The Anthropic tool definition (`name`, `description`, `input_schema`) of a built-in tool.
pub fn definition(name: &str) -> Option<Value> {
    let (description, schema) = match name {
        "read" => (
            "Read a text file in the repository. Returns numbered lines (`  42\\tcode`), at most \
             400 lines or 64 KB per call; use offset and limit to page through longer files.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the repository root."},
                    "offset": {"type": "integer", "minimum": 1, "description": "First line to return (1-based)."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": READ_MAX_LINES, "description": "How many lines to return."}
                },
                "required": ["path"]
            }),
        ),
        "grep" => (
            "Search file contents with a regular expression (Rust regex syntax; prefix (?i) for \
             case-insensitive). Honours .gitignore. Returns matches grouped by file under a `path:` \
             header as `  line: text`, each followed by `    in <enclosing definition> (L<n>)` when \
             the definition is known and changed, at most 200 printed matches. A match on a line \
             an earlier read or grep already returned is not repeated but counted in a \
             `(<k> more matches on lines already shown)` line.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression to search for."},
                    "path": {"type": "string", "description": "File or directory to search, relative to the repository root. Defaults to the whole repository."},
                    "glob": {"type": "string", "description": "Only search files whose relative path matches this glob, e.g. *.rs."}
                },
                "required": ["pattern"]
            }),
        ),
        "glob" => (
            "Find files whose path relative to the repository root matches a glob such as \
             **/*.rs or src/**/mod.rs. Honours .gitignore. Returns at most 500 paths.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob matched against paths relative to the repository root."}
                },
                "required": ["pattern"]
            }),
        ),
        "list" => (
            "List one directory level; directories end with /. Defaults to the repository root.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory relative to the repository root."}
                }
            }),
        ),
        _ => return None,
    };
    Some(json!({"name": name, "description": description, "input_schema": schema}))
}

/// True for paths (relative to the root) the tools never read: `.env*`, `*.pem`, `*.key`,
/// SSH keys (`id_rsa*`, `id_ed25519*`, `id_ecdsa*`, `id_dsa*`), `*credentials*`, `.netrc`,
/// `.npmrc`, `.pypirc`, `.pgpass`, `*.p12`, `*.pfx`, `*.kdbx`, Terraform state, and anything
/// inside `.git/` or `.ssh/`.
pub fn is_secret(rel: &Path) -> bool {
    if rel
        .components()
        .any(|c| c.as_os_str() == ".git" || c.as_os_str() == ".ssh")
    {
        return true;
    }
    let Some(name) = rel.file_name() else {
        return false;
    };
    let name = name.to_string_lossy().to_lowercase();
    name.starts_with(".env")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || name.starts_with("id_dsa")
        || name.contains("credentials")
        || matches!(name.as_str(), ".netrc" | ".npmrc" | ".pypirc" | ".pgpass")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name.ends_with(".kdbx")
        || name.contains(".tfstate")
}

/// Up to `FILE_MAX_BYTES` of a regular file, and whether it holds more. Never opens a FIFO,
/// socket or device, which could block or never end.
fn read_capped(path: &Path) -> std::io::Result<(Vec<u8>, bool)> {
    use std::io::Read as _;
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(FILE_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let more = bytes.len() > FILE_MAX_BYTES;
    bytes.truncate(FILE_MAX_BYTES);
    Ok((bytes, more))
}

/// A repo root the built-in tools are confined to.
#[derive(Debug, Clone)]
pub struct Sandbox {
    root: PathBuf,
    privacy: Option<Arc<PrivacyGuard>>,
    /// Local-only files `read` or `grep` returned content from (shared by clones).
    local_only_read: Arc<Mutex<BTreeSet<String>>>,
    /// Lines (1-based, by root-relative path) that `read` or `grep` returned (shared by clones).
    shown: Arc<Mutex<BTreeMap<String, BTreeSet<usize>>>>,
    /// Where the model runs when it is not on this machine: local-only files are not read.
    remote: Option<String>,
}

impl Sandbox {
    /// `root` must exist; it is canonicalized once here.
    pub fn new(root: &Path) -> anyhow::Result<Self> {
        let root = fsutil::canonicalize(root).map_err(|e| {
            anyhow::anyhow!(
                "cannot open agent root {}: {e}; run from inside a repository",
                root.display()
            )
        })?;
        Ok(Self {
            root,
            privacy: None,
            local_only_read: Arc::default(),
            shown: Arc::default(),
            remote: None,
        })
    }

    /// Record fingerprints of local-only files that `read` and `grep` return.
    pub fn with_privacy(mut self, guard: Option<Arc<PrivacyGuard>>) -> Self {
        self.privacy = guard;
        self
    }

    /// The model these tools feed runs off this machine (`reason`, such as "an Ollama cloud
    /// model"): `read` and `grep` leave local-only files out. `None`: on this machine.
    pub fn with_remote_backend(mut self, reason: Option<&str>) -> Self {
        self.remote = reason.map(str::to_owned);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the model runs, when `rel` is local-only and the model is off this machine.
    fn kept_local(&self, rel: &Path) -> Option<&str> {
        let reason = self.remote.as_deref()?;
        self.privacy
            .as_ref()
            .is_some_and(|g| g.is_local_only(rel))
            .then_some(reason)
    }

    /// Record `text` of `rel` with the guard, if any. A failure is a tool error: content the
    /// guard could not fingerprint must not be handed on.
    fn record(&self, rel: &Path, text: &str) -> Result<(), ToolError> {
        let Some(guard) = &self.privacy else {
            return Ok(());
        };
        let recorded = guard.record_file(rel, text).map_err(|e| {
            ToolError(format!(
                "could not record privacy fingerprints for {}: {e:#}; check the turbid data directory",
                rel.display()
            ))
        })?;
        if recorded {
            self.local_only_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(slashed(rel));
        }
        Ok(())
    }

    /// The lines of `rel` already returned by `read` or `grep`.
    fn shown_lines(&self, rel: &str) -> BTreeSet<usize> {
        self.shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(rel)
            .cloned()
            .unwrap_or_default()
    }

    /// Remember that `lines` of `rel` were returned.
    fn mark_shown(&self, rel: &str, lines: impl IntoIterator<Item = usize>) {
        self.shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(rel.to_owned())
            .or_default()
            .extend(lines);
    }

    /// The local-only files (root-relative) whose content `read` or `grep` returned so far,
    /// by this sandbox or any clone of it. Always empty without a guard.
    pub fn local_only_read(&self) -> Vec<String> {
        self.local_only_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Run built-in tool `name` with its JSON `input`.
    pub fn call(&self, name: &str, input: &Value) -> Result<String, ToolError> {
        let Some(input) = input.as_object() else {
            return err(format!("{name}: input must be a JSON object"));
        };
        match name {
            "read" => self.read(input),
            "grep" => self.grep(input),
            "glob" => self.glob(input),
            "list" => self.list(input),
            other => err(format!(
                "unknown tool {other:?}; available tools are read, grep, glob and list"
            )),
        }
    }

    /// The canonical root-relative form of `path` (relative to the root, or absolute), with
    /// `..` and symlinks resolved: the path privacy labels are matched against. Fails as
    /// `read` would (outside the root, missing, or secret-looking).
    pub fn relative(&self, path: &str) -> Result<PathBuf, ToolError> {
        self.resolve(path).map(|(_, rel)| rel)
    }

    /// Resolve `path` (relative to the root, or absolute) to a canonical path inside the
    /// root plus its root-relative form. Refuses escapes and secret-looking files.
    fn resolve(&self, path: &str) -> Result<(PathBuf, PathBuf), ToolError> {
        let given = Path::new(path);
        let joined = if given.is_absolute() {
            given.to_path_buf()
        } else {
            self.root.join(given)
        };
        let mut lexical = PathBuf::new();
        for c in joined.components() {
            match c {
                std::path::Component::ParentDir => {
                    lexical.pop();
                }
                std::path::Component::CurDir => {}
                other => lexical.push(other),
            }
        }
        if !lexical.starts_with(&self.root) {
            return err(format!(
                "{path} is outside the repository root; use a path inside it"
            ));
        }
        // `notes.md::$DATA` is another name of `notes.md` on Windows, one no rule would match.
        if cfg!(windows)
            && lexical
                .strip_prefix(&self.root)
                .is_ok_and(|r| r.to_string_lossy().contains(':'))
        {
            return err(format!(
                "{path} is not a file path; use a path without a colon"
            ));
        }
        let canonical = match fsutil::canonicalize(&joined) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return err(format!("{path} does not exist; check it with list or glob"));
            }
            Err(e) => return err(format!("cannot open {path}: {e}")),
        };
        let Ok(rel) = canonical.strip_prefix(&self.root) else {
            return err(format!(
                "{path} resolves outside the repository root; use a path inside it"
            ));
        };
        let rel = rel.to_path_buf();
        if is_secret(&rel) {
            return err(format!(
                "{path} looks like a secret or git internals and is never read by local agents"
            ));
        }
        Ok((canonical, rel))
    }

    fn rel_display(&self, abs: &Path) -> Option<String> {
        abs.strip_prefix(&self.root).ok().map(slashed)
    }

    /// Every regular, non-secret file under `start`, honouring `.gitignore`.
    fn walk(&self, start: &Path) -> impl Iterator<Item = (PathBuf, PathBuf)> + '_ {
        ignore::WalkBuilder::new(start)
            .hidden(false)
            .require_git(false)
            .filter_entry(|e| e.file_name() != ".git")
            .max_filesize(Some(FILE_MAX_BYTES as u64))
            .sort_by_file_name(|a, b| a.cmp(b))
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter_map(move |e| {
                let rel = e.path().strip_prefix(&self.root).ok()?.to_path_buf();
                (!is_secret(&rel)).then(|| (e.path().to_path_buf(), rel))
            })
    }

    /// The whole text of `path` for a one-shot summary: the file when it fits `max_bytes`,
    /// else its first third and last two thirds of `max_bytes` with the bytes between left
    /// out (and said so). Same root, privacy and regular-file rules as `read`, any size.
    pub fn read_whole(&self, path: &str, max_bytes: usize) -> Result<String, ToolError> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let (abs, rel) = self.resolve(path)?;
        if let Some(reason) = self.kept_local(&rel) {
            return err(format!(
                "{path} is local-only and the model runs on {reason}; it is not read"
            ));
        }
        let fail = |e: std::io::Error| ToolError(format!("cannot read {path}: {e}"));
        let meta = std::fs::metadata(&abs).map_err(fail)?;
        if !meta.is_file() {
            return err(format!("{path} is not a regular file"));
        }
        let len = meta.len();
        let max = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let mut f = std::fs::File::open(&abs).map_err(fail)?;
        let mut bytes = Vec::new();
        if len <= max {
            (&mut f).take(max).read_to_end(&mut bytes).map_err(fail)?;
        } else {
            let head = max / 3;
            let tail = max - head;
            (&mut f).take(head).read_to_end(&mut bytes).map_err(fail)?;
            bytes.extend_from_slice(
                format!("\n[… {} bytes omitted …]\n", len - head - tail).as_bytes(),
            );
            f.seek(SeekFrom::Start(len - tail)).map_err(fail)?;
            f.take(tail).read_to_end(&mut bytes).map_err(fail)?;
        }
        if is_binary(&bytes) {
            return err(format!(
                "{path} is a binary file and cannot be read as text"
            ));
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        self.record(&rel, &text)?;
        Ok(text)
    }

    fn read(&self, input: &serde_json::Map<String, Value>) -> Result<String, ToolError> {
        let path = str_arg(input, "path", true)?.unwrap_or_default();
        let offset = usize_arg(input, "offset")?.unwrap_or(1).max(1);
        let limit = usize_arg(input, "limit")?
            .unwrap_or(READ_MAX_LINES)
            .clamp(1, READ_MAX_LINES);
        let (abs, rel) = self.resolve(&path)?;
        if abs.is_dir() {
            return err(format!(
                "{path} is a directory; use list to see its entries"
            ));
        }
        if let Some(reason) = self.kept_local(&rel) {
            return err(format!(
                "{path} is local-only and the model runs on {reason}; it is not read"
            ));
        }
        let (bytes, cut) =
            read_capped(&abs).map_err(|e| ToolError(format!("cannot read {path}: {e}")))?;
        if is_binary(&bytes) {
            return err(format!(
                "{path} is a binary file and cannot be read as text"
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if total == 0 {
            return Ok(format!("{path} is empty"));
        }
        self.record(&rel, &text)?;
        if offset > total {
            return err(format!(
                "offset {offset} is past the end of {path}, which has {total} lines"
            ));
        }
        let mut out = String::new();
        let mut last = offset - 1;
        for (i, line) in lines.iter().enumerate().skip(offset - 1).take(limit) {
            let entry = format!("{:>4}\t{line}\n", i + 1);
            if out.len() + entry.len() > READ_MAX_BYTES {
                break;
            }
            out.push_str(&entry);
            last = i + 1;
        }
        if last < offset {
            return err(format!(
                "line {offset} of {path} is longer than 64 KB and cannot be shown"
            ));
        }
        self.mark_shown(&slashed(&rel), offset..=last);
        if cut {
            out.push_str(&format!(
                "[{path} is larger than 8 MB; only its first 8 MB were read]\n"
            ));
        }
        if last < total || offset > 1 {
            out.push_str(&format!(
                "[truncated: showed lines {offset}-{last} of {total}{}]\n",
                if last < total {
                    format!("; call read with offset={} for more", last + 1)
                } else {
                    String::new()
                }
            ));
        }
        Ok(out)
    }

    fn grep(&self, input: &serde_json::Map<String, Value>) -> Result<String, ToolError> {
        let pattern = str_arg(input, "pattern", true)?.unwrap_or_default();
        let re = regex::Regex::new(&pattern)
            .map_err(|e| ToolError(format!("invalid regex {pattern:?}: {e}")))?;
        let start = match str_arg(input, "path", false)? {
            Some(p) if !p.is_empty() => self.resolve(&p)?.0,
            _ => self.root.clone(),
        };
        let filter = match str_arg(input, "glob", false)? {
            Some(g) => Some(compile_glob(&g)?),
            None => None,
        };
        let mut out = String::new();
        let mut printed = 0;
        let mut truncated = false;
        let mut left_out = 0usize;
        for (abs, rel) in self.walk(&start) {
            if filter.as_ref().is_some_and(|m| !m.is_match(&rel)) {
                continue;
            }
            if self.kept_local(&rel).is_some() {
                left_out += 1;
                continue;
            }
            // Larger files are skipped (the walk skips them too, except a file given as the
            // path itself).
            let Ok((bytes, false)) = read_capped(&abs) else {
                continue;
            };
            if is_binary(&bytes) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let rel_str = slashed(&rel);
            let already = self.shown_lines(&rel_str);
            let patterns = definition_patterns(&rel);
            let lines: Vec<&str> = text.lines().collect();
            let mut section = String::new();
            let mut new_lines = Vec::new();
            let mut collapsed = 0;
            let mut last_definition = None;
            for (i, line) in lines.iter().enumerate() {
                if !re.is_match(line) {
                    continue;
                }
                let n = i + 1;
                if already.contains(&n) {
                    collapsed += 1;
                    continue;
                }
                if printed == GREP_MAX_MATCHES {
                    truncated = true;
                    break;
                }
                if new_lines.is_empty() {
                    self.record(&rel, text)?;
                }
                printed += 1;
                new_lines.push(n);
                section.push_str(&format!("  {n}: {}\n", clip(line, 300)));
                if let Some(d) = enclosing_definition(&lines, i, patterns) {
                    if last_definition != Some(d) {
                        section.push_str(&format!(
                            "    in {} (L{})\n",
                            clip_chars(lines[d].trim(), GREP_DEFINITION_MAX_CHARS),
                            d + 1
                        ));
                    }
                    last_definition = Some(d);
                }
            }
            if !section.is_empty() || collapsed > 0 {
                out.push_str(&format!("{rel_str}:\n{section}"));
                if collapsed > 0 {
                    out.push_str(&format!(
                        "  ({collapsed} more matches on lines already shown)\n"
                    ));
                }
            }
            self.mark_shown(&rel_str, new_lines);
            if truncated {
                break;
            }
        }
        if left_out > 0
            && let Some(reason) = self.remote.as_deref()
        {
            let files = if left_out == 1 { "file" } else { "files" };
            out.push_str(&format!(
                "({left_out} local-only {files} left out: the model runs on {reason})\n"
            ));
        }
        if out.is_empty() {
            return Ok(format!("no matches for {pattern:?}"));
        }
        if truncated {
            out.push_str(&format!(
                "[truncated at {GREP_MAX_MATCHES} matches; narrow the pattern, path or glob]\n"
            ));
        }
        Ok(out)
    }

    fn glob(&self, input: &serde_json::Map<String, Value>) -> Result<String, ToolError> {
        let pattern = str_arg(input, "pattern", true)?.unwrap_or_default();
        let matcher = compile_glob(&pattern)?;
        let mut paths: Vec<String> = self
            .walk(&self.root)
            .filter(|(_, rel)| matcher.is_match(rel))
            .map(|(_, rel)| slashed(&rel))
            .collect();
        if paths.is_empty() {
            return Ok(format!("no paths match {pattern:?}"));
        }
        paths.sort();
        let total = paths.len();
        paths.truncate(GLOB_MAX_PATHS);
        let mut text = paths.join("\n");
        text.push('\n');
        if total > GLOB_MAX_PATHS {
            text.push_str(&format!(
                "[truncated: showed {GLOB_MAX_PATHS} of {total} paths; use a narrower pattern]\n"
            ));
        }
        Ok(text)
    }

    fn list(&self, input: &serde_json::Map<String, Value>) -> Result<String, ToolError> {
        let path = str_arg(input, "path", false)?.unwrap_or_default();
        let dir = if path.is_empty() || path == "." {
            self.root.clone()
        } else {
            self.resolve(&path)?.0
        };
        if !dir.is_dir() {
            return err(format!("{path} is not a directory; use read for files"));
        }
        let entries =
            std::fs::read_dir(&dir).map_err(|e| ToolError(format!("cannot list {path}: {e}")))?;
        let mut names = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let abs = entry.path();
            let Some(rel) = self.rel_display(&abs) else {
                continue;
            };
            if is_secret(Path::new(&rel)) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                names.push(format!("{name}/"));
            } else {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Ok("(empty directory)".to_owned());
        }
        names.sort();
        let mut text = names.join("\n");
        text.push('\n');
        Ok(text)
    }
}

fn str_arg(
    input: &serde_json::Map<String, Value>,
    key: &str,
    required: bool,
) -> Result<Option<String>, ToolError> {
    match input.get(key) {
        Some(Value::String(s)) => Ok(Some(s.clone())),
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => err(format!("missing required string field {key:?}")),
        Some(_) => err(format!("field {key:?} must be a string")),
    }
}

fn usize_arg(
    input: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| ToolError(format!("field {key:?} must be a positive integer"))),
    }
}

fn compile_glob(pattern: &str) -> Result<globset::GlobMatcher, ToolError> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| ToolError(format!("invalid glob {pattern:?}: {e}")))
}

/// Languages whose definition lines `grep` recognises, by file extension.
#[derive(Clone, Copy)]
enum Lang {
    Rust,
    Python,
    Script,
    Go,
    CLike,
}

impl Lang {
    const ALL: [Lang; 5] = [
        Lang::Rust,
        Lang::Python,
        Lang::Script,
        Lang::Go,
        Lang::CLike,
    ];

    fn of(rel: &Path) -> Option<Self> {
        let ext = rel.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "rs" => Lang::Rust,
            "py" | "pyi" => Lang::Python,
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang::Script,
            "go" => Lang::Go,
            "java" | "cs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Lang::CLike,
            _ => return None,
        })
    }

    /// Regexes a definition line of this language matches.
    fn sources(self) -> &'static [&'static str] {
        match self {
            Lang::Rust => &[
                r"^\s*(pub(\(.*?\))?\s+)?(async\s+)?(unsafe\s+)?(fn|struct|enum|trait|impl|mod)\b",
            ],
            Lang::Python => &[r"^\s*(async\s+)?(def|class)\s"],
            Lang::Script => &[
                r"^\s*(export\s+)?(default\s+)?(async\s+)?(function|class|interface|type|enum)\b",
                r"^\s*(export\s+)?(const|let)\s+\w+\s*=\s*(async\s*)?(\(|function)",
            ],
            Lang::Go => &[r"^func\b|^type\s+\w+\s+(struct|interface)"],
            Lang::CLike => &[
                r"^\s*((public|private|protected|static|internal|virtual|override|final|abstract)\s+)*[\w<>\[\],\s\*&:]+\s+\w+\s*\([^;]*$",
                r"^\s*((public|private|protected|static|internal|abstract|final|sealed|partial)\s+)*(class|struct|interface|enum|namespace)\s+\w+",
            ],
        }
    }
}

/// Compiled definition regexes, indexed like [`Lang::ALL`].
static DEFINITION_PATTERNS: LazyLock<Vec<Vec<regex::Regex>>> = LazyLock::new(|| {
    Lang::ALL
        .iter()
        .map(|l| {
            l.sources()
                .iter()
                .filter_map(|p| regex::Regex::new(p).ok())
                .collect()
        })
        .collect()
});

/// The definition regexes for `rel`'s language; empty for an unknown extension.
fn definition_patterns(rel: &Path) -> &'static [regex::Regex] {
    Lang::of(rel)
        .and_then(|l| DEFINITION_PATTERNS.get(l as usize))
        .map_or(&[], Vec::as_slice)
}

/// Leading keywords of statements the C-like signature regex would otherwise take for a
/// definition (`else if (x)`, `return f(`).
const STATEMENT_KEYWORDS: &[&str] = &[
    "if", "else", "while", "for", "foreach", "switch", "return", "catch", "do", "new", "case",
    "throw", "using", "lock", "await", "yield", "delete", "sizeof",
];

/// Indentation width of `line`, a tab counting as four columns.
fn indent(line: &str) -> usize {
    line.chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

/// Index of the definition enclosing `lines[at]`: the nearest line above it, at most
/// [`GREP_DEFINITION_SCAN_LINES`] up, that matches `patterns` and is less indented than
/// every non-blank line between it and the match. A line opening with `)`, `]` or `{` (the
/// tail of a multi-line signature or a brace on its own line) does not count as a line in
/// between.
fn enclosing_definition(lines: &[&str], at: usize, patterns: &[regex::Regex]) -> Option<usize> {
    if patterns.is_empty() {
        return None;
    }
    let mut limit = indent(lines.get(at)?);
    for j in (at.saturating_sub(GREP_DEFINITION_SCAN_LINES)..at).rev() {
        let line = lines[j];
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let width = indent(line);
        if width >= limit {
            continue;
        }
        let first_word = trimmed
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or_default();
        if !STATEMENT_KEYWORDS.contains(&first_word) && patterns.iter().any(|p| p.is_match(line)) {
            return Some(j);
        }
        if !trimmed.starts_with([')', ']', '{']) {
            limit = width;
        }
    }
    None
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

fn clip(line: &str, max: usize) -> String {
    if line.len() <= max {
        return line.to_owned();
    }
    let mut end = max;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

/// `line` cut to at most `max` characters, with `…` when cut.
fn clip_chars(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use turbid_core::privacy::FingerprintStore;

    fn repo() -> (tempfile::TempDir, Sandbox) {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        fs::create_dir_all(r.join("src/nested")).unwrap();
        fs::write(r.join("src/main.rs"), "fn main() {\n    hello();\n}\n").unwrap();
        fs::write(
            r.join("src/nested/lib.rs"),
            "pub fn hello() {}\n// hello again\n",
        )
        .unwrap();
        fs::write(r.join("README.md"), "# demo\nsay hello\n").unwrap();
        fs::write(r.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(r.join("target")).unwrap();
        fs::write(r.join("target/out.rs"), "hello from build output\n").unwrap();
        fs::write(r.join(".env"), "TOKEN=hello-secret\n").unwrap();
        fs::write(r.join("server.pem"), "hello pem\n").unwrap();
        fs::create_dir_all(r.join(".git")).unwrap();
        fs::write(r.join(".git/config"), "hello git\n").unwrap();
        let sb = Sandbox::new(r).unwrap();
        (dir, sb)
    }

    #[cfg(unix)]
    #[test]
    fn read_refuses_a_fifo_and_grep_skips_it_without_blocking() {
        let (dir, sb) = repo();
        let fifo = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let e = sb.call("read", &json!({"path": "pipe"})).unwrap_err();
        assert!(e.0.contains("not a regular file"), "{}", e.0);
        let out = sb.call("grep", &json!({"pattern": "hello"})).unwrap();
        assert!(out.contains("src/main.rs"), "{out}");
    }

    #[test]
    fn read_and_grep_never_load_more_than_the_file_cap() {
        let (dir, sb) = repo();
        let line = "needle in a very large generated file\n";
        let big = line.repeat(FILE_MAX_BYTES / line.len() + 1000);
        assert!(big.len() as u64 > FILE_MAX_BYTES as u64);
        fs::write(dir.path().join("big.txt"), &big).unwrap();
        let out = sb.call("read", &json!({"path": "big.txt"})).unwrap();
        assert!(out.contains("needle"), "{out}");
        assert!(out.contains("only its first 8 MB were read"), "{out}");
        let out = sb
            .call("grep", &json!({"pattern": "needle", "path": "big.txt"}))
            .unwrap();
        assert!(!out.contains("big.txt:"), "{out}");
    }

    #[test]
    fn definitions_exist_for_every_builtin() {
        for name in BUILTIN_TOOLS {
            let d = definition(name).unwrap();
            assert_eq!(d["name"], *name);
            assert!(d["description"].as_str().unwrap().len() > 10);
            assert_eq!(d["input_schema"]["type"], "object");
        }
        assert!(definition("write").is_none());
    }

    #[test]
    fn read_numbers_lines() {
        let (_d, sb) = repo();
        let out = sb.call("read", &json!({"path": "src/main.rs"})).unwrap();
        assert!(out.contains("   1\tfn main() {"), "{out}");
        assert!(out.contains("   2\t    hello();"), "{out}");
    }

    #[test]
    fn read_honours_offset_and_limit() {
        let (_d, sb) = repo();
        let out = sb
            .call(
                "read",
                &json!({"path": "src/main.rs", "offset": 2, "limit": 1}),
            )
            .unwrap();
        assert!(out.contains("   2\t    hello();"), "{out}");
        assert!(!out.contains("fn main"), "{out}");
        assert!(out.contains("truncated"), "{out}");
    }

    #[test]
    fn read_caps_lines_and_notes_truncation() {
        let (d, sb) = repo();
        let body: String = (1..=1000).map(|i| format!("line {i}\n")).collect();
        fs::write(d.path().join("big.txt"), body).unwrap();
        let out = sb.call("read", &json!({"path": "big.txt"})).unwrap();
        assert!(out.contains(" 400\tline 400"), "{out}");
        assert!(!out.contains("line 401"));
        assert!(out.contains("truncated"));
    }

    #[test]
    fn read_caps_bytes() {
        let (d, sb) = repo();
        let line = "x".repeat(1000);
        let body: String = (0..300).map(|_| format!("{line}\n")).collect();
        fs::write(d.path().join("wide.txt"), body).unwrap();
        let out = sb.call("read", &json!({"path": "wide.txt"})).unwrap();
        assert!(out.len() <= READ_MAX_BYTES + 200, "{}", out.len());
        assert!(out.contains("truncated"));
    }

    #[test]
    fn read_refuses_escape_and_secrets() {
        let (_d, sb) = repo();
        for p in [
            "../etc/passwd",
            "/etc/passwd",
            ".env",
            "server.pem",
            ".git/config",
        ] {
            let e = sb.call("read", &json!({"path": p})).unwrap_err();
            assert!(!e.0.is_empty(), "{p}");
        }
        let e = sb.call("read", &json!({"path": ".env"})).unwrap_err();
        assert!(e.0.contains("secret"), "{e}");
        let e = sb.call("read", &json!({"path": "../x"})).unwrap_err();
        assert!(e.0.contains("outside"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn read_refuses_symlink_out_of_root() {
        let (d, sb) = repo();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "nope\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), d.path().join("link.txt"))
            .unwrap();
        let e = sb.call("read", &json!({"path": "link.txt"})).unwrap_err();
        assert!(e.0.contains("outside"), "{e}");
    }

    #[test]
    fn secret_names_are_recognized() {
        for p in [
            ".env",
            ".env.local",
            "a/b/key.pem",
            "tls.key",
            "id_rsa",
            "id_rsa.pub",
            "id_ed25519",
            "aws_credentials.json",
            ".git/HEAD",
            "id_ecdsa",
            "id_dsa.pub",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".pgpass",
            "certs/client.p12",
            "certs/client.PFX",
            "vault.kdbx",
            "infra/terraform.tfstate",
            "infra/terraform.tfstate.backup",
            "home/.ssh/config",
            "home/.ssh/known_hosts",
        ] {
            assert!(is_secret(Path::new(p)), "{p}");
        }
        for p in [
            "src/main.rs",
            "keyboard.rs",
            "docs/env.md",
            ".github/ci.yml",
        ] {
            assert!(!is_secret(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn bad_input_is_an_error() {
        let (_d, sb) = repo();
        assert!(sb.call("read", &json!({})).is_err());
        assert!(sb.call("read", &json!({"path": 3})).is_err());
        assert!(sb.call("grep", &json!({"pattern": "("})).is_err());
        assert!(sb.call("nope", &json!({})).is_err());
        assert!(sb.call("read", &json!({"path": "missing.rs"})).is_err());
    }

    #[test]
    fn grep_honours_gitignore_and_skips_secrets() {
        let (_d, sb) = repo();
        let out = sb.call("grep", &json!({"pattern": "hello"})).unwrap();
        assert!(out.contains("src/main.rs:\n  2:     hello();\n"), "{out}");
        assert!(
            out.contains("src/nested/lib.rs:\n  1: pub fn hello() {}\n"),
            "{out}"
        );
        assert!(out.contains("README.md:\n  2: say hello\n"), "{out}");
        assert!(!out.contains("target/"), "{out}");
        assert!(!out.contains(".env"), "{out}");
        assert!(!out.contains("pem"), "{out}");
        assert!(!out.contains(".git/"), "{out}");
    }

    #[test]
    fn grep_filters_by_path_and_glob() {
        let (_d, sb) = repo();
        let out = sb
            .call("grep", &json!({"pattern": "hello", "path": "src/nested"}))
            .unwrap();
        assert!(out.contains("src/nested/lib.rs:\n"), "{out}");
        assert!(out.contains("\n  2: // hello again\n"), "{out}");
        assert!(!out.contains("main.rs"), "{out}");
        let out = sb
            .call("grep", &json!({"pattern": "hello", "glob": "*.md"}))
            .unwrap();
        assert!(out.contains("README.md"), "{out}");
        assert!(!out.contains(".rs"), "{out}");
    }

    #[test]
    fn grep_caps_matches() {
        let (d, sb) = repo();
        let body: String = (0..500).map(|i| format!("needle {i}\n")).collect();
        fs::write(d.path().join("many.txt"), body).unwrap();
        let out = sb.call("grep", &json!({"pattern": "needle"})).unwrap();
        assert_eq!(printed_lines(&out).len(), 200, "{out}");
        assert!(out.contains("truncated"), "{out}");
        // The cap counts printed matches only: the 200 already shown collapse into a count
        // and the next 200 are printed.
        let out = sb.call("grep", &json!({"pattern": "needle"})).unwrap();
        let printed = printed_lines(&out);
        assert_eq!(printed.len(), 200, "{out}");
        assert_eq!(printed[0], "  201: needle 200", "{out}");
        assert!(
            out.contains("  (200 more matches on lines already shown)"),
            "{out}"
        );
        assert!(out.contains("truncated"), "{out}");
    }

    /// The `  <n>: <text>` match lines of a grep answer.
    fn printed_lines(out: &str) -> Vec<&str> {
        out.lines()
            .filter(|l| {
                l.strip_prefix("  ")
                    .and_then(|r| r.split_once(": "))
                    .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
            })
            .collect()
    }

    #[test]
    fn grep_groups_by_file_and_names_the_enclosing_definition() {
        let (_d, sb) = repo();
        let out = sb.call("grep", &json!({"pattern": "hello"})).unwrap();
        assert_eq!(
            out,
            "README.md:\n  2: say hello\n\
             src/main.rs:\n  2:     hello();\n    in fn main() { (L1)\n\
             src/nested/lib.rs:\n  1: pub fn hello() {}\n  2: // hello again\n",
        );
    }

    #[test]
    fn grep_names_the_innermost_rust_definition() {
        let (d, sb) = repo();
        fs::write(
            d.path().join("nest.rs"),
            "mod outer {\n\
             \x20   pub struct S;\n\
             \n\
             \x20   impl S {\n\
             \x20       pub fn method(&self) {\n\
             \x20           let needle = 1;\n\
             \x20           needle + 1;\n\
             \x20       }\n\
             \n\
             \x20       fn other() {\n\
             \x20           needle();\n\
             \x20       }\n\
             \x20   }\n\
             \x20   const NEEDLE_AT_MOD: u8 = 0; // needle\n\
             }\n\
             \n\
             pub(crate) async fn top(\n\
             \x20   a: u8,\n\
             ) -> u8 {\n\
             \x20   needle\n\
             }\n\
             static AFTER: u8 = needle;\n",
        )
        .unwrap();
        let out = sb
            .call("grep", &json!({"pattern": "needle", "glob": "nest.rs"}))
            .unwrap();
        assert_eq!(
            out,
            "nest.rs:\n\
             \x20 6:             let needle = 1;\n\
             \x20   in pub fn method(&self) { (L5)\n\
             \x20 7:             needle + 1;\n\
             \x20 11:             needle();\n\
             \x20   in fn other() { (L10)\n\
             \x20 14:     const NEEDLE_AT_MOD: u8 = 0; // needle\n\
             \x20   in mod outer { (L1)\n\
             \x20 20:     needle\n\
             \x20   in pub(crate) async fn top( (L17)\n\
             \x20 22: static AFTER: u8 = needle;\n",
        );
    }

    #[test]
    fn grep_names_the_innermost_python_definition() {
        let (d, sb) = repo();
        fs::write(
            d.path().join("nest.py"),
            "class Outer:\n\
             \x20   def method(self):\n\
             \x20       def inner():\n\
             \x20           return needle\n\
             \x20       return needle\n\
             \n\
             x = 1\n\
             if x:\n\
             \x20   needle = 2\n\
             \n\
             async def free():\n\
             \x20   y = needle\n",
        )
        .unwrap();
        let out = sb
            .call("grep", &json!({"pattern": "needle", "glob": "*.py"}))
            .unwrap();
        assert_eq!(
            out,
            "nest.py:\n\
             \x20 4:             return needle\n\
             \x20   in def inner(): (L3)\n\
             \x20 5:         return needle\n\
             \x20   in def method(self): (L2)\n\
             \x20 9:     needle = 2\n\
             \x20 12:     y = needle\n\
             \x20   in async def free(): (L11)\n",
        );
    }

    #[test]
    fn grep_names_definitions_in_other_languages() {
        let (d, sb) = repo();
        let files = [
            (
                "a.ts",
                "export function run() {\n  needle;\n}\n",
                "export function run() { (L1)",
            ),
            (
                "b.js",
                "const go = async (x) => {\n  needle(x);\n};\n",
                "const go = async (x) => { (L1)",
            ),
            ("c.go", "func Run() {\n\tneedle()\n}\n", "func Run() { (L1)"),
            (
                "D.java",
                "public class D {\n    public void run() {\n        if (x) {\n            needle();\n        }\n    }\n}\n",
                "public void run() { (L2)",
            ),
            (
                "e.cs",
                "namespace N\n{\n    class E\n    {\n        needle;\n    }\n}\n",
                "class E (L3)",
            ),
            (
                "f.c",
                "static int f(int a)\n{\n    return needle;\n}\n",
                "static int f(int a) (L1)",
            ),
        ];
        for (name, body, _) in files {
            fs::write(d.path().join(name), body).unwrap();
        }
        fs::write(d.path().join("g.txt"), "fn f() {\n    needle\n}\n").unwrap();
        for (name, _, def) in files {
            let out = sb
                .call("grep", &json!({"pattern": "needle", "glob": name}))
                .unwrap();
            assert!(out.contains(&format!("    in {def}\n")), "{name}: {out}");
        }
        let out = sb
            .call("grep", &json!({"pattern": "needle", "glob": "g.txt"}))
            .unwrap();
        assert_eq!(
            out, "g.txt:\n  2:     needle\n",
            "unknown extensions get no `in` lines"
        );
    }

    #[test]
    fn grep_clips_long_definition_lines_and_scans_at_most_400_lines_up() {
        let (d, sb) = repo();
        let long = format!("fn long_{}() {{\n    needle\n}}\n", "x".repeat(200));
        fs::write(d.path().join("long.rs"), long).unwrap();
        let out = sb
            .call("grep", &json!({"pattern": "needle", "glob": "long.rs"}))
            .unwrap();
        let in_line = out.lines().find(|l| l.starts_with("    in ")).unwrap();
        let shown = in_line
            .strip_prefix("    in ")
            .and_then(|r| r.strip_suffix(" (L1)"))
            .unwrap();
        assert_eq!(
            shown.chars().count(),
            121,
            "120 chars plus an ellipsis: {out}"
        );
        assert!(shown.ends_with('…'), "{out}");

        let far: String = std::iter::once("fn far() {\n".to_owned())
            .chain((0..400).map(|i| format!("    let x{i} = {i};\n")))
            .chain(["    needle\n}\n".to_owned()])
            .collect();
        fs::write(d.path().join("far.rs"), far).unwrap();
        let out = sb
            .call("grep", &json!({"pattern": "needle", "glob": "far.rs"}))
            .unwrap();
        assert_eq!(out, "far.rs:\n  402:     needle\n", "{out}");
    }

    #[test]
    fn grep_collapses_lines_an_earlier_read_or_grep_returned() {
        let (_d, sb) = repo();
        sb.call(
            "read",
            &json!({"path": "src/main.rs", "offset": 2, "limit": 1}),
        )
        .unwrap();
        let out = sb.call("grep", &json!({"pattern": "hello|main"})).unwrap();
        assert!(
            out.contains(
                "src/main.rs:\n  1: fn main() {\n  (1 more matches on lines already shown)\n"
            ),
            "{out}"
        );
        // A clone shares what was shown, and a second grep collapses every line of the first.
        let again = sb
            .clone()
            .call("grep", &json!({"pattern": "hello|main"}))
            .unwrap();
        assert_eq!(
            again,
            "README.md:\n  (1 more matches on lines already shown)\n\
             src/main.rs:\n  (2 more matches on lines already shown)\n\
             src/nested/lib.rs:\n  (2 more matches on lines already shown)\n",
        );
        // A fresh sandbox (a new agent run) starts with nothing shown.
        let fresh = Sandbox::new(sb.root()).unwrap();
        let out = fresh.call("grep", &json!({"pattern": "hello"})).unwrap();
        assert_eq!(printed_lines(&out).len(), 4, "{out}");
    }

    #[test]
    fn definition_patterns_all_compile() {
        for (ext, n) in [("rs", 1), ("py", 1), ("ts", 2), ("go", 1), ("cpp", 2)] {
            assert_eq!(
                definition_patterns(Path::new(&format!("x.{ext}"))).len(),
                n,
                "{ext}"
            );
        }
        assert!(definition_patterns(Path::new("x.md")).is_empty());
    }

    #[test]
    fn grep_description_mentions_the_collapse() {
        let d = definition("grep").unwrap();
        let text = d["description"].as_str().unwrap();
        assert!(text.contains("already returned"), "{text}");
        assert!(text.contains("enclosing definition"), "{text}");
    }

    #[test]
    fn grep_reports_no_matches() {
        let (_d, sb) = repo();
        let out = sb.call("grep", &json!({"pattern": "zzz_absent"})).unwrap();
        assert!(out.contains("no matches"), "{out}");
    }

    #[test]
    fn glob_lists_matching_paths() {
        let (_d, sb) = repo();
        let out = sb.call("glob", &json!({"pattern": "**/*.rs"})).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["src/main.rs", "src/nested/lib.rs"], "{out}");
        let e = sb.call("glob", &json!({"pattern": "a[" })).unwrap_err();
        assert!(!e.0.is_empty());
    }

    #[test]
    fn list_one_level_with_dir_suffix() {
        let (_d, sb) = repo();
        let out = sb.call("list", &json!({})).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.contains(&"src/"), "{out}");
        assert!(lines.contains(&"README.md"), "{out}");
        assert!(!lines.contains(&".git/"), "{out}");
        assert!(!lines.contains(&".env"), "{out}");
        assert!(!lines.iter().any(|l| l.contains("main.rs")), "{out}");
        let out = sb.call("list", &json!({"path": "src"})).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["main.rs", "nested/"], "{out}");
        assert!(sb.call("list", &json!({"path": ".."})).is_err());
    }

    const SECRET: &str = "The production database password is rotated every Thursday by the \
        platform team and stored in the hardware module next to the signing keys for the \
        payments service, which only two people may open.";

    fn guarded() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Sandbox,
        Arc<PrivacyGuard>,
    ) {
        let (d, _) = repo();
        fs::create_dir_all(d.path().join("secrets")).unwrap();
        fs::write(d.path().join("secrets/db.md"), format!("{SECRET}\n")).unwrap();
        fs::write(
            d.path().join("notes.md"),
            "Public notes about the build: run cargo test before every push and keep the changelog current please.\n",
        )
        .unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = FingerprintStore::open(&data.path().join("fingerprints.db")).unwrap();
        let guard = Arc::new(PrivacyGuard::new(vec!["secrets/**".into()], store));
        let sb = Sandbox::new(d.path())
            .unwrap()
            .with_privacy(Some(guard.clone()));
        (d, data, sb, guard)
    }

    #[test]
    fn read_whole_returns_the_whole_file_or_its_head_and_tail() {
        let (d, _) = repo();
        let log: String = (1..=2000).map(|i| format!("line {i}\n")).collect();
        fs::write(d.path().join("big.log"), &log).unwrap();
        let sb = Sandbox::new(d.path()).unwrap();
        let all = sb.read_whole("big.log", 1 << 20).unwrap();
        assert_eq!(all, log);
        let cut = sb.read_whole("big.log", 3000).unwrap();
        assert!(cut.starts_with("line 1\n"), "{cut}");
        assert!(cut.ends_with("line 2000\n"), "{cut}");
        assert!(cut.contains("bytes omitted"), "{cut}");
        assert!(cut.len() < 3100, "{}", cut.len());
        assert!(sb.read_whole("src", 100).is_err());
        assert!(sb.read_whole("../etc/passwd", 100).is_err());
    }

    #[test]
    fn read_whole_keeps_local_only_files_from_a_model_off_the_machine() {
        let (_d, _data, sb, guard) = guarded();
        let off = sb
            .clone()
            .with_remote_backend(Some("a backend on another host"));
        assert!(off.read_whole("secrets/db.md", 1 << 20).is_err());
        assert_eq!(guard.store().contains(SECRET).unwrap(), None);
        // On the machine it is read and its fingerprints recorded.
        assert!(
            sb.read_whole("secrets/db.md", 1 << 20)
                .unwrap()
                .contains("Thursday")
        );
        assert_eq!(
            guard.store().contains(SECRET).unwrap().as_deref(),
            Some("secrets/db.md")
        );
    }

    #[test]
    fn a_model_off_the_machine_never_gets_local_only_files() {
        let (_d, _data, sb, guard) = guarded();
        let sb = sb.with_remote_backend(Some("an Ollama cloud model"));
        let e = sb
            .call("read", &json!({"path": "secrets/db.md"}))
            .unwrap_err();
        assert!(
            e.0.contains("secrets/db.md is local-only and the model runs on an Ollama cloud model"),
            "{}",
            e.0
        );
        let out = sb.call("grep", &json!({"pattern": "signing"})).unwrap();
        assert!(!out.contains("hardware module"), "{out}");
        assert!(
            out.contains("1 local-only file left out: the model runs on an Ollama cloud model"),
            "{out}"
        );
        assert_eq!(guard.store().contains(SECRET).unwrap(), None);
        // Other files still work.
        assert!(
            sb.call("read", &json!({"path": "notes.md"}))
                .unwrap()
                .contains("Public notes")
        );
        // On the machine: read as before.
        let sb = sb.with_remote_backend(None);
        assert!(sb.call("read", &json!({"path": "secrets/db.md"})).is_ok());
    }

    #[test]
    fn reading_a_local_only_file_records_its_fingerprints() {
        let (_d, _data, sb, guard) = guarded();
        let out = sb.call("read", &json!({"path": "notes.md"})).unwrap();
        assert!(out.contains("Public notes"), "{out}");
        assert_eq!(guard.store().contains(SECRET).unwrap(), None);
        assert_eq!(
            guard
                .store()
                .contains("Public notes about the build: run cargo test before every push and keep the changelog current please.")
                .unwrap(),
            None,
            "files outside the labels are not recorded"
        );

        let out = sb.call("read", &json!({"path": "secrets/db.md"})).unwrap();
        assert!(out.contains("Thursday"), "{out}");
        let body = format!("Claude, look at this: {SECRET}");
        assert_eq!(
            guard.store().contains(&body).unwrap().as_deref(),
            Some("secrets/db.md")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_local_only_file_read_by_another_path_is_recorded_by_its_canonical_path() {
        for spelling in ["dotdot", "absolute", "symlink", "grep-symlink"] {
            let (d, _data, sb, guard) = guarded();
            std::os::unix::fs::symlink(d.path().join("secrets"), d.path().join("src/linked"))
                .unwrap();
            let absolute = d.path().join("secrets/db.md").display().to_string();
            let path = match spelling {
                "dotdot" => "src/../secrets/db.md".to_owned(),
                "absolute" => absolute,
                _ => "src/linked/db.md".to_owned(),
            };
            assert_eq!(
                sb.relative(&path).unwrap(),
                Path::new("secrets/db.md"),
                "{path}"
            );
            let out = if spelling == "grep-symlink" {
                sb.call(
                    "grep",
                    &json!({"pattern": "Thursday", "path": "src/linked"}),
                )
                .unwrap()
            } else {
                sb.call("read", &json!({"path": path})).unwrap()
            };
            assert!(out.contains("Thursday"), "{spelling}: {out}");
            assert_eq!(
                guard.store().contains(SECRET).unwrap().as_deref(),
                Some("secrets/db.md"),
                "{spelling}"
            );
        }
    }

    #[test]
    fn grep_hits_in_a_local_only_file_record_its_fingerprints() {
        let (_d, _data, sb, guard) = guarded();
        let out = sb.call("grep", &json!({"pattern": "Thursday"})).unwrap();
        assert!(out.contains("secrets/db.md:\n  1: "), "{out}");
        assert_eq!(
            guard.store().contains(SECRET).unwrap().as_deref(),
            Some("secrets/db.md")
        );
    }

    #[test]
    fn grep_without_hits_in_a_local_only_file_records_nothing() {
        let (_d, _data, sb, guard) = guarded();
        let out = sb.call("grep", &json!({"pattern": "changelog"})).unwrap();
        assert!(out.contains("notes.md:\n  1: "), "{out}");
        assert_eq!(guard.store().contains(SECRET).unwrap(), None);
    }

    #[test]
    fn without_a_guard_nothing_is_recorded() {
        let (d, data, _sb, guard) = guarded();
        let plain = Sandbox::new(d.path()).unwrap();
        plain
            .call("read", &json!({"path": "secrets/db.md"}))
            .unwrap();
        assert_eq!(guard.store().contains(SECRET).unwrap(), None);
        drop(data);
    }

    #[test]
    fn vault_notes_are_recorded_only_when_a_vault_label_matches() {
        let data = tempfile::tempdir().unwrap();
        let store = FingerprintStore::open(&data.path().join("fp.db")).unwrap();
        let guard = PrivacyGuard::new(vec!["vault:private/**".into(), "tag:secret".into()], store);
        assert!(!guard.record_vault_note("public/a.md", &[], SECRET).unwrap());
        assert_eq!(guard.store().contains(SECRET).unwrap(), None);
        assert!(
            guard
                .record_vault_note("private/a.md", &[], SECRET)
                .unwrap()
        );
        assert_eq!(
            guard.store().contains(SECRET).unwrap().as_deref(),
            Some("vault:private/a.md")
        );
        assert!(
            guard
                .record_vault_note("x.md", &["#Secret".into()], "short")
                .unwrap()
        );
        assert!(guard.has_vault_labels());
        let files_only = PrivacyGuard::new(
            vec!["secrets/**".into()],
            FingerprintStore::open(&data.path().join("fp2.db")).unwrap(),
        );
        assert!(!files_only.has_vault_labels());
    }

    #[test]
    fn the_store_lives_in_the_data_dir() {
        let paths = turbid_core::paths::Paths::under(PathBuf::from("/h"));
        assert_eq!(
            PrivacyGuard::store_path(&paths),
            PathBuf::from("/h/data/fingerprints.db")
        );
    }
}
