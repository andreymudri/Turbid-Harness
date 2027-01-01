//! The failure lines of a check or test command's output, normalized so that a failure that was
//! there before a session is recognized after the session's edits move it.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// What one suite command did on the untouched tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub code: i32,
    pub lines: Vec<String>,
    /// The run stopped before any test ran (pytest's collection errors): which tests failed
    /// before the session is unknown.
    #[serde(default)]
    pub unran: bool,
}

impl Baseline {
    /// The baseline of a run with exit `code` and `output`.
    pub fn of(code: i32, output: &str) -> Self {
        Self {
            code,
            lines: lines(output),
            unran: stopped_before_tests(output),
        }
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("bad pattern {pattern}: {e}"))
}

/// pytest's summary line, with or without the `=` rule (`-q` prints it bare): counts, then
/// the time.
static PYTEST_SUMMARY: LazyLock<Regex> =
    LazyLock::new(|| re(r"^=*\s*(\d+ [a-z]+(?:, \d+ [a-z]+)* in [\d.]+s\b.*?)\s*=*$"));
static RAN_TESTS: LazyLock<Regex> = LazyLock::new(|| re(r"\b\d+ (passed|failed)\b"));

/// Whether a pytest run stopped at collection: it was interrupted by collection errors, or its
/// summary counts errors and no test that passed or failed.
pub fn stopped_before_tests(output: &str) -> bool {
    let clean = strip_ansi(output);
    if clean.contains("during collection") && clean.contains("Interrupted:") {
        return true;
    }
    // The run's own summary is its last: an earlier one may be a nested run's captured output.
    clean
        .lines()
        .rev()
        .find_map(|l| PYTEST_SUMMARY.captures(l.trim()))
        .is_some_and(|c| c[1].contains("error") && !RAN_TESTS.is_match(&c[1]))
}

/// Why a run failed that says nothing about the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Machine {
    Disk,
    Memory,
    /// The compiler or the linker crashed, or its earlier output is damaged.
    Tool,
}

impl Machine {
    pub fn what(self) -> &'static str {
        match self {
            Self::Disk => "the disk is full",
            Self::Memory => "the machine ran out of memory",
            Self::Tool => "the compiler or the linker crashed, or its build output is damaged",
        }
    }
    /// What may help.
    pub fn instead(self) -> &'static str {
        match self {
            Self::Disk => {
                "do not change the code for this. Delete what this task used, such as this worktree's build output"
            }
            Self::Memory => "do not change the code for this. Run it with fewer jobs",
            Self::Tool => {
                "run it again. If it happens again, delete this worktree's build output and run it once more"
            }
        }
    }
}

/// Whether the machine is why the run failed, from what `output` says. Not when a test failed
/// too: that one may be about the code, or only print such a message.
pub fn machine(output: &str) -> Option<Machine> {
    use Machine::{Disk, Memory, Tool};
    // The cause first: a full disk also makes the tools crash.
    const SIGNS: [(&str, Machine); 14] = [
        ("No space left on device", Disk),
        ("no space on device", Disk),
        ("not enough space on the disk", Disk),
        ("(os error 112)", Disk),
        ("LNK1180", Disk),
        ("Cannot allocate memory", Memory),
        ("paging file is too small", Memory),
        ("(os error 1455)", Memory),
        ("LNK1102", Memory),
        ("error: the compiler unexpectedly panicked", Tool),
        // An access violation, as Windows reports it.
        ("failed: exit code: 0xc0000005", Tool),
        ("LNK1318", Tool),
        ("should have an object file, but doesn't", Tool),
        (
            "required to be available in rlib format, but was not found",
            Tool,
        ),
    ];
    let clean = strip_ansi(output);
    if clean.lines().any(|l| failed_test(l.trim())) {
        return None;
    }
    SIGNS
        .iter()
        .find(|(sign, _)| clean.contains(sign))
        .map(|(_, why)| *why)
}

