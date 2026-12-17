//! Lint, dead-code and duplication findings as (tool, rule, file) counts, so a gate blocks only
//! when a count rises above the baseline taken at the session's first edit.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub tool: String,
    pub rule: String,
    pub file: String,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("bad pattern {pattern}: {e}"))
}

/// The tools `parse` knows, as they appear in a command.
const TOOLS: &[&str] = &[
    "clippy",
    "ruff",
    "eslint",
    "biome",
    "golangci-lint",
    "vet",
    "tsc",
    "pyright",
    "mypy",
    "vulture",
    "knip",
    "jscpd",
];

/// The tool a command runs, as `parse` knows it (`generic` when none matches).
pub fn tool_of(command: &str) -> String {
    command
        .split_whitespace()
        .find(|w| TOOLS.contains(w))
        .unwrap_or("generic")
        .to_string()
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| re(r"\x1b\[[0-9;]*m"));
/// `path:line[:col]: rest`, the shape most tools print.
static PATH_LINE: LazyLock<Regex> = LazyLock::new(|| re(r"^(\S+?):(\d+)(?::\d+)?:?\s+(.*)$"));
static CLIPPY_HEAD: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:warning|error)(?:\[\w+\])?: (.*)$"));
static CLIPPY_AT: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*--> (\S+?):\d+:\d+"));
static CLIPPY_RULE: LazyLock<Regex> =
    LazyLock::new(|| re(r"= note: `(?:#\[(?:warn|deny|forbid)\(([\w:]+)\)\]|-[DWF] ([\w:-]+))`"));
static SHORT_DIAG: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:warning|error)(?:\[\w+\])?: (.*)$"));
static RUFF_RULE: LazyLock<Regex> = LazyLock::new(|| re(r"^([A-Z]+[0-9]+)\b"));
static TRAILING_PAREN: LazyLock<Regex> = LazyLock::new(|| re(r"\(([\w./-]+)\)\s*$"));
static TRAILING_BRACKET: LazyLock<Regex> = LazyLock::new(|| re(r"\[([\w./@-]+)\]\s*$"));
static ESLINT_RULE: LazyLock<Regex> = LazyLock::new(|| re(r"\[\w+/(.+)\]\s*$"));
static BIOME: LazyLock<Regex> = LazyLock::new(|| re(r"^::\w+ title=([^,]+),file=([^,]+),"));
static TSC: LazyLock<Regex> = LazyLock::new(|| re(r"^(\S+?)\(\d+,\d+\): \w+ (TS\d+):"));
static PYRIGHT: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*(\S+?):\d+:\d+ - \w+: "));
static VULTURE: LazyLock<Regex> = LazyLock::new(|| re(r"^(unused \w+|unreachable code)"));
static KNIP_SECTION: LazyLock<Regex> = LazyLock::new(|| re(r"^([A-Z][\w ]+?) \(\d+\)$"));
static JSCPD_FILE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\s*(?:- )?(\S+) \[\d+:\d+ - \d+:\d+\]"));

/// The findings in a tool's output; lines that are not findings are skipped.
pub fn parse(tool: &str, output: &str) -> Vec<Finding> {
    let clean = ANSI.replace_all(output, "");
    let found = |rule: &str, file: &str| Finding {
        tool: tool.to_string(),
        rule: rule.to_string(),
        file: file.trim_start_matches("./").to_string(),
    };
    match tool {
        "clippy" => parse_clippy(&clean, &found),
        "knip" => parse_knip(&clean, &found),
        "jscpd" => {
            let mut out = Vec::new();
            let mut in_clone = false;
            for line in clean.lines() {
                if line.starts_with("Clone found") {
                    in_clone = true;
                } else if let Some(c) = JSCPD_FILE.captures(line).filter(|_| in_clone) {
                    out.push(found("duplication", &c[1]));
                } else {
                    in_clone = false;
                }
            }
            out
        }
        _ => clean
            .lines()
            .filter_map(|line| one_line(tool, line).map(|(rule, file)| found(&rule, &file)))
            .collect(),
    }
}

