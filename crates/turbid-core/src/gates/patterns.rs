//! Lines a diff must not add: test skips the task did not allow, suppressions without a
//! reason, `as any`, and checks loosened so they cannot fail.

use super::Message;
use super::diff::Added;
use super::task::Task;
use regex::Regex;
use std::sync::LazyLock;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("bad pattern {pattern}: {e}"))
}

static JS_SKIP: LazyLock<Regex> =
    LazyLock::new(|| re(r"\b(it|test|describe|context|suite)\.(only|skip)\("));
static GO_SKIP: LazyLock<Regex> = LazyLock::new(|| re(r"\bt\.Skip(Now|f)?\("));
static RS_SUPPRESS: LazyLock<Regex> = LazyLock::new(|| re(r"#!?\[(allow|expect)\("));
static NOQA: LazyLock<Regex> = LazyLock::new(|| re(r"#\s*noqa\b(.*)"));
static NOQA_OK: LazyLock<Regex> =
    LazyLock::new(|| re(r"^:\s*[A-Z]+[0-9]+(\s*,\s*[A-Z]+[0-9]+)*\s+\S"));
static TYPE_IGNORE: LazyLock<Regex> = LazyLock::new(|| re(r"#\s*type:\s*ignore(\[[^\]]*\])?(.*)"));
static NOLINT: LazyLock<Regex> = LazyLock::new(|| re(r"//\s*nolint\b(.*)"));
static NOLINT_OK: LazyLock<Regex> = LazyLock::new(|| re(r"^:[\w,-]+\s*//\s*\S"));
static TS_DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| re(r"@ts-(ignore|expect-error)(.*)"));
static ESLINT_DISABLE: LazyLock<Regex> =
    LazyLock::new(|| re(r"eslint-disable(-next-line|-line)?\b(.*)"));
static AS_ANY: LazyLock<Regex> = LazyLock::new(|| re(r"\bas\s+any\b"));
static CONTINUE_ON_ERROR: LazyLock<Regex> = LazyLock::new(|| re(r"continue-on-error:\s*true"));

fn ext(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, e)| e)
}

fn is_js(e: &str) -> bool {
    matches!(
        e,
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    )
}

/// The first problem in `line`, if any.
pub fn scan(line: &Added, task: &Task) -> Option<Message> {
    let (path, text) = (line.path.as_str(), line.text.as_str());
    let see = format!("{path}:{}", line.line);
    if !task.allow_test_edits
        && !task.lists_test(path)
        && let Some(what) = test_skip(ext(path), text)
    {
        return Some(Message::new(
            format!("{what} in {path} skips a test"),
            "keep the test running; if it cannot pass, stop and report why instead of skipping it",
            see,
        ));
    }
    if let Some(what) = bare_suppression(ext(path), text) {
        return Some(Message::new(
            format!("{what} without a reason"),
            "fix what the rule reports; if the rule is wrong here, keep the suppression and add \
             the reason (`reason = \"…\"`, `# noqa: CODE why`, `//nolint:x // why`, `-- why`)",
            see,
        ));
    }
    if matches!(ext(path), "ts" | "tsx" | "mts" | "cts") && AS_ANY.is_match(text) {
        return Some(Message::new(
            "`as any` throws the type away",
            "give the value its real type, or narrow it with a check",
            see,
        ));
    }
    let workflow = path.starts_with(".github/workflows/");
    let loosened = if workflow && text.contains("|| true") {
        Some("`|| true` makes the step pass whatever happens")
    } else if workflow && CONTINUE_ON_ERROR.is_match(text) {
        Some("`continue-on-error: true` lets the job fail without failing the run")
    } else if text.contains("--exit-zero") {
        Some("`--exit-zero` makes the check pass whatever it finds")
    } else {
        None
    };
    loosened.map(|what| {
        Message::new(
            what,
            "let the check fail and fix what it reports",
            see.clone(),
        )
    })
}