/// The normalized failure lines of `output`: the first tool pattern that matches anything
/// (pytest, then mypy and pyright, then cargo), else the generic error lines. Colour codes are
/// stripped first, so `--color=yes` output matches like plain output.
pub fn lines(output: &str) -> Vec<String> {
    let clean = strip_ansi(output);
    let all: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tools: [fn(&str) -> bool; 3] = [pytest, typecheck, cargo];
    for (k, matches) in tools.into_iter().enumerate() {
        let (is_pytest, is_cargo) = (k == 0, k == 2);
        let found: Vec<String> = all
            .iter()
            .enumerate()
            .filter(|(_, l)| matches(l))
            .map(|(i, l)| {
                // A cargo error names its place on the next line: keep the file in the key, so
                // the same message in another file is a new failure.
                let at = all.get(i + 1).filter(|n| n.starts_with("--> "));
                match at {
                    Some(at) if is_cargo && l.starts_with("error") => {
                        normalize(&format!("{l} {at}"))
                    }
                    // A pytest failure is its test id: a test that failed before and fails
                    // with another message is still an old failure.
                    _ if is_pytest => normalize(pytest_id(l)),
                    _ => normalize(l),
                }
            })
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

/// `text` without ANSI escape sequences: CSI (`ESC [ … final byte`) and the other escapes
/// (`ESC`, intermediate bytes, final byte).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for d in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&d) {
                    break;
                }
            }
        } else {
            // A two-byte escape, after any intermediate bytes (`ESC ( B` selects a charset).
            while chars
                .peek()
                .is_some_and(|d| ('\u{20}'..='\u{2f}').contains(d))
            {
                chars.next();
            }
            chars.next();
        }
    }
    out
}

/// A pytest line up to the end of its test id: the first ` - ` after the parameters, since a
/// parameter id (`test_p[a - b]`, `test_p[a[1] - b]`) may itself contain ` - ` and brackets.
fn pytest_id(l: &str) -> &str {
    let dash = l.find(" - ").unwrap_or(l.len());
    let from = match l[..dash].find('[') {
        Some(open) => closing(l, open).unwrap_or(dash),
        None => dash,
    };
    match l[from..].find(" - ") {
        Some(at) => &l[..from + at],
        None => l,
    }
}

/// The `]` that closes the `[` at byte `open`.
fn closing(l: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in l[open..].char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open + i);
                }
            }
            _ => {}
        }
    }
    None
}

fn pytest(l: &str) -> bool {
    l.starts_with("FAILED ") || l.starts_with("ERROR ")
}

