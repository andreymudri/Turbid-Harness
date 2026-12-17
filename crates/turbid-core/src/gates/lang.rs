//! Which languages a repo has, and the gate commands for each: the configured ones, else the
//! defaults whose tools are installed.

use crate::config::{GatesConfig, LangCommands};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lang {
    Rust,
    Ts,
    Python,
    Go,
}

/// The languages whose manifest sits at the repo root.
pub fn detect(repo: &Path) -> Vec<Lang> {
    let has = |names: &[&str]| names.iter().any(|n| repo.join(n).is_file());
    [
        (Lang::Rust, &["Cargo.toml"][..]),
        (Lang::Ts, &["package.json"][..]),
        (
            Lang::Python,
            &["pyproject.toml", "setup.py", "requirements.txt"][..],
        ),
        (Lang::Go, &["go.mod"][..]),
    ]
    .into_iter()
    .filter(|(_, names)| has(names))
    .map(|(lang, _)| lang)
    .collect()
}

/// The language of a source file, by extension.
pub fn for_path(path: &str) -> Option<Lang> {
    let ext = Path::new(path).extension()?.to_str()?;
    match ext {
        "rs" => Some(Lang::Rust),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some(Lang::Ts),
        "py" | "pyi" => Some(Lang::Python),
        "go" => Some(Lang::Go),
        _ => None,
    }
}

/// One language's commands, and the tools of the defaults left out because they are missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commands {
    pub cmds: LangCommands,
    pub skipped: Vec<String>,
}

