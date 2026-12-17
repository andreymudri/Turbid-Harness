//! The failure lines of a check or test command's output, normalized so that a failure that was
//! there before a session is recognized after the session's edits move it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What one suite command did on the untouched tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub code: i32,
    pub lines: Vec<String>,
}

/// The normalized failure lines of `output`: the first tool pattern that matches anything
/// (pytest, then mypy and pyright, then cargo), else the generic error lines.
pub fn lines(output: &str) -> Vec<String> {
    let all: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tools: [fn(&str) -> bool; 3] = [pytest, typecheck, cargo];
    for matches in tools {
        let found: Vec<String> = all
            .iter()
            .filter(|l| matches(l))
            .map(|l| normalize(l))
            .collect();
        if !found.is_empty() {
            return found;
        }
    }
    all.iter()
        .filter(|l| generic(l))
        .map(|l| normalize(l))
        .collect()
}

fn pytest(l: &str) -> bool {
    l.starts_with("FAILED ") || l.starts_with("ERROR ")
}

fn typecheck(l: &str) -> bool {
    l.contains(": error: ") || l.contains(" - error: ")
}

fn cargo(l: &str) -> bool {
    (l.starts_with("test ") && l.ends_with("FAILED"))
        || l.starts_with("error[E")
        || l.starts_with("error: ")
}

fn generic(l: &str) -> bool {
    ["error", "Error", "ERROR", "FAIL", "panicked"]
        .iter()
        .any(|w| l.contains(w))
}

/// Drops what changes between runs of the same failure: hex addresses, and digit runs that
/// start a token (after `:`, `(`, whitespace or the line start), such as line and column
/// numbers, durations and counts. Digits inside names (`test_f2`, `[1-2]`) stay. Whitespace
/// collapses.
pub fn normalize(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(c) = chars.next() {
        let starts_token = prev.is_none_or(|p| p == ':' || p == '(' || p.is_whitespace());
        if c.is_ascii_digit() && starts_token {
            if c == '0' && chars.peek() == Some(&'x') {
                chars.next();
                while chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    chars.next();
                }
            } else {
                while chars
                    .peek()
                    .is_some_and(|d| d.is_ascii_digit() || *d == '.')
                {
                    chars.next();
                }
            }
            out.push('#');
            prev = Some('#');
            continue;
        }
        if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    out.trim().to_string()
}

/// The lines of `now` that `baseline` does not cover, counted as a multiset: a second copy of
/// an old line is new.
pub fn new_lines(baseline: &[String], now: &[String]) -> Vec<String> {
    let mut left: BTreeMap<&str, usize> = BTreeMap::new();
    for l in baseline {
        *left.entry(l.as_str()).or_default() += 1;
    }
    now.iter()
        .filter(|l| match left.get_mut(l.as_str()) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

/// Whether a failing run with failure lines `now` only repeats what `base` already failed
/// with. A failure with no recognizable lines is old only if the baseline had none either.
pub fn is_old(base: &Baseline, now: &[String]) -> bool {
    if base.code == 0 {
        return false;
    }
    if now.is_empty() {
        return base.lines.is_empty();
    }
    new_lines(&base.lines, now).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn pytest_summary_lines() {
        let out = "....F\n=== short test summary info ===\n\
                   FAILED tests/t.py::test_a - assert 1 == 2\nERROR tests/u.py\n\
                   3 failed, 2 passed in 0.52s\n";
        assert_eq!(
            lines(out),
            v(&[
                "FAILED tests/t.py::test_a - assert # == #",
                "ERROR tests/u.py"
            ])
        );
    }

    #[test]
    fn mypy_and_pyright() {
        let mypy = "a.py:40: error: Name \"x\" is not defined  [name-defined]\n\
                    Found 1 error in 1 file (checked 3 source files)\n";
        assert_eq!(
            lines(mypy),
            v(&["a.py:#: error: Name \"x\" is not defined [name-defined]"])
        );
        assert_eq!(
            lines("/r/a.py:40:5 - error: X\n"),
            v(&["/r/a.py:#:# - error: X"])
        );
    }

    #[test]
    fn cargo_lines() {
        let out = "running 2 tests\ntest tests::t1 ... FAILED\ntest tests::t2 ... ok\n\
                   error[E0425]: cannot find value `x` in this scope\n";
        assert_eq!(
            lines(out),
            v(&[
                "test tests::t1 ... FAILED",
                "error[E0425]: cannot find value `x` in this scope"
            ])
        );
    }

    #[test]
    fn generic_fallback() {
        let out = "> sphinx@1.0 test\n> jasmine-browser-runner runSpecs\n\
                   Error: Cannot find module 'jasmine-browser-runner'\n";
        assert_eq!(
            lines(out),
            v(&["Error: Cannot find module 'jasmine-browser-runner'"])
        );
    }

    #[test]
    fn digits_inside_names_stay() {
        assert_eq!(normalize("test_f2[1-2] x86"), "test_f2[1-2] x86");
        assert_eq!(
            normalize("at 0x7ffd12 took 12.5s on line 40"),
            "at # took #s on line #"
        );
        assert_eq!(normalize("  a   b  "), "a b");
    }

    #[test]
    fn moved_line_is_the_same() {
        assert_eq!(
            normalize("a.py:40: error: X"),
            normalize("a.py:50: error: X")
        );
        assert_ne!(
            normalize("a.py:40: error: X"),
            normalize("b.py:40: error: X")
        );
    }

    #[test]
    fn new_lines_is_a_multiset() {
        assert_eq!(new_lines(&v(&["a"]), &v(&["a", "a", "b"])), v(&["a", "b"]));
        assert!(new_lines(&v(&["a", "b"]), &v(&["b"])).is_empty());
    }

    #[test]
    fn old_only_when_covered() {
        let base = Baseline {
            code: 1,
            lines: v(&["a"]),
        };
        assert!(is_old(&base, &v(&["a"])));
        assert!(!is_old(&base, &v(&["a", "b"])));
        assert!(!is_old(
            &Baseline {
                code: 0,
                lines: vec![]
            },
            &v(&["a"])
        ));
        assert!(!is_old(&base, &[]));
        assert!(is_old(
            &Baseline {
                code: 2,
                lines: vec![]
            },
            &[]
        ));
    }
}