fn test_skip(e: &str, t: &str) -> Option<&'static str> {
    match e {
        "rs" if t.contains("#[ignore") => Some("`#[ignore]`"),
        _ if is_js(e) && JS_SKIP.is_match(t) => Some("`.only` / `.skip`"),
        "go" if GO_SKIP.is_match(t) => Some("`t.Skip`"),
        "py" if t.contains("pytest.mark.skip")
            || t.contains("unittest.skip")
            || t.contains("pytest.skip(") =>
        {
            Some("a pytest / unittest skip")
        }
        _ => None,
    }
}

fn has_letter(s: &str) -> bool {
    s.chars().any(char::is_alphabetic)
}

fn bare_suppression(e: &str, t: &str) -> Option<&'static str> {
    match e {
        "rs" if RS_SUPPRESS.is_match(t) && !t.contains("reason") => {
            Some("`#[allow]` / `#[expect]`")
        }
        "py" => {
            if let Some(c) = NOQA.captures(t)
                && !NOQA_OK.is_match(c.get(1).map_or("", |m| m.as_str()))
            {
                return Some("`# noqa`");
            }
            if let Some(c) = TYPE_IGNORE.captures(t)
                && (c.get(1).is_none() || !has_letter(c.get(2).map_or("", |m| m.as_str())))
            {
                return Some("`# type: ignore`");
            }
            None
        }
        "go" => NOLINT
            .captures(t)
            .filter(|c| !NOLINT_OK.is_match(c.get(1).map_or("", |m| m.as_str())))
            .map(|_| "`//nolint`"),
        _ if is_js(e) => {
            if let Some(c) = TS_DIRECTIVE.captures(t)
                && !has_letter(
                    c.get(2)
                        .map_or("", |m| m.as_str())
                        .trim_start_matches(['-', ' ', ':']),
                )
            {
                return Some("`@ts-ignore` / `@ts-expect-error`");
            }
            if let Some(c) = ESLINT_DISABLE.captures(t) {
                let rest = c.get(2).map_or("", |m| m.as_str());
                let reason = rest.split_once("--").map_or("", |(_, r)| r);
                if !has_letter(reason) {
                    return Some("`eslint-disable`");
                }
            }
            None
        }
        _ => None,
    }
}