/// A default command and the program it needs; the first whose program is installed wins.
type Choices = Vec<(&'static str, String)>;

/// The commands for `lang` in `repo`: each configured one, else the default when `has_tool`
/// finds its program.
pub fn commands(
    lang: Lang,
    cfg: &GatesConfig,
    repo: &Path,
    has_tool: &dyn Fn(&str) -> bool,
) -> Commands {
    let (configured, [fmt, lint, check, test, dead_code]) = match lang {
        Lang::Rust => (&cfg.rust, rust_defaults(repo)),
        Lang::Ts => (&cfg.ts, ts_defaults(repo)),
        Lang::Python => (&cfg.python, python_defaults()),
        Lang::Go => (&cfg.go, go_defaults()),
    };
    let mut skipped = Vec::new();
    let mut pick = |set: &Option<String>, choices: Choices| -> Option<String> {
        if set.is_some() {
            return set.clone();
        }
        let found = choices.iter().find(|(tool, _)| has_tool(tool));
        if found.is_none()
            && let Some((tool, _)) = choices.first()
        {
            skipped.push((*tool).to_string());
        }
        found.map(|(_, cmd)| cmd.clone())
    };
    let cmds = LangCommands {
        fmt: pick(&configured.fmt, fmt),
        lint: pick(&configured.lint, lint),
        check: pick(&configured.check, check),
        test: pick(&configured.test, test),
        dead_code: pick(&configured.dead_code, dead_code),
    };
    Commands { cmds, skipped }
}

fn one(tool: &'static str, cmd: &str) -> Choices {
    vec![(tool, cmd.to_string())]
}

fn rust_defaults(repo: &Path) -> [Choices; 5] {
    let manifest = std::fs::read_to_string(repo.join("Cargo.toml")).unwrap_or_default();
    let edition = manifest
        .lines()
        .filter_map(|l| l.trim().strip_prefix("edition"))
        .filter_map(|rest| rest.trim_start().strip_prefix('='))
        .map(|v| v.trim().trim_matches('"').to_string())
        .next()
        .unwrap_or_else(|| "2021".into());
    [
        one("rustfmt", &format!("rustfmt --edition {edition} {{file}}")),
        one(
            "cargo",
            "cargo clippy --all-targets -- -W clippy::cognitive_complexity",
        ),
        one("cargo", "cargo check --all-targets"),
        one("cargo", "cargo test"),
        Vec::new(),
    ]
}

fn ts_defaults(repo: &Path) -> [Choices; 5] {
    let biome = ["biome.json", "biome.jsonc"]
        .iter()
        .any(|n| repo.join(n).is_file());
    let has_test_script = std::fs::read_to_string(repo.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .is_some_and(|v| v.pointer("/scripts/test").is_some());
    let npx = |args: &str| format!("npx --no-install {args}");
    let (fmt, lint) = if biome {
        (
            vec![("biome", npx("biome format --write {file}"))],
            vec![("biome", npx("biome lint --reporter=github {file}"))],
        )
    } else {
        (
            vec![("prettier", npx("prettier --write {file}"))],
            vec![("eslint", npx("eslint -f unix {file}"))],
        )
    };
    [
        fmt,
        lint,
        vec![("tsc", npx("tsc --noEmit --pretty false"))],
        if has_test_script {
            one("npm", "npm test --silent")
        } else {
            Vec::new()
        },
        vec![("knip", npx("knip --reporter compact"))],
    ]
}

fn python_defaults() -> [Choices; 5] {
    [
        one("ruff", "ruff format {file}"),
        one(
            "ruff",
            "ruff check --output-format concise --select E,F,C901 {file}",
        ),
        vec![
            ("pyright", "pyright".to_string()),
            ("mypy", "mypy .".to_string()),
        ],
        one("pytest", "pytest -q"),
        // 80: unused imports and code (90-100%), not the 60% names that are often public API.
        one("vulture", "vulture --min-confidence 80 {files}"),
    ]
}

fn go_defaults() -> [Choices; 5] {
    [
        one("gofmt", "gofmt -w {file}"),
        vec![
            (
                "golangci-lint",
                "golangci-lint run --enable unused,gocognit ./...".to_string(),
            ),
            ("go", "go vet ./...".to_string()),
        ],
        one("go", "go build ./..."),
        one("go", "go test ./..."),
        Vec::new(),
    ]
}

/// The duplication command: the configured one, else jscpd when it and `npx` are installed.
pub fn duplication(cfg: &GatesConfig, has_tool: &dyn Fn(&str) -> bool) -> Option<String> {
    if !cfg.duplication {
        return None;
    }
    if let Some(c) = &cfg.duplication_command {
        return Some(c.clone());
    }
    (has_tool("npx") && has_tool("jscpd"))
        .then(|| "npx --no-install jscpd --reporters console --min-lines 6 {files}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        for (name, body) in files {
            std::fs::write(dir.path().join(name), body).unwrap_or_else(|e| panic!("{e}"));
        }
        dir
    }

    fn all(_: &str) -> bool {
        true
    }

    #[test]
    fn languages_come_from_manifests_and_extensions() {
        let r = repo(&[
            ("Cargo.toml", ""),
            ("package.json", "{}"),
            ("requirements.txt", ""),
            ("go.mod", ""),
        ]);
        assert_eq!(
            detect(r.path()),
            vec![Lang::Rust, Lang::Ts, Lang::Python, Lang::Go]
        );
        assert_eq!(detect(repo(&[("setup.py", "")]).path()), vec![Lang::Python]);
        assert!(detect(repo(&[]).path()).is_empty());
        for (p, l) in [
            ("src/a.rs", Some(Lang::Rust)),
            ("web/a.tsx", Some(Lang::Ts)),
            ("web/a.mjs", Some(Lang::Ts)),
            ("a/b.py", Some(Lang::Python)),
            ("cmd/main.go", Some(Lang::Go)),
            ("README.md", None),
        ] {
            assert_eq!(for_path(p), l, "{p}");
        }
    }

    #[test]
    fn rust_defaults_use_the_crate_edition() {
        let r = repo(&[("Cargo.toml", "[package]\nedition = \"2024\"\n")]);
        let c = commands(Lang::Rust, &GatesConfig::default(), r.path(), &all);
        assert_eq!(c.cmds.fmt.as_deref(), Some("rustfmt --edition 2024 {file}"));
        assert!(
            c.cmds
                .lint
                .as_deref()
                .is_some_and(|l| l.contains("clippy") && l.contains("cognitive_complexity"))
        );
        assert_eq!(c.cmds.check.as_deref(), Some("cargo check --all-targets"));
        assert_eq!(c.cmds.test.as_deref(), Some("cargo test"));
        assert_eq!(c.cmds.dead_code, None);
        assert!(c.skipped.is_empty());
    }

    #[test]
    fn configured_commands_win_and_missing_tools_are_skipped() {
        let mut cfg = GatesConfig::default();
        cfg.python.test = Some("uv run pytest".into());
        let r = repo(&[("pyproject.toml", "")]);
        let only_ruff = |t: &str| t == "ruff";
        let c = commands(Lang::Python, &cfg, r.path(), &only_ruff);
        assert_eq!(c.cmds.fmt.as_deref(), Some("ruff format {file}"));
        assert!(
            c.cmds
                .lint
                .as_deref()
                .is_some_and(|l| l.starts_with("ruff check"))
        );
        assert_eq!(c.cmds.check, None);
        assert_eq!(c.cmds.test.as_deref(), Some("uv run pytest"));
        assert_eq!(c.cmds.dead_code, None);
        assert_eq!(c.skipped, vec!["pyright", "vulture"]);
        // pyright missing, mypy present.
        let c = commands(Lang::Python, &cfg, r.path(), &|t| t != "pyright");
        assert!(
            c.cmds
                .check
                .as_deref()
                .is_some_and(|l| l.starts_with("mypy"))
        );
    }

    #[test]
    fn python_dead_code_is_vulture_at_80_unless_configured() {
        let r = repo(&[("pyproject.toml", "")]);
        let c = commands(Lang::Python, &GatesConfig::default(), r.path(), &all);
        assert_eq!(
            c.cmds.dead_code.as_deref(),
            Some("vulture --min-confidence 80 {files}")
        );
        let mut cfg = GatesConfig::default();
        cfg.python.dead_code = Some("vulture --min-confidence 60 src".into());
        let c = commands(Lang::Python, &cfg, r.path(), &all);
        assert_eq!(
            c.cmds.dead_code.as_deref(),
            Some("vulture --min-confidence 60 src")
        );
    }

    #[test]
    fn ts_prefers_biome_and_tests_only_with_a_script() {
        let r = repo(&[
            ("package.json", r#"{"scripts":{"test":"vitest"}}"#),
            ("biome.json", "{}"),
        ]);
        let c = commands(Lang::Ts, &GatesConfig::default(), r.path(), &all);
        assert!(
            c.cmds
                .fmt
                .as_deref()
                .is_some_and(|l| l.contains("biome format"))
        );
        assert!(
            c.cmds
                .lint
                .as_deref()
                .is_some_and(|l| l.contains("biome lint"))
        );
        assert_eq!(c.cmds.test.as_deref(), Some("npm test --silent"));
        assert_eq!(
            c.cmds.dead_code.as_deref(),
            Some("npx --no-install knip --reporter compact")
        );
        let r = repo(&[("package.json", "{}")]);
        let c = commands(Lang::Ts, &GatesConfig::default(), r.path(), &all);
        assert!(
            c.cmds
                .fmt
                .as_deref()
                .is_some_and(|l| l.contains("prettier"))
        );
        assert!(
            c.cmds
                .lint
                .as_deref()
                .is_some_and(|l| l.contains("eslint -f unix"))
        );
        assert_eq!(c.cmds.test, None);
    }

    #[test]
    fn go_falls_back_to_vet() {
        let r = repo(&[("go.mod", "")]);
        let c = commands(Lang::Go, &GatesConfig::default(), r.path(), &|t| {
            t != "golangci-lint"
        });
        assert_eq!(c.cmds.lint.as_deref(), Some("go vet ./..."));
        assert_eq!(c.cmds.test.as_deref(), Some("go test ./..."));
        assert!(c.skipped.is_empty(), "{:?}", c.skipped);
    }

    #[test]
    fn duplication_needs_npx_and_jscpd_unless_configured() {
        let mut cfg = GatesConfig::default();
        assert!(duplication(&cfg, &all).is_some_and(|c| c.contains("jscpd")));
        assert_eq!(duplication(&cfg, &|t| t != "npx"), None);
        cfg.duplication_command = Some("dup {files}".into());
        assert_eq!(
            duplication(&cfg, &|_| false).as_deref(),
            Some("dup {files}")
        );
        cfg.duplication = false;
        assert_eq!(duplication(&cfg, &all), None);
    }
}
