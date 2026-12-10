//! User tool manifests (ADR-016, ADR-017). Plan task T9.
//!
//! A manifest is a TOML file that declares an MCP tool answered by a local model:
//!
//! ```toml
//! name = "commit_msg"
//! description = "Write a commit message for a diff."
//! backend = "qwen8b"          # optional
//! system = "You write Conventional Commits."   # optional
//! prompt = "Write a commit message for:\n{{diff}}"
//! params = [{ name = "diff", description = "The diff", required = true }]
//! agent = false               # true runs the local agent loop with `tools`
//! tools = []                  # subset of read, grep, glob, list, vault_search
//! ```

use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// Names a manifest may not take: the server's own tools and the vault tools it re-exposes.
pub const RESERVED_NAMES: &[&str] = &[
    "local_ask",
    "local_summarize",
    "local_explore",
    "local_review",
    "vault_search",
    "vault_get_note",
    "vault_list",
    "vault_backlinks",
    "vault_graph",
    "vault_status",
];

/// Tools an agent manifest may give its agent.
pub const AGENT_TOOLS: &[&str] = &["read", "grep", "glob", "list", "vault_search"];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub system: Option<String>,
    /// Template; `{{param}}` is replaced with that argument.
    pub prompt: String,
    #[serde(default)]
    pub params: Vec<Param>,
    /// Run the local agent loop (with `tools`) instead of a single call.
    #[serde(default)]
    pub agent: bool,
    #[serde(default)]
    pub tools: Vec<String>,
    /// The file this manifest was read from.
    #[serde(skip)]
    pub source: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "yes")]
    pub required: bool,
}

fn yes() -> bool {
    true
}

/// Load every manifest named by `paths`: each entry is a manifest file or a directory whose
/// `*.toml` files are manifests (not recursive). Returns the valid manifests and one message
/// per problem; a later manifest reusing an earlier one's name is rejected.
pub fn load_all(paths: &[PathBuf]) -> (Vec<Manifest>, Vec<String>) {
    let mut manifests: Vec<Manifest> = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        let files = if path.is_dir() {
            match std::fs::read_dir(path) {
                Ok(entries) => {
                    let mut files: Vec<PathBuf> = entries
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "toml"))
                        .collect();
                    files.sort();
                    files
                }
                Err(e) => {
                    errors.push(format!(
                        "{}: could not list tool manifests ({e}); check the tools entry",
                        path.display()
                    ));
                    continue;
                }
            }
        } else if path.is_file() {
            vec![path.clone()]
        } else {
            errors.push(format!(
                "{}: no such tool manifest file or directory; fix or remove this tools entry",
                path.display()
            ));
            continue;
        };
        for file in files {
            match Manifest::load(&file) {
                Ok(m) if manifests.iter().any(|o| o.name == m.name) => errors.push(format!(
                    "{}: tool name {:?} is already taken by another manifest; rename one of them",
                    file.display(),
                    m.name
                )),
                Ok(m) => manifests.push(m),
                Err(e) => errors.push(format!("{}: {e:#}", file.display())),
            }
        }
    }
    (manifests, errors)
}

