//! Every colour comes from the theme: no `Color::` and no `Stylize` in any crate's source
//! outside `turbid-tui/src/theme.rs`, so `NO_COLOR` and the palette hold everywhere.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// `file:line` for each `Color::` in the sources of the crates under `crates`, except `allowed`.
fn offenders(crates: &Path, allowed: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for c in std::fs::read_dir(crates).unwrap() {
        let src = c.unwrap().path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    assert!(!files.is_empty(), "no sources under {}", crates.display());
    let mut found = Vec::new();
    for f in files {
        if f == allowed {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        for (i, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            // `Stylize` sets colours by method (`.red()`, `.on_blue()`), past the theme too.
            if code.contains("Color::") || code.contains("Stylize") {
                found.push(format!("{}:{}", f.display(), i + 1));
            }
        }
    }
    found
}

#[test]
fn colours_only_come_from_the_theme() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let theme = crates.join("turbid-tui/src/theme.rs");
    assert!(theme.exists());
    let found = offenders(crates, &theme);
    assert!(
        found.is_empty(),
        "colour literals outside turbid-tui/src/theme.rs; add a theme style instead:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_lint_catches_a_literal() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("a/src/deep")).unwrap();
    std::fs::write(d.path().join("a/src/deep/x.rs"), "let c = Color::Red;\n").unwrap();
    std::fs::write(d.path().join("a/src/y.rs"), "// Color::Red in a comment\n").unwrap();
    std::fs::write(
        d.path().join("a/src/z.rs"),
        "use ratatui::style::Stylize as _;\n",
    )
    .unwrap();
    let mut found = offenders(d.path(), &d.path().join("none.rs"));
    found.sort();
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].ends_with("x.rs:1"));
    assert!(found[1].ends_with("z.rs:1"));
}
