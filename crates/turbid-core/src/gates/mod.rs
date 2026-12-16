//! The quality gates `turbid hook` applies to the Claude Code that `turbid run --gates`
//! launches (docs/gates.md): pure decisions here, process I/O in `turbid-cli`.

pub mod diff;
pub mod events;
pub mod failures;
pub mod lang;
pub mod paths;
pub mod patterns;
pub mod ratchet;
pub mod stop;
pub mod task;

pub use task::Task;

/// Why a gate blocks, written as a just-in-time instruction: what is wrong, what to do
/// instead, where to look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub what: String,
    pub instead: String,
    pub see: String,
}

impl Message {
    pub fn new(
        what: impl Into<String>,
        instead: impl Into<String>,
        see: impl Into<String>,
    ) -> Self {
        Self {
            what: what.into(),
            instead: instead.into(),
            see: see.into(),
        }
    }
}

impl std::fmt::Display for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "gate: {}\nInstead: {}\nSee: {}",
            self.what, self.instead, self.see
        )
    }
}

/// A short stable name for a repo path, for the files the gates keep per repo.
pub fn repo_key(repo: &str) -> String {
    crate::trust::sha256_hex(repo.as_bytes())[..16].to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(Message),
}

/// Whether an edit of `rel` may happen: inside the task's scope, not an existing test the task
/// does not name, not a rule config the task does not allow. `edit_text` is what the edit
/// writes (it tells a `[lints]` change in `Cargo.toml` from a dependency bump).
pub fn pre_write(task: &Task, rel: &str, exists: bool, edit_text: &str) -> Decision {
    let rel = rel.trim_start_matches("./");
    if task.has_scope() && !task.in_scope(rel) {
        return Decision::Deny(Message::new(
            format!("{rel} is outside the task's scope"),
            "leave it alone and mention in your answer what you would change there and why",
            "the task's `files` (.turbid/task.toml, or the plan's Files: list)",
        ));
    }
    if exists && paths::is_test(rel) && !task.allow_test_edits && !task.lists_test(rel) {
        return Decision::Deny(Message::new(
            format!("{rel} is an existing test, and the task does not allow changing it"),
            "keep the test as it is; if it looks wrong, stop and report why instead of editing, \
             skipping or weakening it (new test files are fine)",
            "the task's `tests` or `allow_test_edits`",
        ));
    }
    if paths::is_rule_config(rel, edit_text) && !task.allow_config_edits && !task.names_exactly(rel)
    {
        return Decision::Deny(Message::new(
            format!("{rel} sets the rules the gates check (lint, format, types or CI)"),
            "fix the code to meet the rules; if a rule itself is wrong, stop and report it",
            "the task's `allow_config_edits`, or name the file in its `files`",
        ));
    }
    Decision::Allow
}