/// A one-line finding of the tools that print one per line.
fn one_line(tool: &str, line: &str) -> Option<(String, String)> {
    match tool {
        "biome" => {
            let c = BIOME.captures(line)?;
            return Some((c[1].to_string(), c[2].to_string()));
        }
        "tsc" => {
            let c = TSC.captures(line)?;
            return Some((c[2].to_string(), c[1].to_string()));
        }
        "pyright" => {
            let c = PYRIGHT.captures(line)?;
            let rule = TRAILING_PAREN
                .captures(line)
                .map_or("pyright".to_string(), |r| r[1].to_string());
            return Some((rule, c[1].to_string()));
        }
        _ => {}
    }
    let c = PATH_LINE.captures(line)?;
    let (file, rest) = (c[1].to_string(), &c[3]);
    let rule = match tool {
        "ruff" => RUFF_RULE.captures(rest)?[1].to_string(),
        "eslint" => ESLINT_RULE.captures(rest)?[1].to_string(),
        "golangci-lint" => TRAILING_PAREN.captures(rest)?[1].to_string(),
        "mypy" => TRAILING_BRACKET.captures(rest)?[1].to_string(),
        "vulture" => {
            // At 100% confidence an "unused variable" is a function parameter: part of the
            // signature (an interface method's arguments), not dead code.
            if rest.contains("unused variable") && rest.contains("(100% confidence)") {
                return None;
            }
            VULTURE.captures(rest)?[1].to_string()
        }
        "vet" => "vet".to_string(),
        _ => "lint".to_string(),
    };
    Some((rule, file))
}

/// rustc and clippy diagnostics: the default format (the rule from its `= note:` line), or
/// `--message-format short` (no rule: the message stands in for it).
fn parse_clippy(out: &str, found: &dyn Fn(&str, &str) -> Finding) -> Vec<Finding> {
    let mut findings = Vec::new();
    // The open diagnostic: its message, and its file once its `-->` line is seen.
    let mut open: Option<(String, Option<String>)> = None;
    let close = |open: &mut Option<(String, Option<String>)>, findings: &mut Vec<Finding>| {
        if let Some((msg, Some(file))) = open.take() {
            findings.push(found(&msg, &file));
        }
    };
    for line in out.lines() {
        if let Some(c) = PATH_LINE.captures(line)
            && let Some(d) = SHORT_DIAG.captures(&c[3])
        {
            close(&mut open, &mut findings);
            findings.push(found(&d[1], &c[1]));
        } else if let Some(c) = CLIPPY_HEAD.captures(line) {
            close(&mut open, &mut findings);
            open = Some((c[1].to_string(), None));
        } else if let Some(c) = CLIPPY_AT.captures(line) {
            if let Some((_, file @ None)) = &mut open {
                *file = Some(c[1].to_string());
            }
        } else if let Some(c) = CLIPPY_RULE.captures(line)
            && let Some((msg, Some(_))) = &mut open
        {
            let rule = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
            *msg = rule.replace('-', "_");
            close(&mut open, &mut findings);
        }
    }
    close(&mut open, &mut findings);
    findings
}

/// `knip --reporter compact`: a `Section (n)` header, then one line per file, `file: a, b` for
/// the named items in it (one finding each).
fn parse_knip(out: &str, found: &dyn Fn(&str, &str) -> Finding) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut section: Option<String> = None;
    for line in out.lines().map(str::trim) {
        if let Some(c) = KNIP_SECTION.captures(line) {
            section = Some(c[1].to_lowercase());
            continue;
        }
        let (Some(rule), false) = (&section, line.is_empty()) else {
            continue;
        };
        match line.split_once(": ") {
            Some((file, items)) => {
                for _ in items.split(',').filter(|i| !i.trim().is_empty()) {
                    findings.push(found(rule, file));
                }
            }
            None => findings.push(found(rule, line)),
        }
    }
    findings
}

fn key(f: &Finding) -> String {
    format!("{}\t{}\t{}", f.tool, f.rule, f.file)
}

/// Finding counts keyed `tool\trule\tfile`.
pub fn counts(findings: &[Finding]) -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    for f in findings {
        *out.entry(key(f)).or_insert(0) += 1;
    }
    out
}