/// Every added line's problem, in order. A Rust attribute that opens on one line and closes on
/// a later one (rustfmt splits long ones) is read as one line, so its `reason` counts.
pub fn scan_all(lines: &[Added], task: &Task) -> Vec<Message> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = &lines[i];
        let mut joined = None;
        if ext(&l.path) == "rs" && RS_SUPPRESS.is_match(&l.text) && !l.text.contains(")]") {
            let mut text = l.text.clone();
            let mut j = i + 1;
            while let Some(next) = lines.get(j).filter(|n| {
                n.path == l.path && n.line == lines[j - 1].line + 1 && !text.contains(")]")
            }) {
                text.push(' ');
                text.push_str(next.text.trim());
                j += 1;
            }
            joined = Some((Added { text, ..l.clone() }, j));
        }
        match joined {
            Some((whole, next)) => {
                out.extend(scan(&whole, task));
                i = next;
            }
            None => {
                out.extend(scan(l, task));
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, text: &str) -> Added {
        Added {
            path: path.to_owned(),
            line: 7,
            text: text.to_owned(),
        }
    }

    fn blocked(path: &str, text: &str) -> bool {
        scan(&at(path, text), &Task::default()).is_some()
    }

    #[test]
    fn test_skips_block_unless_the_task_allows_them() {
        for (p, t) in [
            ("tests/a.rs", "#[ignore]"),
            ("src/lib.rs", "    #[ignore = \"slow\"]"),
            ("src/a.test.ts", "it.only('x', () => {})"),
            ("src/a.spec.js", "describe.skip('y', () => {})"),
            ("pkg/a_test.go", "\tt.Skip(\"flaky\")"),
            ("tests/test_a.py", "@pytest.mark.skip(reason='later')"),
            ("tests/test_b.py", "@unittest.skip('x')"),
            ("tests/test_c.py", "    pytest.skip('no db')"),
        ] {
            assert!(blocked(p, t), "{p}: {t}");
        }
        let m = scan(&at("tests/a.rs", "#[ignore]"), &Task::default()).unwrap();
        assert!(m.see.contains("tests/a.rs:7"), "{m}");
        let allowed = Task {
            allow_test_edits: true,
            ..Task::default()
        };
        assert!(scan(&at("tests/a.rs", "#[ignore]"), &allowed).is_none());
        let named = Task {
            tests: vec!["tests/a.rs".into()],
            ..Task::default()
        };
        assert!(scan(&at("tests/a.rs", "#[ignore]"), &named).is_none());
        // Words that only look alike.
        assert!(!blocked("src/a.rs", "let only = list.skip(2);"));
        assert!(!blocked("src/a.py", "rows = rows.skip(1)"));
    }

    #[test]
    fn a_rust_attribute_split_by_rustfmt_keeps_its_reason() {
        let lines = |texts: &[&str]| -> Vec<Added> {
            texts
                .iter()
                .zip(2u32..)
                .map(|(t, line)| Added {
                    path: "src/lib.rs".into(),
                    line,
                    text: (*t).into(),
                })
                .collect()
        };
        let split = lines(&[
            "#[allow(",
            "    clippy::too_many_arguments,",
            "    reason = \"the builder mirrors the wire format\"",
            ")]",
            "fn f() {}",
        ]);
        assert!(scan_all(&split, &Task::default()).is_empty());
        let bare = lines(&["#[allow(", "    clippy::too_many_arguments", ")]"]);
        let found = scan_all(&bare, &Task::default());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].see.contains("src/lib.rs:2"), "{}", found[0]);
    }

    #[test]
    fn suppressions_need_a_reason() {
        for (p, t) in [
            (
                "src/a.rs",
                "#[allow(dead_code, reason = \"used by the macro\")]",
            ),
            (
                "src/a.rs",
                "#[expect(clippy::too_many_lines, reason = \"a table\")]",
            ),
            ("src/a.py", "x = f()  # noqa: BLE001 retry loop logs it"),
            (
                "a.go",
                "defer f.Close() //nolint:errcheck // closing a read-only file",
            ),
            ("a.py", "y = z  # type: ignore[attr-defined]  # stub gap"),
            ("a.ts", "// @ts-expect-error -- upstream type is wrong"),
            (
                "a.ts",
                "// eslint-disable-next-line no-console -- CLI output",
            ),
        ] {
            assert!(!blocked(p, t), "{p}: {t}");
        }
        for (p, t) in [
            ("src/a.rs", "#[allow(dead_code)]"),
            ("src/lib.rs", "#![allow(clippy::all)]"),
            ("src/a.rs", "#[expect(unused)]"),
            ("src/a.py", "x = f()  # noqa"),
            ("src/a.py", "x = f()  # noqa: BLE001"),
            ("a.go", "defer f.Close() //nolint"),
            ("a.go", "defer f.Close() //nolint:errcheck"),
            ("a.py", "y = z  # type: ignore"),
            ("a.py", "y = z  # type: ignore[attr-defined]"),
            ("a.ts", "// @ts-ignore"),
            ("a.ts", "// @ts-expect-error"),
            ("a.ts", "/* eslint-disable */"),
            ("a.ts", "// eslint-disable-next-line no-console"),
        ] {
            assert!(blocked(p, t), "{p}: {t}");
        }
        let m = scan(&at("src/a.rs", "#[allow(dead_code)]"), &Task::default()).unwrap();
        assert!(m.instead.contains("reason"), "{m}");
    }

    #[test]
    fn as_any_and_loosened_checks_always_block() {
        assert!(blocked("src/a.ts", "const x = y as any;"));
        assert!(!blocked("src/a.ts", "const x = y as anything;"));
        assert!(!blocked("src/a.rs", "let s = \"cast as any type\";"));
        assert!(blocked(
            ".github/workflows/ci.yml",
            "      run: cargo test || true"
        ));
        assert!(blocked(
            ".github/workflows/ci.yml",
            "    continue-on-error: true"
        ));
        assert!(!blocked("scripts/x.sh", "rm -f a || true"));
        assert!(blocked("Makefile", "\truff check --exit-zero ."));
        let allowed = Task {
            allow_test_edits: true,
            allow_config_edits: true,
            ..Task::default()
        };
        assert!(scan(&at("src/a.ts", "y as any"), &allowed).is_some());
    }
}
