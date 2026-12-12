//! `@` file mentions. Claude Code 2.1.346 expands `@path` in stream-json input itself (checked
//! and recorded in `turbid-engine/tests/fixtures/mention.jsonl`), so the chat only helps pick
//! the path and sends the text as typed.

use nucleo_matcher::{Config, Matcher};
use std::path::Path;

/// Files listed at most.
pub const MAX_FILES: usize = 20_000;
/// Matches shown at most.
pub const MAX_MATCHES: usize = 50;

/// The files under `root` that `.gitignore` and friends do not hide, as `/`-separated paths
/// relative to `root`, sorted. Hidden files are included; `.git` is not.
pub fn files(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = ignore::WalkBuilder::new(root)
        .hidden(false)
        .follow_links(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
        .filter_map(Result::ok)
        // Files, and links to files (`CLAUDE.md -> AGENTS.md`); linked directories are not
        // walked into.
        .filter(|e| {
            e.file_type().is_some_and(|t| {
                t.is_file()
                    || (t.is_symlink() && std::fs::metadata(e.path()).is_ok_and(|m| m.is_file()))
            })
        })
        // A name that is not UTF-8 could only be offered mangled, as a path that does not exist.
        .filter_map(|e| {
            e.path()
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .map(|p| p.replace('\\', "/"))
        })
        .take(MAX_FILES)
        .collect();
    out.sort();
    out
}

/// Indexes into `files` matching `query` (the text after `@`), best first; a shorter path wins
/// a tie. An empty query lists the first files.
pub fn matches(files: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..files.len().min(MAX_MATCHES)).collect();
    }
    let mut m = Matcher::new(Config::DEFAULT.match_paths());
    let mut scored: Vec<(u32, usize, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| crate::commands::score(&mut m, query, f).map(|s| (s, f.len(), i)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    scored
        .into_iter()
        .take(MAX_MATCHES)
        .map(|(_, _, i)| i)
        .collect()
}

/// How a picked path goes into the input: quoted when it has a space.
pub fn mention(path: &str) -> String {
    if path.contains(char::is_whitespace) {
        format!("@\"{path}\" ")
    } else {
        format!("@{path} ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_files_respecting_gitignore_and_matches_fuzzily() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir_all(p.join("src/deep")).unwrap();
        std::fs::create_dir_all(p.join("target")).unwrap();
        std::fs::create_dir_all(p.join(".git")).unwrap();
        for f in [
            "src/main.rs",
            "src/deep/state.rs",
            "README.md",
            ".env.example",
            "target/x.o",
            ".git/HEAD",
        ] {
            std::fs::write(p.join(f), "x").unwrap();
        }
        std::fs::write(p.join(".gitignore"), "target/\n").unwrap();
        // The ignore crate reads .gitignore only inside a git repository.
        std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(p)
            .status()
            .ok();
        let f = files(p);
        assert!(f.contains(&"src/deep/state.rs".to_owned()), "{f:?}");
        assert!(f.contains(&".env.example".to_owned()), "{f:?}");
        assert!(!f.iter().any(|x| x.starts_with("target/")), "{f:?}");
        assert!(!f.iter().any(|x| x.starts_with(".git/")), "{f:?}");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            std::os::unix::fs::symlink("README.md", p.join("CLAUDE.md")).unwrap();
            std::fs::write(p.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")), "x").unwrap();
            let f = files(p);
            assert!(f.contains(&"CLAUDE.md".to_owned()), "{f:?}");
            assert!(!f.iter().any(|x| x.contains('\u{fffd}')), "{f:?}");
        }
        let m = matches(&f, "state");
        assert_eq!(f[m[0]], "src/deep/state.rs");
        assert_eq!(mention("a b.txt"), "@\"a b.txt\" ");
        assert_eq!(mention("src/main.rs"), "@src/main.rs ");
    }
}
