//! The task a gated session works on: which files it may touch, which existing tests it may
//! change, and how large its diff should be. From `.turbid/task.toml` or a markdown plan.

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Task {
    /// Paths or globs the task may change, relative to the repo; empty means no scope gate.
    pub files: Vec<String>,
    /// Existing tests the task may change.
    pub tests: Vec<String>,
    pub allow_test_edits: bool,
    /// Lint and CI configs may change.
    pub allow_config_edits: bool,
    /// Lines of diff the planner expects; `None` means no budget.
    pub estimate_lines: Option<u32>,
}

impl Task {
    pub fn parse_toml(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| format!("invalid task file: {}", e.message()))
    }

    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }

    /// The task from a markdown plan: a `Files:` list and an `Estimate: N lines`, or the file
    /// lines of a fleetmates plan (`- Create:`, `- Modify:`, `- Test:` with a backticked path).
    pub fn from_markdown(text: &str) -> Self {
        let mut task = Self::default();
        let mut in_files = false;
        for raw in text.lines() {
            let line = raw.trim();
            let bare = line.replace('*', "");
            let bare = bare.trim();
            if let Some(rest) = strip_key(bare, "files:") {
                in_files = rest.is_empty();
                continue;
            }
            if let Some(rest) = strip_key(bare, "estimate:") {
                task.estimate_lines = rest
                    .trim_start_matches('~')
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse().ok());
                in_files = false;
                continue;
            }
            if !in_files {
                continue;
            }
            let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) else {
                // A blank line, a heading or prose ends the list.
                in_files = false;
                continue;
            };
            let (kind, item) = match item.split_once(':') {
                Some((k, rest)) if ["Create", "Modify", "Test"].contains(&k.trim()) => {
                    (k.trim(), rest.trim())
                }
                _ => ("", item),
            };
            let path = match item.split('`').nth(1) {
                Some(p) if item.starts_with('`') => p,
                _ if !kind.is_empty() => continue,
                _ => item.split_whitespace().next().unwrap_or_default(),
            };
            if path.is_empty() {
                continue;
            }
            task.files.push(path.to_owned());
            if kind == "Test" {
                task.tests.push(path.to_owned());
            }
        }
        task
    }

    /// Whether the task declares files at all.
    pub fn has_scope(&self) -> bool {
        !self.files.is_empty()
    }

    /// Whether `rel` is one of the task's files or tests.
    pub fn in_scope(&self, rel: &str) -> bool {
        let rel = rel.trim_start_matches("./");
        glob_set(&self.files).is_match(rel) || glob_set(&self.tests).is_match(rel)
    }

    /// Whether `rel` is a test the task names.
    pub fn lists_test(&self, rel: &str) -> bool {
        glob_set(&self.tests).is_match(rel.trim_start_matches("./"))
    }

    /// Whether `rel` is named exactly (not through a glob) among the task's files.
    pub fn names_exactly(&self, rel: &str) -> bool {
        let rel = rel.trim_start_matches("./");
        self.files.iter().any(|f| f.trim_start_matches("./") == rel)
    }
}

/// The rest of `line` after `key` (ASCII case ignored), trimmed.
fn strip_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let head = line.get(..key.len())?;
    head.eq_ignore_ascii_case(key)
        .then(|| line[key.len()..].trim())
}

/// `patterns` as one glob set; a path ending in `/` covers everything under it. A pattern that
/// is not a valid glob matches only itself.
fn glob_set(patterns: &[String]) -> GlobSet {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        let p = p.trim().trim_start_matches("./");
        let p = if p.ends_with('/') {
            format!("{p}**")
        } else {
            p.to_owned()
        };
        let glob = globset::GlobBuilder::new(&p)
            .literal_separator(true)
            .build()
            .or_else(|_| Glob::new(&globset::escape(&p)))
            .ok();
        if let Some(g) = glob {
            b.add(g);
        }
    }
    b.build().unwrap_or_else(|_| GlobSet::empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_toml_task_round_trips() {
        let t = Task {
            files: vec!["src/**".into()],
            tests: vec!["tests/a.rs".into()],
            allow_test_edits: false,
            allow_config_edits: true,
            estimate_lines: Some(120),
        };
        assert_eq!(Task::parse_toml(&t.to_toml()), Ok(t));
        assert!(Task::parse_toml("nope = 1").is_err());
    }

    #[test]
    fn a_markdown_plan_gives_files_and_estimate() {
        let plan = "## Plan\n\nChange the router.\n\nFiles:\n- `crates/core/src/router.rs`\n\
                    - docs/routing.md — the table\n- crates/core/tests/\n\nEstimate: ~180 lines\n";
        let t = Task::from_markdown(plan);
        assert_eq!(
            t.files,
            [
                "crates/core/src/router.rs",
                "docs/routing.md",
                "crates/core/tests/"
            ]
        );
        assert_eq!(t.estimate_lines, Some(180));
        assert!(t.tests.is_empty());

        let bold = "**Files:**\n* src/a.rs\n\n**Estimate:** 40 lines\n";
        let t = Task::from_markdown(bold);
        assert_eq!(t.files, ["src/a.rs"]);
        assert_eq!(t.estimate_lines, Some(40));
    }

    #[test]
    fn fleetmates_plan_lines_are_files_and_tests() {
        let plan = "### Task 1: x\n\n**Files:**\n- Create: `src/new.rs`\n- Modify: `src/old.rs`\n\
                    - Test: `tests/old.rs`\n\n- [ ] **Step 1:** do it\n\n### Task 2: y\n\n\
                    **Files:**\n- Modify: `src/other.rs`\n";
        let t = Task::from_markdown(plan);
        assert_eq!(
            t.files,
            ["src/new.rs", "src/old.rs", "tests/old.rs", "src/other.rs"]
        );
        assert_eq!(t.tests, ["tests/old.rs"]);
        assert_eq!(t.estimate_lines, None);
    }

    #[test]
    fn a_plan_without_a_block_has_no_scope() {
        let t = Task::from_markdown("Just do the thing.\n\n- a bullet: `not/a/file`\n");
        assert_eq!(t, Task::default());
        assert!(!t.has_scope());
    }

    #[test]
    fn scope_uses_globs_and_folders() {
        let t = Task {
            files: vec!["src/gates/**".into(), "docs/".into(), "README.md".into()],
            tests: vec!["tests/gates.rs".into()],
            ..Task::default()
        };
        assert!(t.in_scope("src/gates/mod.rs"));
        assert!(t.in_scope("src/gates/deep/x.rs"));
        assert!(t.in_scope("docs/a/b.md"));
        assert!(t.in_scope("./README.md"));
        assert!(t.in_scope("tests/gates.rs"));
        assert!(!t.in_scope("src/main.rs"));
        assert!(!t.in_scope("README.md.bak"));
        assert!(t.lists_test("tests/gates.rs"));
        assert!(!t.lists_test("tests/other.rs"));
        assert!(t.names_exactly("README.md"));
        assert!(!t.names_exactly("src/gates/mod.rs"));
    }
}
