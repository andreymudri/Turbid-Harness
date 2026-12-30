//! What a diff adds, from `git diff` output.

/// One line a diff adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    pub path: String,
    /// 1-based line number in the new file.
    pub line: u32,
    pub text: String,
}

/// The added lines of a unified diff (`git diff -U0` or more context) with git's default
/// `a/` and `b/` prefixes. A hunk header says how many lines follow, so a line of content that
/// looks like a header is still content.
pub fn added_lines(unified: &str) -> Vec<Added> {
    let mut out = Vec::new();
    let mut path: Option<String> = None;
    // The next line of the new file, and the lines of each side still to come in the hunk.
    let (mut next, mut old, mut new) = (0u32, 0u32, 0u32);
    for line in unified.lines() {
        if old > 0 || new > 0 {
            if let Some(text) = line.strip_prefix('+') {
                if let Some(p) = &path {
                    out.push(Added {
                        path: p.clone(),
                        line: next,
                        text: text.to_owned(),
                    });
                }
                next += 1;
                new = new.saturating_sub(1);
            } else if line.starts_with('-') {
                old = old.saturating_sub(1);
            } else if !line.starts_with('\\') {
                next += 1;
                old = old.saturating_sub(1);
                new = new.saturating_sub(1);
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let rest = rest.trim_end_matches('\t').trim_matches('"');
            path = rest.strip_prefix("b/").map(str::to_owned);
        } else if let Some(rest) = line.strip_prefix("@@ ") {
            // "-a,b +c,d @@ context": b old lines, and d new ones from c. No count means 1.
            let side = |sign: char| {
                let range = rest
                    .split_whitespace()
                    .find_map(|w| w.strip_prefix(sign))
                    .unwrap_or("0,0");
                let (start, count) = range.split_once(',').unwrap_or((range, "1"));
                (start.parse().unwrap_or(0), count.parse().unwrap_or(0))
            };
            old = side('-').1;
            (next, new) = side('+');
        }
    }
    out
}

/// Lines added plus lines removed, from `git diff --numstat` (binary files count 0).
pub fn changed_lines(numstat: &str) -> u32 {
    numstat
        .lines()
        .map(|l| {
            let mut f = l.split('\t');
            let n = |x: Option<&str>| x.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            n(f.next()) + n(f.next())
        })
        .sum()
}

/// The paths in `git diff --numstat` output.
pub fn touched_paths(numstat: &str) -> Vec<String> {
    numstat
        .lines()
        .filter_map(|l| l.splitn(3, '\t').nth(2))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n\
index 1111111..2222222 100644\n\
--- a/src/a.rs\n\
+++ b/src/a.rs\n\
@@ -3,0 +4,2 @@ fn x() {\n\
+    let a = 1;\n\
+    #[ignore]\n\
@@ -10 +12 @@\n\
-old\n\
+new line\n\
diff --git a/docs/my notes.md b/docs/my notes.md\n\
new file mode 100644\n\
--- /dev/null\n\
+++ b/docs/my notes.md\t\n\
@@ -0,0 +1 @@\n\
+hello\n\
diff --git a/gone.rs b/gone.rs\n\
deleted file mode 100644\n\
--- a/gone.rs\n\
+++ /dev/null\n\
@@ -1 +0,0 @@\n\
-bye\n";

    #[test]
    fn added_lines_carry_path_and_new_line_number() {
        let a = added_lines(DIFF);
        let got: Vec<(&str, u32, &str)> = a
            .iter()
            .map(|x| (x.path.as_str(), x.line, x.text.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("src/a.rs", 4, "    let a = 1;"),
                ("src/a.rs", 5, "    #[ignore]"),
                ("src/a.rs", 12, "new line"),
                ("docs/my notes.md", 1, "hello"),
            ]
        );
    }

    #[test]
    fn content_that_looks_like_a_header_is_content() {
        let diff = "--- a/a.md\n+++ b/a.md\n@@ -1,2 +1,4 @@\n--- old\n+++ new\n+@@ x\n+-- y\n keep\n\
--- a/b.rs\n+++ b/b.rs\n@@ -0,0 +1 @@\n+z\n\\ No newline at end of file\n";
        let got: Vec<(String, u32, String)> = added_lines(diff)
            .into_iter()
            .map(|x| (x.path, x.line, x.text))
            .collect();
        let want = [
            ("a.md", 1, "++ new"),
            ("a.md", 2, "@@ x"),
            ("a.md", 3, "-- y"),
            ("b.rs", 1, "z"),
        ];
        assert_eq!(got, want.map(|(p, n, t)| (p.to_owned(), n, t.to_owned())));
    }

    #[test]
    fn numstat_counts_and_paths() {
        let n = "3\t1\tsrc/a.rs\n-\t-\tlogo.png\n10\t0\tdocs/my notes.md\n";
        assert_eq!(changed_lines(n), 14);
        assert_eq!(
            touched_paths(n),
            ["src/a.rs", "logo.png", "docs/my notes.md"]
        );
        assert_eq!(changed_lines(""), 0);
    }
}