/// Whether the whole diff fits the task: every touched path in scope, and at most
/// `factor × estimate_lines` lines changed.
pub fn budget(task: &Task, changed: u32, factor: f64, touched: &[String]) -> Decision {
    if task.has_scope()
        && let Some(out) = touched.iter().find(|p| !task.in_scope(p))
    {
        return Decision::Deny(Message::new(
            format!("the diff changes {out}, outside the task's scope"),
            "undo that change, and mention in your answer what you would change there and why",
            "the task's `files` (.turbid/task.toml, or the plan's Files: list)",
        ));
    }
    if let Some(estimate) = task.estimate_lines
        && f64::from(changed) > factor * f64::from(estimate)
    {
        return Decision::Deny(Message::new(
            format!(
                "the diff changes {changed} lines, more than {factor} × the task's estimate of \
                 {estimate}"
            ),
            "delete what the task and its tests do not need, and keep the change smaller; if \
             the estimate was wrong, say so in your answer",
            "the task's `estimate_lines`, and `git diff --stat`",
        ));
    }
    Decision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(d: Decision) -> Message {
        match d {
            Decision::Deny(m) => m,
            Decision::Allow => panic!("allowed"),
        }
    }

    #[test]
    fn scope_tests_and_rule_configs_are_checked_in_order() {
        let task = Task {
            files: vec!["src/**".into(), "tests/new.rs".into(), "clippy.toml".into()],
            tests: vec!["tests/allowed.rs".into()],
            ..Task::default()
        };
        assert_eq!(pre_write(&task, "src/a.rs", true, ""), Decision::Allow);
        let m = denied(pre_write(&task, "docs/a.md", false, ""));
        assert!(
            m.what.contains("docs/a.md") && m.what.contains("scope"),
            "{m}"
        );
        assert!(m.see.contains("task"), "{m}");
        // An existing test the task does not name is refused; a new one is fine.
        let m = denied(pre_write(
            &Task {
                files: vec!["tests/**".into()],
                ..task.clone()
            },
            "tests/old.rs",
            true,
            "",
        ));
        assert!(m.what.contains("existing test"), "{m}");
        assert!(m.instead.contains("report"), "{m}");
        assert_eq!(pre_write(&task, "tests/new.rs", false, ""), Decision::Allow);
        assert_eq!(
            pre_write(
                &Task {
                    files: vec!["tests/**".into()],
                    ..task.clone()
                },
                "tests/allowed.rs",
                true,
                ""
            ),
            Decision::Allow
        );
        // A rule config named exactly by the task may change; through a glob it may not.
        assert_eq!(pre_write(&task, "clippy.toml", true, ""), Decision::Allow);
        let wide = Task {
            files: vec!["**".into()],
            ..Task::default()
        };
        let m = denied(pre_write(&wide, ".github/workflows/ci.yml", true, ""));
        assert!(m.what.contains("rules"), "{m}");
        assert_eq!(
            pre_write(
                &Task {
                    allow_config_edits: true,
                    ..wide.clone()
                },
                ".github/workflows/ci.yml",
                true,
                ""
            ),
            Decision::Allow
        );
    }

    #[test]
    fn without_a_task_only_tests_and_rule_configs_are_guarded() {
        let none = Task::default();
        assert_eq!(
            pre_write(&none, "anything/at/all.rs", true, ""),
            Decision::Allow
        );
        assert!(matches!(
            pre_write(&none, "tests/x.rs", true, ""),
            Decision::Deny(_)
        ));
        assert!(matches!(
            pre_write(
                &none,
                "Cargo.toml",
                true,
                "[lints.rust]\nunsafe_code = \"allow\""
            ),
            Decision::Deny(_)
        ));
        assert_eq!(
            pre_write(&none, "Cargo.toml", true, "serde = \"1\""),
            Decision::Allow
        );
        let tests_ok = Task {
            allow_test_edits: true,
            ..Task::default()
        };
        assert_eq!(
            pre_write(&tests_ok, "tests/x.rs", true, ""),
            Decision::Allow
        );
    }

    #[test]
    fn the_budget_counts_lines_and_scope() {
        let t = Task {
            files: vec!["src/**".into()],
            estimate_lines: Some(100),
            ..Task::default()
        };
        let touched = vec!["src/a.rs".to_owned()];
        assert_eq!(budget(&t, 200, 2.0, &touched), Decision::Allow);
        let m = denied(budget(&t, 201, 2.0, &touched));
        assert!(m.what.contains("201") && m.what.contains("100"), "{m}");
        assert!(
            m.instead.contains("delete") || m.instead.contains("smaller"),
            "{m}"
        );
        let m = denied(budget(
            &t,
            10,
            2.0,
            &["src/a.rs".into(), "docs/x.md".into()],
        ));
        assert!(m.what.contains("docs/x.md"), "{m}");
        // No estimate and no scope: nothing to measure against.
        assert_eq!(
            budget(&Task::default(), 10_000, 2.0, &["x".into()]),
            Decision::Allow
        );
    }

    #[test]
    fn a_message_reads_as_three_lines() {
        let m = Message::new("a is wrong", "do b", "c.md:3");
        assert_eq!(
            m.to_string(),
            "gate: a is wrong\nInstead: do b\nSee: c.md:3"
        );
    }
}