/// The findings of each key whose count rose above the baseline.
pub fn new_findings(baseline: &BTreeMap<String, u32>, current: &[Finding]) -> Vec<Finding> {
    let now = counts(current);
    current
        .iter()
        .filter(|f| {
            let k = key(f);
            now.get(&k).copied().unwrap_or(0) > baseline.get(&k).copied().unwrap_or(0)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(tool: &str, out: &str) -> Vec<(String, String)> {
        parse(tool, out)
            .into_iter()
            .map(|f| {
                assert_eq!(f.tool, tool);
                (f.rule, f.file)
            })
            .collect()
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
    }

    /// Recorded from `cargo clippy` 1.99 (warnings, the default format).
    const CLIPPY: &str = "warning: function `unused` is never used
 --> src/lib.rs:1:4
  |
1 | fn unused() {}
  |    ^^^^^^
  |
  = note: `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default

warning: unneeded `return` statement
 --> src/lib.rs:2:50
  |
2 | pub fn f(v: Vec<u8>) -> usize { let x = v.len(); return x; }
  |                                                  ^^^^^^^^
  |
  = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.99.0/index.html#needless_return
  = note: `#[warn(clippy::needless_return)]` on by default
help: remove `return`
  |
2 - pub fn f(v: Vec<u8>) -> usize { let x = v.len(); return x; }
2 + pub fn f(v: Vec<u8>) -> usize { let x = v.len(); x}
  |

warning: `fx` (lib) generated 2 warnings
";

    /// Recorded from `cargo clippy -- -D warnings` 1.99.
    const CLIPPY_DENY: &str = "error: function `unused` is never used
 --> src/lib.rs:1:4
  = note: `-D dead-code` implied by `-D warnings`
error: unneeded `return` statement
 --> src/lib.rs:2:50
  = note: `-D clippy::needless-return` implied by `-D warnings`
error: could not compile `fx` (lib) due to 2 previous errors
";

    #[test]
    fn clippy_findings_take_their_rule_from_the_note() {
        let want = pairs(&[
            ("dead_code", "src/lib.rs"),
            ("clippy::needless_return", "src/lib.rs"),
        ]);
        assert_eq!(rules("clippy", CLIPPY), want);
        assert_eq!(rules("clippy", CLIPPY_DENY), want);
        // `--message-format short` has no rule: the message stands in for it.
        assert_eq!(
            rules(
                "clippy",
                "src/lib.rs:1:4: warning: function `unused` is never used\n"
            ),
            pairs(&[("function `unused` is never used", "src/lib.rs")])
        );
    }

    // The fixtures below follow each tool's documented one-line format.

    #[test]
    fn python_tools() {
        assert_eq!(
            rules(
                "ruff",
                "app/a.py:1:8: F401 [*] `os` imported but unused\n\
                 app/a.py:9:5: C901 `f` is too complex (12 > 10)\nFound 2 errors.\n"
            ),
            pairs(&[("F401", "app/a.py"), ("C901", "app/a.py")])
        );
        assert_eq!(
            rules(
                "pyright",
                "/r/app/a.py:3:5 - error: \"x\" is not defined (reportUndefinedVariable)\n\
                 1 error, 0 warnings, 0 informations \n"
            ),
            pairs(&[("reportUndefinedVariable", "/r/app/a.py")])
        );
        assert_eq!(
            rules(
                "mypy",
                "app/a.py:3: error: Name \"x\" is not defined  [name-defined]\n\
                 Found 1 error in 1 file (checked 2 source files)\n"
            ),
            pairs(&[("name-defined", "app/a.py")])
        );
        assert_eq!(
            rules(
                "vulture",
                "app/a.py:3: unused function 'f' (60% confidence)\n\
                 app/b.py:1: unused import 'os' (90% confidence)\n"
            ),
            pairs(&[
                ("unused function", "app/a.py"),
                ("unused import", "app/b.py")
            ])
        );
    }

    #[test]
    fn ts_tools() {
        assert_eq!(
            rules(
                "eslint",
                "/r/src/a.ts:1:7: 'x' is assigned a value but never used. \
                 [Error/@typescript-eslint/no-unused-vars]\n\n1 problem\n"
            ),
            pairs(&[("@typescript-eslint/no-unused-vars", "/r/src/a.ts")])
        );
        assert_eq!(
            rules(
                "biome",
                "::error title=lint/suspicious/noDebugger,file=src/a.ts,line=1,endLine=1,\
                 col=1,endColumn=9::This is an unexpected use of the debugger statement.\n"
            ),
            pairs(&[("lint/suspicious/noDebugger", "src/a.ts")])
        );
        assert_eq!(
            rules(
                "tsc",
                "src/a.ts(3,7): error TS2322: Type 'string' is not assignable to type 'number'.\n"
            ),
            pairs(&[("TS2322", "src/a.ts")])
        );
        assert_eq!(
            rules(
                "knip",
                "Unused files (1)\nsrc/old.ts\nUnused exports (2)\nsrc/a.ts: foo, bar\n"
            ),
            pairs(&[
                ("unused files", "src/old.ts"),
                ("unused exports", "src/a.ts"),
                ("unused exports", "src/a.ts"),
            ])
        );
    }

    #[test]
    fn go_tools() {
        assert_eq!(
            rules(
                "golangci-lint",
                "main.go:10:6: func `unused` is unused (unused)\n\
                 main.go:20:1: cognitive complexity 31 of func `f` is high (> 30) (gocognit)\n\
                 2 issues:\n* unused: 1\n"
            ),
            pairs(&[("unused", "main.go"), ("gocognit", "main.go")])
        );
        assert_eq!(
            rules(
                "vet",
                "# example.com/m\n./main.go:5:2: fmt.Printf format %d has arg s of wrong type string\n"
            ),
            pairs(&[("vet", "main.go")])
        );
    }

    #[test]
    fn jscpd_counts_each_file_of_a_clone() {
        let out = "Clone found (typescript):\n \u{1b}[1m- src/a.ts\u{1b}[22m [1:1 - 10:2] (9 lines, 80 tokens)\n   src/b.ts [5:1 - 14:2]\n\nFound 1 clones.\n";
        assert_eq!(
            rules("jscpd", out),
            pairs(&[("duplication", "src/a.ts"), ("duplication", "src/b.ts")])
        );
    }

    #[test]
    fn unknown_tools_read_path_line_lines() {
        assert_eq!(
            rules("generic", "./x/a.c:3:1: something wrong\nnoise\n"),
            pairs(&[("lint", "x/a.c")])
        );
    }

    #[test]
    fn vulture_skips_unused_parameters() {
        let out = "m/store.py:53: unused variable 'store_uri' (100% confidence)\n\
                   m/store.py:9: unused import 'os' (90% confidence)\n\
                   m/span.py:49: unused variable 'LLM' (60% confidence)\n\
                   m/span.py:80: unreachable code after 'return' (100% confidence)\n";
        let rules: Vec<String> = parse("vulture", out).into_iter().map(|f| f.rule).collect();
        assert_eq!(
            rules,
            ["unused import", "unused variable", "unreachable code"]
        );
    }

    #[test]
    fn the_tool_comes_from_the_command() {
        for (cmd, tool) in [
            ("cargo clippy --all-targets -- -D warnings", "clippy"),
            ("npx --no-install knip --reporter compact", "knip"),
            ("npx --no-install eslint -f unix {file}", "eslint"),
            ("uv run ruff check --output-format concise {file}", "ruff"),
            ("golangci-lint run ./...", "golangci-lint"),
            ("go vet ./...", "vet"),
            ("vulture {files}", "vulture"),
            ("vulture --min-confidence 80 {files}", "vulture"),
            ("make lint", "generic"),
        ] {
            assert_eq!(tool_of(cmd), tool, "{cmd}");
        }
    }

    #[test]
    fn only_counts_that_rose_are_new() {
        let f = |rule: &str, file: &str| Finding {
            tool: "ruff".into(),
            rule: rule.into(),
            file: file.into(),
        };
        let baseline = counts(&[f("F401", "a.py"), f("F401", "a.py"), f("E501", "b.py")]);
        assert_eq!(baseline.get("ruff\tF401\ta.py"), Some(&2));
        // Same count, a lower count, and a key that went away: nothing new.
        assert!(new_findings(&baseline, &[f("F401", "a.py"), f("F401", "a.py")]).is_empty());
        // One more F401 in a.py, and a new rule in b.py.
        let current = [
            f("F401", "a.py"),
            f("F401", "a.py"),
            f("F401", "a.py"),
            f("E501", "b.py"),
            f("C901", "b.py"),
        ];
        let new = new_findings(&baseline, &current);
        assert_eq!(new.len(), 4, "{new:?}");
        assert!(new.contains(&f("C901", "b.py")));
        assert!(!new.contains(&f("E501", "b.py")));
    }
}
