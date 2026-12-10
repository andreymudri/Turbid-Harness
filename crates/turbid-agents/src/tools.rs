//! Read-only tools for local agents, sandboxed to a repo root (ADR-016).
//!
//! Every path is resolved against the root and canonicalized; anything that lands outside it
//! (including through a symlink) is refused, and so are secret-looking files.

use serde_json::{Value, json};
use std::fmt;
use std::path::{Path, PathBuf};

/// Names of the built-in tools, in the order they are offered to the model.
pub const BUILTIN_TOOLS: &[&str] = &["read", "grep", "glob", "list"];

/// Most lines `read` returns in one call.
pub const READ_MAX_LINES: usize = 400;
/// Most bytes `read` returns in one call.
pub const READ_MAX_BYTES: usize = 64 * 1024;
/// Most matches `grep` returns.
pub const GREP_MAX_MATCHES: usize = 200;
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
             case-insensitive). Honours .gitignore. Returns `path:line: text`, at most 200 matches.",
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
/// `id_rsa*`, `id_ed25519*`, `*credentials*` and anything inside `.git/`.
pub fn is_secret(rel: &Path) -> bool {
    if rel.components().any(|c| c.as_os_str() == ".git") {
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
        || name.contains("credentials")
}

/// A repo root the built-in tools are confined to.
#[derive(Debug, Clone)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// `root` must exist; it is canonicalized once here.
    pub fn new(root: &Path) -> anyhow::Result<Self> {
        let root = root.canonicalize().map_err(|e| {
            anyhow::anyhow!(
                "cannot open agent root {}: {e}; run from inside a repository",
                root.display()
            )
        })?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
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
        let canonical = match joined.canonicalize() {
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
        abs.strip_prefix(&self.root)
            .ok()
            .map(|r| r.to_string_lossy().into_owned())
    }

    /// Every regular, non-secret file under `start`, honouring `.gitignore`.
    fn walk(&self, start: &Path) -> impl Iterator<Item = (PathBuf, PathBuf)> + '_ {
        ignore::WalkBuilder::new(start)
            .hidden(false)
            .require_git(false)
            .filter_entry(|e| e.file_name() != ".git")
            .sort_by_file_name(|a, b| a.cmp(b))
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter_map(move |e| {
                let rel = e.path().strip_prefix(&self.root).ok()?.to_path_buf();
                (!is_secret(&rel)).then(|| (e.path().to_path_buf(), rel))
            })
    }

    fn read(&self, input: &serde_json::Map<String, Value>) -> Result<String, ToolError> {
        let path = str_arg(input, "path", true)?.unwrap_or_default();
        let offset = usize_arg(input, "offset")?.unwrap_or(1).max(1);
        let limit = usize_arg(input, "limit")?
            .unwrap_or(READ_MAX_LINES)
            .clamp(1, READ_MAX_LINES);
        let (abs, _) = self.resolve(&path)?;
        if abs.is_dir() {
            return err(format!(
                "{path} is a directory; use list to see its entries"
            ));
        }
        let bytes =
            std::fs::read(&abs).map_err(|e| ToolError(format!("cannot read {path}: {e}")))?;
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
        let mut out = Vec::new();
        let mut truncated = false;
        'files: for (abs, rel) in self.walk(&start) {
            if filter.as_ref().is_some_and(|m| !m.is_match(&rel)) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&abs) else {
                continue;
            };
            if is_binary(&bytes) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    if out.len() == GREP_MAX_MATCHES {
                        truncated = true;
                        break 'files;
                    }
                    out.push(format!(
                        "{}:{}: {}",
                        rel.to_string_lossy(),
                        i + 1,
                        clip(line, 300)
                    ));
                }
            }
        }
        if out.is_empty() {
            return Ok(format!("no matches for {pattern:?}"));
        }
        let mut text = out.join("\n");
        text.push('\n');
        if truncated {
            text.push_str(&format!(
                "[truncated at {GREP_MAX_MATCHES} matches; narrow the pattern, path or glob]\n"
            ));
        }
        Ok(text)
    }

    fn glob(&self, input: &serde_json::Map<String, Value>) -> Result<String, ToolError> {
        let pattern = str_arg(input, "pattern", true)?.unwrap_or_default();
        let matcher = compile_glob(&pattern)?;
        let mut paths: Vec<String> = self
            .walk(&self.root)
            .filter(|(_, rel)| matcher.is_match(rel))
            .map(|(_, rel)| rel.to_string_lossy().into_owned())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
        assert!(out.contains("src/main.rs:2:     hello();"), "{out}");
        assert!(
            out.contains("src/nested/lib.rs:1: pub fn hello() {}"),
            "{out}"
        );
        assert!(out.contains("README.md:2: say hello"), "{out}");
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
        assert!(out.contains("src/nested/lib.rs:2: // hello again"), "{out}");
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
        assert_eq!(
            out.lines().filter(|l| l.starts_with("many.txt:")).count(),
            200
        );
        assert!(out.contains("truncated"), "{out}");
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
}