/// A line that names a failed test: pytest, cargo, Go, then Jest and Vitest.
fn failed_test(l: &str) -> bool {
    pytest(l)
        || (l.starts_with("test ") && l.ends_with("FAILED"))
        || l.starts_with("--- FAIL")
        || l.starts_with("FAIL ")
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

/// The lines of `now` that `base` does not cover, split into those that block and those that
/// cannot be judged: when the baseline run stopped before any test ran, a failed test at the
/// Stop may simply not have run before, so it is unknown rather than new. Errors (pytest's
/// `ERROR` lines, collection errors among them) still block.
pub fn split_new(base: &Baseline, now: &[String]) -> (Vec<String>, Vec<String>) {
    let new = new_lines(&base.lines, now);
    if !base.unran {
        return (new, Vec::new());
    }
    new.into_iter().partition(|l| !l.starts_with("FAILED "))
}

/// Whether a failing run with failure lines `now` only repeats what `base` already failed
/// with (or adds only failures that cannot be judged, see `split_new`). A failure with no
/// recognizable lines is old only if the baseline had none either.
pub fn is_old(base: &Baseline, now: &[String]) -> bool {
    if base.code == 0 {
        return false;
    }
    if now.is_empty() {
        return base.lines.is_empty();
    }
    split_new(base, now).0.is_empty()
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
            v(&["FAILED tests/t.py::test_a", "ERROR tests/u.py"])
        );
    }

    /// Lines of real runs.
    #[test]
    fn a_full_disk_is_not_a_failure_of_the_code() {
        let windows = "error: failed to write query cache to `C:\\t\\query-cache.bin`: There is not \
                       enough space on the disk. (os error 112)\n\
                       error: the compiler unexpectedly panicked. This is a bug\n\
                       error: could not compile `server` (test \"limits\")\n";
        assert_eq!(machine(windows), Some(Machine::Disk));
        let linux = "error: failed to write /t/x.rmeta: No space left on device (os error 28)\n";
        assert_eq!(machine(linux), Some(Machine::Disk));
        let memory = "error: couldn't read x: The paging file is too small for this operation to \
                      complete. (os error 1455)\n";
        assert_eq!(machine(memory), Some(Machine::Memory));
        let llvm = "rustc-LLVM ERROR: IO failure on output stream: no space on device\n";
        assert_eq!(machine(llvm), Some(Machine::Disk));
        for tool in [
            "error: the compiler unexpectedly panicked. This is a bug\n",
            "error: linking with `link.exe` failed: exit code: 0xc0000005\n",
            "error: cached cgu aoxaum7g should have an object file, but doesn't\n",
            "error: crate `npc` required to be available in rlib format, but was not found in this form\n",
        ] {
            assert_eq!(machine(tool), Some(Machine::Tool), "{tool}");
        }
        // A test that failed may be about the code.
        for test in [
            "test store::full ... FAILED",
            "FAILED tests/t.py::test_full - OSError",
            "--- FAIL: TestFull (0.00s)",
            "FAIL  src/store.test.ts",
        ] {
            assert_eq!(machine(&format!("{linux}{test}\n")), None, "{test}");
        }
        assert_eq!(machine("error[E0425]: cannot find value `x`\n"), None);
    }

    #[test]
    fn a_pytest_failure_is_its_test_id() {
        let before = "FAILED tests/t.py::test_a[x-1] - AttributeError: 'None...\n";
        let after = "FAILED tests/t.py::test_a[x-1] - AttributeError: 'Type...\n";
        assert_eq!(lines(before), lines(after));
        assert_eq!(lines(before), v(&["FAILED tests/t.py::test_a[x-1]"]));
        assert_ne!(lines(before), lines("FAILED tests/t.py::test_b - X\n"));
    }

    #[test]
    fn a_run_that_stopped_at_collection() {
        let aborted = "ERROR a/t.py - TypeError: x\n!!! Interrupted: 4 errors during collection !!!\n\
                       ===== 62 skipped, 4 errors in 5.12s =====\n";
        assert!(stopped_before_tests(aborted));
        let only_errors = "\u{1b}[31m==== 3 skipped, 25 warnings, \u{1b}[1m147 errors\u{1b}[0m in 17.88s ====\u{1b}[0m\n";
        assert!(stopped_before_tests(only_errors));
        assert!(!stopped_before_tests(
            "==== 390 failed, 1918 passed in 132.25s ====\n"
        ));
        assert!(!stopped_before_tests(
            "==== 1 failed, 2 errors in 1.0s ====\n"
        ));
        assert!(!stopped_before_tests("error: something\n"));
    }

    #[test]
    fn failed_tests_after_an_unran_baseline_are_unknown_not_new() {
        let base = Baseline::of(
            2,
            "ERROR a/t.py - TypeError: x\n===== 62 skipped, 1 error in 5.12s =====\n",
        );
        assert!(base.unran);
        let now = v(&["ERROR a/t.py", "FAILED b/t.py::test_x"]);
        let (block, unknown) = split_new(&base, &now);
        assert!(block.is_empty(), "{block:?}");
        assert_eq!(unknown, v(&["FAILED b/t.py::test_x"]));
        assert!(is_old(&base, &now));
        // A new collection error still blocks.
        let now = v(&["ERROR a/t.py", "ERROR c/t.py"]);
        assert_eq!(split_new(&base, &now).0, v(&["ERROR c/t.py"]));
        assert!(!is_old(&base, &now));
        // After a baseline whose tests ran, a new failed test blocks.
        let ran = Baseline::of(
            1,
            "FAILED a/t.py::test_a - x\n==== 1 failed, 3 passed in 1s ====\n",
        );
        assert!(!ran.unran);
        assert_eq!(
            split_new(&ran, &v(&["FAILED b/t.py::test_x"])).0,
            v(&["FAILED b/t.py::test_x"])
        );
    }

    #[test]
    fn a_bare_quiet_summary_that_stopped_at_collection() {
        // `pytest -q` prints its summary without the `=` rule.
        assert!(stopped_before_tests("3 skipped, 147 errors in 17.88s\n"));
        assert!(stopped_before_tests(
            "\u{1b}[31m3 skipped, 25 warnings, \u{1b}[1m147 errors\u{1b}[0m in 17.88s\u{1b}[0m\n"
        ));
        assert!(!stopped_before_tests("1 failed, 2 errors in 1.0s\n"));
        assert!(!stopped_before_tests("12 passed in 0.40s\n"));
        // A log line that only mentions errors is not a summary.
        assert!(!stopped_before_tests(
            "retrying after 2 errors in 3.0s of backoff\n"
        ));
    }

    #[test]
    fn a_parametrized_id_with_a_dash_keeps_its_whole_id() {
        let a = "FAILED t.py::test_p[a - b] - assert 1\n";
        let b = "FAILED t.py::test_p[a - c] - assert 1\n";
        assert_eq!(lines(a), v(&["FAILED t.py::test_p[a - b]"]));
        assert_ne!(lines(a), lines(b));
        assert_eq!(
            lines("FAILED t.py::test_q - x [1] - y\n"),
            v(&["FAILED t.py::test_q"])
        );
    }

    #[test]
    fn only_the_last_summary_says_whether_tests_ran() {
        // A nested run's bare summary in captured output is not the run's own.
        assert!(!stopped_before_tests(
            "1 error in 0.01s\n==== 1 failed, 5 passed in 2.00s ====\n"
        ));
        assert!(stopped_before_tests(
            "5 passed in 0.01s\n==== 2 errors in 2.00s ====\n"
        ));
    }

    #[test]
    fn a_nested_bracket_in_a_parameter_id_keeps_the_whole_id() {
        let out = "FAILED t.py::test_p[a[1] - b] - x\nFAILED t.py::test_p[a[1] - c] - x\n";
        assert_eq!(
            lines(out),
            v(&[
                "FAILED t.py::test_p[a[1] - b]",
                "FAILED t.py::test_p[a[1] - c]"
            ])
        );
    }

    #[test]
    fn a_charset_escape_leaves_nothing_behind() {
        assert_eq!(strip_ansi("a\u{1b}(Bb\u{1b}=c"), "abc");
    }

    #[test]
    fn a_0_4_1_baseline_reads_as_ran() {
        let b: Baseline = serde_json::from_str(r#"{"code":1,"lines":["x"]}"#).unwrap();
        assert!(!b.unran);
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
    fn colour_codes_do_not_change_the_lines() {
        let plain = "FAILED tests/t.py::test_a - assert 1 == 2\nERROR tests/u.py\n";
        let coloured = "\u{1b}[31mFAILED\u{1b}[0m tests/t.py::\u{1b}[1mtest_a\u{1b}[0m - assert 1 == 2\n\
                        \u{1b}[31m\u{1b}[1mERROR\u{1b}[0m tests/u.py\n\u{1b}[31m=== 1 failed ===\u{1b}[0m\n";
        assert_eq!(lines(coloured), lines(plain));
        assert_eq!(strip_ansi("a\u{1b}[1;31mb\u{1b}[0mc"), "abc");
    }

    #[test]
    fn a_cargo_error_keeps_its_file() {
        let at = |f: &str| {
            format!("error[E0425]: cannot find value `x` in this scope\n  --> {f}:4:5\n   |\n")
        };
        assert_eq!(
            lines(&at("src/a.rs")),
            v(&["error[E0425]: cannot find value `x` in this scope --> src/a.rs:#:#"])
        );
        assert_eq!(
            lines(&at("src/a.rs")),
            lines(&at("src/a.rs").replace(":4:5", ":9:1"))
        );
        assert_ne!(lines(&at("src/a.rs")), lines(&at("src/b.rs")));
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
            unran: false,
        };
        assert!(is_old(&base, &v(&["a"])));
        assert!(!is_old(&base, &v(&["a", "b"])));
        assert!(!is_old(
            &Baseline {
                code: 0,
                lines: vec![],
                unran: false
            },
            &v(&["a"])
        ));
        assert!(!is_old(&base, &[]));
        assert!(is_old(
            &Baseline {
                code: 2,
                lines: vec![],
                unran: false
            },
            &[]
        ));
    }
}
