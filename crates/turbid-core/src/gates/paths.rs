//! Which repo paths are tests and which set the rules the gates check.

/// Whether `rel` (a repo-relative path) is a test file.
pub fn is_test(rel: &str) -> bool {
    let rel = rel.trim_start_matches("./");
    let in_dir = |d: &str| rel.starts_with(&format!("{d}/")) || rel.contains(&format!("/{d}/"));
    if in_dir("tests") || in_dir("test") || in_dir("__tests__") {
        return true;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    match ext {
        "go" => stem.ends_with("_test"),
        "py" => stem.starts_with("test_") || stem.ends_with("_test"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            stem.ends_with(".test") || stem.ends_with(".spec")
        }
        _ => false,
    }
}

/// Whether an edit to `rel` changes lint, format, type-check or CI rules. `Cargo.toml` and
/// `pyproject.toml` count only when `edit_text` touches their lint tables.
pub fn is_rule_config(rel: &str, edit_text: &str) -> bool {
    let rel = rel.trim_start_matches("./");
    if rel.starts_with(".github/workflows/") {
        return true;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    match name {
        "clippy.toml" | ".clippy.toml" | "rustfmt.toml" | ".rustfmt.toml" | "ruff.toml"
        | ".ruff.toml" | "mypy.ini" | "pyrightconfig.json" | ".turbid.toml" => true,
        "Cargo.toml" => edit_text.contains("lints"),
        "pyproject.toml" => ["tool.ruff", "tool.mypy", "tool.pyright"]
            .iter()
            .any(|t| edit_text.contains(t)),
        _ => {
            name.starts_with(".eslintrc")
                || name.starts_with("eslint.config.")
                || name.starts_with("biome.json")
                || name.starts_with(".prettierrc")
                || name.starts_with(".golangci.")
                || (name.starts_with("tsconfig") && name.ends_with(".json"))
        }
    }
}

/// Whether a file's rules live in tables beside other settings, so an edit counts as a rule
/// change only when it changes those tables (see [`rule_tables`]).
pub fn has_rule_tables(rel: &str) -> bool {
    matches!(
        rel.rsplit('/').next(),
        Some("Cargo.toml" | "pyproject.toml")
    )
}

/// The lint tables of a `Cargo.toml` or `pyproject.toml` (`[lints*]`, `[*.lints*]` and a
/// `lints` key; `[tool.ruff*]`, `[tool.mypy*]`, `[tool.pyright*]`), header and body lines,
/// blank lines dropped. Two versions of a file with the same rule tables set the same rules.
pub fn rule_tables(text: &str) -> String {
    let is_rule_header = |h: &str| {
        let h = h.trim_matches(|c| c == '[' || c == ']' || c == ' ');
        h == "lints"
            || h.starts_with("lints.")
            || h.contains(".lints")
            || ["tool.ruff", "tool.mypy", "tool.pyright"]
                .iter()
                .any(|t| h == *t || h.starts_with(&format!("{t}.")))
    };
    let mut inside = false;
    let mut out = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            inside = is_rule_header(t);
        }
        if t.is_empty() || !(inside || t.starts_with("lints")) {
            continue;
        }
        out.push_str(t);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_files_by_language() {
        for p in [
            "tests/cli.rs",
            "crates/core/tests/gates.rs",
            "pkg/router_test.go",
            "test_app.py",
            "app/tests/test_models.py",
            "app/models_test.py",
            "src/a.test.ts",
            "src/a.spec.tsx",
            "web/b.test.js",
            "src/__tests__/c.ts",
            "test/helper.js",
        ] {
            assert!(is_test(p), "{p}");
        }
        for p in [
            "src/main.rs",
            "src/testing.rs",
            "src/contest.py",
            "latest/x.go",
            "src/a.ts",
            "attestations/x.md",
        ] {
            assert!(!is_test(p), "{p}");
        }
    }

    #[test]
    fn rule_configs() {
        for p in [
            "clippy.toml",
            "crates/x/.clippy.toml",
            "rustfmt.toml",
            ".eslintrc.json",
            "eslint.config.mjs",
            "biome.json",
            "biome.jsonc",
            ".prettierrc",
            "ruff.toml",
            ".ruff.toml",
            "mypy.ini",
            "pyrightconfig.json",
            ".golangci.yml",
            "tsconfig.json",
            "packages/a/tsconfig.build.json",
            ".github/workflows/ci.yml",
            ".turbid.toml",
        ] {
            assert!(is_rule_config(p, "anything"), "{p}");
        }
        assert!(is_rule_config(
            "Cargo.toml",
            "[workspace.lints.clippy]\nunwrap_used = \"allow\""
        ));
        assert!(!is_rule_config("Cargo.toml", "serde = \"1\""));
        assert!(is_rule_config(
            "pyproject.toml",
            "[tool.ruff.lint]\nignore = [\"E501\"]"
        ));
        assert!(!is_rule_config("pyproject.toml", "version = \"2\""));
        assert!(!is_rule_config("src/config.rs", "lints"));
        assert!(!is_rule_config(".github/CODEOWNERS", "x"));
    }

    #[test]
    fn rule_tables_hold_only_the_rules() {
        let cargo = "[package]\nname = \"x\"\nlints.workspace = true\n\n[lints.clippy]\n\
                     unwrap_used = \"deny\"\n\n[workspace.lints.rust]\nunsafe_code = \"forbid\"\n\n\
                     [dependencies]\nserde = \"1\"\n";
        assert_eq!(
            rule_tables(cargo),
            "lints.workspace = true\n[lints.clippy]\nunwrap_used = \"deny\"\n\
             [workspace.lints.rust]\nunsafe_code = \"forbid\"\n"
        );
        let bumped = cargo.replace("serde = \"1\"", "serde = \"2\"");
        assert_eq!(rule_tables(cargo), rule_tables(&bumped));
        let py = "[project]\nname = \"x\"\n[tool.ruff.lint]\nignore = [\n  \"E501\",\n]\n\
                  [[tool.mypy.overrides]]\nmodule = \"a\"\n[tool.pytest.ini_options]\nx = 1\n";
        assert_eq!(
            rule_tables(py),
            "[tool.ruff.lint]\nignore = [\n\"E501\",\n]\n[[tool.mypy.overrides]]\nmodule = \"a\"\n"
        );
        assert!(has_rule_tables("crates/x/Cargo.toml") && has_rule_tables("pyproject.toml"));
        assert!(!has_rule_tables("clippy.toml"));
    }
}