impl Manifest {
    /// Read and validate one manifest file.
    pub fn load(path: &Path) -> anyhow::Result<Manifest> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("could not read the manifest ({e})"))?;
        let mut m = Self::parse(&text)?;
        m.source = path.to_path_buf();
        Ok(m)
    }

    /// Parse and validate manifest TOML.
    pub fn parse(text: &str) -> anyhow::Result<Manifest> {
        let m: Manifest =
            toml::from_str(text).map_err(|e| anyhow::anyhow!("invalid manifest: {e}"))?;
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if !valid_name(&self.name) {
            anyhow::bail!(
                "tool name {:?} must match ^[a-z][a-z0-9_]{{1,40}}$; rename the tool",
                self.name
            );
        }
        if RESERVED_NAMES.contains(&self.name.as_str()) {
            anyhow::bail!(
                "tool name {:?} shadows a built-in tool; rename the tool",
                self.name
            );
        }
        if self.description.trim().is_empty() {
            anyhow::bail!(
                "tool {} has an empty description; describe what it does",
                self.name
            );
        }
        for (i, p) in self.params.iter().enumerate() {
            if !valid_param(&p.name) {
                anyhow::bail!(
                    "param {:?} must be letters, digits and underscores; rename it",
                    p.name
                );
            }
            if self.params[..i].iter().any(|o| o.name == p.name) {
                anyhow::bail!("param {:?} is declared twice; remove one", p.name);
            }
        }
        for placeholder in placeholders(&self.prompt) {
            if !self.params.iter().any(|p| p.name == placeholder) {
                anyhow::bail!(
                    "prompt uses {{{{{placeholder}}}}} but no param has that name; declare it in params"
                );
            }
        }
        if let Some(t) = self
            .tools
            .iter()
            .find(|t| !AGENT_TOOLS.contains(&t.as_str()))
        {
            anyhow::bail!(
                "agent tool {t:?} is not available; use only {}",
                AGENT_TOOLS.join(", ")
            );
        }
        Ok(())
    }

    /// JSON Schema of the tool input: one string property per param.
    pub fn input_schema(&self) -> Map<String, Value> {
        let mut properties = Map::new();
        for p in &self.params {
            properties.insert(
                p.name.clone(),
                json!({"type": "string", "description": p.description}),
            );
        }
        let required: Vec<&str> = self
            .params
            .iter()
            .filter(|p| p.required)
            .map(|p| p.name.as_str())
            .collect();
        let mut schema = Map::new();
        schema.insert("type".into(), json!("object"));
        schema.insert("properties".into(), Value::Object(properties));
        schema.insert("required".into(), json!(required));
        schema
    }

    /// Fill the prompt template: `{{name}}` (spaces inside the braces allowed) becomes the
    /// argument, strings verbatim and other JSON values serialized. Missing optional params
    /// become empty; a missing required param or an undeclared argument is an error.
    pub fn render(&self, args: &Map<String, Value>) -> anyhow::Result<String> {
        if let Some(k) = args
            .keys()
            .find(|k| !self.params.iter().any(|p| &p.name == *k))
        {
            anyhow::bail!(
                "{} has no parameter {k:?}; use only {}",
                self.name,
                self.params
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for p in &self.params {
            if p.required && args.get(&p.name).is_none_or(Value::is_null) {
                anyhow::bail!(
                    "{} needs the {:?} argument; pass it and retry",
                    self.name,
                    p.name
                );
            }
        }
        let mut out = String::with_capacity(self.prompt.len());
        let mut rest = self.prompt.as_str();
        while let Some(start) = rest.find("{{") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            match after.find("}}") {
                Some(end) => {
                    let key = after[..end].trim();
                    match args.get(key) {
                        Some(Value::String(s)) => out.push_str(s),
                        Some(Value::Null) | None => {}
                        Some(other) => out.push_str(&other.to_string()),
                    }
                    rest = &after[end + 2..];
                }
                None => {
                    out.push_str(&rest[start..]);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let len = name.chars().count();
    first.is_ascii_lowercase()
        && (2..=41).contains(&len)
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn valid_param(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn placeholders(template: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push(after[..end].trim().to_owned());
        rest = &after[end + 2..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const OK: &str = r#"
name = "commit_msg"
description = "Write a commit message."
prompt = "Diff:\n{{diff}}\nStyle: {{ style }}"
params = [
  { name = "diff", description = "The diff" },
  { name = "style", required = false },
]
"#;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn parses_with_defaults() {
        let m = Manifest::parse(OK).unwrap();
        assert_eq!(m.name, "commit_msg");
        assert!(!m.agent);
        assert!(m.tools.is_empty());
        assert!(m.backend.is_none() && m.system.is_none());
        assert!(m.params[0].required);
        assert!(!m.params[1].required);
        assert_eq!(m.input_schema()["required"], json!(["diff"]));
        assert_eq!(m.input_schema()["properties"]["diff"]["type"], "string");
    }

    #[test]
    fn render_fills_params() {
        let m = Manifest::parse(OK).unwrap();
        assert_eq!(
            m.render(&args(json!({"diff": "+x", "style": "short"})))
                .unwrap(),
            "Diff:\n+x\nStyle: short"
        );
        assert_eq!(
            m.render(&args(json!({"diff": 3}))).unwrap(),
            "Diff:\n3\nStyle: "
        );
        // An argument that itself contains braces is not expanded again.
        assert_eq!(
            m.render(&args(json!({"diff": "{{style}}", "style": "s"})))
                .unwrap(),
            "Diff:\n{{style}}\nStyle: s"
        );
    }

    #[test]
    fn render_rejects_missing_and_unknown_args() {
        let m = Manifest::parse(OK).unwrap();
        let e = m.render(&args(json!({"style": "s"}))).unwrap_err();
        assert!(e.to_string().contains("\"diff\""), "{e}");
        let e = m.render(&args(json!({"diff": "d", "x": 1}))).unwrap_err();
        assert!(e.to_string().contains("\"x\""), "{e}");
    }

    #[test]
    fn invalid_manifests_are_rejected() {
        let cases = [
            (OK.replace("commit_msg", "Commit"), "must match"),
            (OK.replace("commit_msg", "x"), "must match"),
            (OK.replace("commit_msg", &"a".repeat(42)), "must match"),
            (OK.replace("commit_msg", "local_ask"), "shadows"),
            (OK.replace("commit_msg", "vault_search"), "shadows"),
            (OK.replace("{{diff}}", "{{nope}}"), "no param"),
            (format!("{OK}\nunknown = 1\n"), "unknown field"),
            (format!("{OK}\ntools = [\"bash\"]\n"), "not available"),
        ];
        for (text, needle) in cases {
            let e = Manifest::parse(&text).unwrap_err();
            assert!(e.to_string().contains(needle), "{needle}: {e}");
        }
        assert!(Manifest::parse(&OK.replace("commit_msg", &"a".repeat(41))).is_ok());
        assert!(
            Manifest::parse(&format!(
                "{OK}\nagent = true\ntools = [\"read\", \"vault_search\"]\n"
            ))
            .is_ok()
        );
    }

    #[test]
    fn load_all_reads_files_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        fs::create_dir_all(&tools).unwrap();
        fs::write(tools.join("b.toml"), OK.replace("commit_msg", "bbb")).unwrap();
        fs::write(tools.join("a.toml"), OK.replace("commit_msg", "aaa")).unwrap();
        fs::write(tools.join("notes.md"), "ignored").unwrap();
        fs::write(tools.join("bad.toml"), "name = ").unwrap();
        let single = dir.path().join("single.toml");
        fs::write(&single, OK).unwrap();
        let dup = dir.path().join("dup.toml");
        fs::write(&dup, OK).unwrap();

        let (ms, errors) = load_all(&[
            tools.clone(),
            single.clone(),
            dup.clone(),
            dir.path().join("missing"),
        ]);
        let names: Vec<&str> = ms.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["aaa", "bbb", "commit_msg"]);
        assert_eq!(ms[2].source, single);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains("bad.toml"), "{errors:?}");
        assert!(errors[1].contains("already taken"), "{errors:?}");
        assert!(errors[2].contains("missing"), "{errors:?}");
    }
}
