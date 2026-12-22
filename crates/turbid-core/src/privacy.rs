//! Privacy routing (ADR-019): which files and vault notes are local-only, and a store of
//! fingerprints of their content so a request that carries it can be kept on the machine.
//!
//! Labels come from `privacy.local_only`: a glob over repo-relative paths (`secrets/**`;
//! a glob without `/` such as `*.pem` also matches the file name in any folder),
//! `vault:<glob>` over vault note paths, or `tag:<name>` for vault notes with that tag.
//!
//! Fingerprints are 64-bit hashes of 12-word windows of the text (lowercased, whitespace
//! collapsed), plus markers for short content: a hash of every line of at least
//! [`MIN_LINE_CHARS`] characters and of every whitespace-separated token of at least
//! [`MIN_TOKEN_CHARS`] characters holding a digit or a symbol. The store never holds the text
//! itself, only hashes and the source's name.
//!
//! A checked text matches a source when it shares [`MIN_MATCHES`] windows with it, or any
//! one marker: one of its own lines equals a recorded line, or one of its tokens equals a
//! recorded token. Shorter fragments, reworded content and secrets made only of letters
//! under 12 characters inside a longer line are not recognised.

use anyhow::Context as _;
use globset::GlobBuilder;
use rusqlite::params;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Words per fingerprint window.
pub const SHINGLE_WORDS: usize = 12;
/// Matching windows needed before [`FingerprintStore::contains`] reports a source.
pub const MIN_MATCHES: usize = 3;
/// Shortest line (trimmed, whitespace collapsed) recorded as a marker.
pub const MIN_LINE_CHARS: usize = 8;
/// Shortest token recorded as a marker; it must also hold a digit or a symbol.
pub const MIN_TOKEN_CHARS: usize = 12;

/// Whether a repo-relative `path` matches one of the path globs in `labels`. `vault:` and
/// `tag:` labels never match a file path.
pub fn is_local_only(path: &Path, labels: &[String]) -> bool {
    // Globs are written with `/`.
    let p = crate::platform::slashed(path);
    let p = p.strip_prefix("./").unwrap_or(&p);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    labels
        .iter()
        .filter(|l| !l.starts_with("vault:") && !l.starts_with("tag:"))
        // On Windows a label may be written `secrets\**`; it means the same.
        .map(|l| crate::platform::slashed(Path::new(l)))
        .any(|label| {
            glob_matches(&label, p) || (!label.contains('/') && glob_matches(&label, &name))
        })
}

/// Whether a vault note (its path in the vault and its tags) matches a `vault:<glob>` or
/// `tag:<name>` label. Tags compare case-insensitively, with or without a leading `#`.
pub fn label_matches_vault(note_path: &str, tags: &[String], labels: &[String]) -> bool {
    let note = note_path.strip_prefix("./").unwrap_or(note_path);
    labels.iter().any(|label| {
        if let Some(glob) = label.strip_prefix("vault:") {
            glob_matches(glob, note)
        } else if let Some(tag) = label.strip_prefix("tag:") {
            let want = tag.trim_start_matches('#');
            tags.iter()
                .any(|t| t.trim_start_matches('#').eq_ignore_ascii_case(want))
        } else {
            false
        }
    })
}

/// A glob that does not compile is compared as a literal path, so a typo in a label never
/// silently matches nothing.
fn glob_matches(glob: &str, path: &str) -> bool {
    match GlobBuilder::new(glob)
        .literal_separator(true)
        // Windows opens `Secrets/x` for `secrets/x`.
        .case_insensitive(cfg!(windows))
        .build()
    {
        Ok(g) => g.compile_matcher().is_match(path),
        Err(_) => glob == path,
    }
}

/// Hashes of the 12-word windows of `text`, deduplicated. Text under 12 words has none.
pub fn shingles(text: &str) -> Vec<i64> {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    if words.len() < SHINGLE_WORDS {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    words
        .windows(SHINGLE_WORDS)
        .map(|w| {
            let digest = Sha256::digest(w.join(" ").as_bytes());
            let mut first = [0u8; 8];
            first.copy_from_slice(&digest[..8]);
            i64::from_be_bytes(first)
        })
        .filter(|h| seen.insert(*h))
        .collect()
}

fn hash64(kind: &str, text: &str) -> i64 {
    let mut h = Sha256::new();
    h.update(kind.as_bytes());
    h.update([0u8]);
    h.update(text.as_bytes());
    let digest = h.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(first)
}

/// A line as a marker: trimmed, without the `<n>\t` the read tool puts first, whitespace
/// collapsed and lowercased; `None` when it is too short or holds no letter or digit.
fn marker_line(line: &str) -> Option<String> {
    let t = line.trim();
    let t = match t.split_once('\t') {
        Some((n, rest)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => rest,
        _ => t,
    };
    let norm = t
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    (norm.chars().count() >= MIN_LINE_CHARS && norm.chars().any(char::is_alphanumeric))
        .then_some(norm)
}

/// A token as a marker: surrounding quotes and punctuation removed, lowercased; `None`
/// when it is too short or holds no digit and no symbol.
fn marker_token(token: &str) -> Option<String> {
    let t = token.trim_matches(|c: char| "\"'`()[]{}<>,;:.!?".contains(c));
    let distinctive = t
        .chars()
        .any(|c| c.is_ascii_digit() || !c.is_alphanumeric());
    (t.chars().count() >= MIN_TOKEN_CHARS && distinctive).then(|| t.to_lowercase())
}

/// Hashes of the line and token markers of `text`, deduplicated.
pub fn markers(text: &str) -> Vec<i64> {
    let mut seen = HashSet::new();
    let lines = text
        .lines()
        .filter_map(marker_line)
        .map(|l| hash64("line", &l));
    let tokens = text
        .split_whitespace()
        .filter_map(marker_token)
        .map(|t| hash64("token", &t));
    lines.chain(tokens).filter(|h| seen.insert(*h)).collect()
}

/// SQLite store of fingerprints of local-only content (mode 0600). Safe to share between
/// threads; several processes may open the same file.
pub struct FingerprintStore {
    path: PathBuf,
    conn: Mutex<rusqlite::Connection>,
}

impl std::fmt::Debug for FingerprintStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FingerprintStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// How many of `hashes` each source has in `table`, looked up in batches.
fn count_sources(
    conn: &rusqlite::Connection,
    table: &str,
    hashes: &[i64],
) -> anyhow::Result<BTreeMap<String, usize>> {
    const BATCH: usize = 500;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for chunk in hashes.chunks(BATCH) {
        let slots = vec!["?"; chunk.len()].join(",");
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT source FROM {table} WHERE hash IN ({slots})"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk), |r| r.get::<_, String>(0))?;
        for source in rows {
            *counts.entry(source?).or_default() += 1;
        }
    }
    Ok(counts)
}

/// The source with the most matches (ties go to the first name).
fn best(counts: BTreeMap<String, usize>) -> Option<(String, usize)> {
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
}

impl FingerprintStore {
    /// Open or create the database.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::fsutil::create_private_dir(parent)?;
        }
        {
            use crate::fsutil::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(crate::fsutil::PRIVATE_FILE)
                .open(path)
                .with_context(|| {
                    format!(
                        "could not create the fingerprint database {}; check that the directory is writable",
                        path.display()
                    )
                })?;
            crate::fsutil::set_mode(path, crate::fsutil::PRIVATE_FILE)?;
        }
        let conn = rusqlite::Connection::open(path).with_context(|| {
            format!(
                "could not open the fingerprint database {}; check its permissions or move it aside",
                path.display()
            )
        })?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS fingerprints (
                hash INTEGER NOT NULL,
                source TEXT NOT NULL,
                ts_ms INTEGER NOT NULL,
                PRIMARY KEY (hash, source)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS fingerprints_ts_ms ON fingerprints (ts_ms);
            CREATE TABLE IF NOT EXISTS markers (
                hash INTEGER NOT NULL,
                source TEXT NOT NULL,
                ts_ms INTEGER NOT NULL,
                PRIMARY KEY (hash, source)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS markers_ts_ms ON markers (ts_ms);",
        )
        .with_context(|| {
            format!(
                "could not prepare the fingerprint database {}; move it aside and restart",
                path.display()
            )
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record the fingerprints of `text`, read from `source` (a repo-relative path or
    /// `vault:<note>`). Recording the same text again refreshes its age.
    pub fn record(&self, source: &str, text: &str) -> anyhow::Result<()> {
        let hashes = shingles(text);
        let marks = markers(text);
        if hashes.is_empty() && marks.is_empty() {
            return Ok(());
        }
        let now = crate::probe::now_ms();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO fingerprints (hash, source, ts_ms) VALUES (?1, ?2, ?3)",
            )?;
            for h in hashes {
                stmt.execute(params![h, source, now])?;
            }
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO markers (hash, source, ts_ms) VALUES (?1, ?2, ?3)",
            )?;
            for h in marks {
                stmt.execute(params![h, source, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The source `text` carries content from: one whose line or token marker `text`
    /// holds, else one with at least [`MIN_MATCHES`] matching windows (the source with the
    /// most matches wins).
    pub fn contains(&self, text: &str) -> anyhow::Result<Option<String>> {
        let conn = self.conn();
        let empty: bool = conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM fingerprints) AND NOT EXISTS (SELECT 1 FROM markers)",
            [],
            |r| r.get(0),
        )?;
        if empty {
            return Ok(None);
        }
        let marked = count_sources(&conn, "markers", &markers(text))?;
        if let Some((s, _)) = best(marked) {
            return Ok(Some(s));
        }
        let hashes = shingles(text);
        if hashes.len() < MIN_MATCHES {
            return Ok(None);
        }
        let counts = count_sources(&conn, "fingerprints", &hashes)?;
        Ok(best(
            counts
                .into_iter()
                .filter(|(_, n)| *n >= MIN_MATCHES)
                .collect(),
        )
        .map(|(s, _)| s))
    }

    /// Forget fingerprints recorded more than `days` days ago; returns how many.
    pub fn prune(&self, days: u32) -> anyhow::Result<usize> {
        self.prune_before(crate::probe::now_ms() - i64::from(days) * 24 * 60 * 60 * 1000)
    }

    fn prune_before(&self, cutoff_ms: i64) -> anyhow::Result<usize> {
        let conn = self.conn();
        let windows = conn.execute(
            "DELETE FROM fingerprints WHERE ts_ms < ?1",
            params![cutoff_ms],
        )?;
        let marks = conn.execute("DELETE FROM markers WHERE ts_ms < ?1", params![cutoff_ms])?;
        Ok(windows + marks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn contains_matches_across_lookup_batches_and_skips_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = FingerprintStore::open(&dir.path().join("fp.db")).unwrap();
        let long: String = (0..2000).map(|i| format!("word{i} ")).collect();
        assert_eq!(store.contains(&long).unwrap(), None);
        store.record("big.md", &long).unwrap();
        // Windows far past the first lookup batch of 500 still match.
        let tail: String = (1500..1600).map(|i| format!("word{i} ")).collect();
        assert_eq!(store.contains(&tail).unwrap().as_deref(), Some("big.md"));
        assert_eq!(store.contains("nothing like it at all here").unwrap(), None);
    }

    #[test]
    fn path_globs_match_repo_relative_paths() {
        let l = labels(&["secrets/**", "*.pem", "vault:secrets/**", "tag:private"]);
        assert!(is_local_only(Path::new("secrets/prod/db.env"), &l));
        assert!(is_local_only(Path::new("./secrets/a"), &l));
        assert!(is_local_only(Path::new("deploy/certs/key.pem"), &l));
        assert!(!is_local_only(Path::new("src/secrets.rs"), &l));
        assert!(!is_local_only(Path::new("docs/secrets/readme.md"), &l));
        assert!(!is_local_only(
            Path::new("private"),
            &labels(&["tag:private"])
        ));
        assert!(!is_local_only(
            Path::new("secrets/x"),
            &labels(&["vault:secrets/**"])
        ));
        assert!(!is_local_only(Path::new("a"), &[]));
    }

    #[test]
    fn an_invalid_glob_compares_literally() {
        let l = labels(&["secrets/[x"]);
        assert!(is_local_only(Path::new("secrets/[x"), &l));
        assert!(!is_local_only(Path::new("secrets/x"), &l));
    }

    #[test]
    fn vault_labels_match_note_paths_and_tags() {
        let l = labels(&["vault:01-raw/**", "tag:private", "secrets/**"]);
        assert!(label_matches_vault("01-raw/2026/note.md", &[], &l));
        assert!(!label_matches_vault("02-notes/note.md", &[], &l));
        assert!(label_matches_vault("x.md", &["#Private".into()], &l));
        assert!(label_matches_vault("x.md", &["private".into()], &l));
        assert!(!label_matches_vault("x.md", &["public".into()], &l));
        assert!(
            !label_matches_vault("secrets/a.md", &[], &l),
            "path globs are for files"
        );
    }

    const SECRET: &str = "The production database password is rotated every Thursday by the \
        platform team and stored in the hardware module next to the signing keys for the \
        payments service, which only two people may open.";

    #[test]
    fn shingles_are_case_and_whitespace_insensitive() {
        let a = shingles(SECRET);
        assert_eq!(
            a.len(),
            SECRET.split_whitespace().count() - SHINGLE_WORDS + 1
        );
        let b = shingles(&SECRET.to_uppercase().replace(' ', "\n  "));
        assert_eq!(a, b);
        assert!(shingles("too short to fingerprint").is_empty());
    }

    #[test]
    fn contains_finds_recorded_content_inside_a_larger_body() {
        let dir = tempfile::tempdir().unwrap();
        let store = FingerprintStore::open(&dir.path().join("data").join("fp.db")).unwrap();
        store.record("secrets/db.md", SECRET).unwrap();
        store.record("vault:notes/other.md", "an unrelated note about gardening and the weather in spring with many many words in it").unwrap();

        let body = format!("Please summarise this for me:\n\n{SECRET}\n\nThanks!");
        assert_eq!(
            store.contains(&body).unwrap().as_deref(),
            Some("secrets/db.md")
        );
        assert_eq!(store.contains("nothing from the secret file at all, just some other words here and there to pad").unwrap(), None);

        // Two matching windows are not enough; three are.
        let words: Vec<&str> = SECRET.split_whitespace().collect();
        let two = words[..SHINGLE_WORDS + 1].join(" ");
        assert_eq!(store.contains(&two).unwrap(), None);
        let three = words[..SHINGLE_WORDS + 2].join(" ");
        assert_eq!(
            store.contains(&three).unwrap().as_deref(),
            Some("secrets/db.md")
        );
    }

    #[test]
    fn short_secrets_are_found_by_their_lines_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let store = FingerprintStore::open(&dir.path().join("fp.db")).unwrap();
        store
            .record(
                "secrets/prod.env",
                "DB_PASSWORD=hunter2-prod-Xk29 owner=payments team\nregion = eu-west\n",
            )
            .unwrap();
        // The distinctive token, quoted inside a sentence.
        assert_eq!(
            store
                .contains("why does `DB_PASSWORD=hunter2-prod-Xk29` fail to connect?")
                .unwrap()
                .as_deref(),
            Some("secrets/prod.env")
        );
        // A whole line, as the read tool shows it (line number and tab first).
        assert_eq!(
            store
                .contains("file contents:\n   2\tregion = eu-west\n")
                .unwrap()
                .as_deref(),
            Some("secrets/prod.env")
        );
        // A short line from the file, as its own line in a bigger body.
        assert_eq!(
            store
                .contains("context\nDB_PASSWORD=hunter2-prod-Xk29 owner=payments team\nmore")
                .unwrap()
                .as_deref(),
            Some("secrets/prod.env")
        );
        // Common words alone match nothing.
        assert_eq!(
            store.contains("the payments team owns the region").unwrap(),
            None
        );
        assert_eq!(
            store.contains("hunter2 is a famous password").unwrap(),
            None
        );
    }

    #[test]
    fn the_store_never_holds_the_text_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fp.db");
        let store = FingerprintStore::open(&path).unwrap();
        store.record("secrets/db.md", SECRET).unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let p = entry.unwrap().path();
            let bytes = std::fs::read(&p).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("Thursday"), "{}", p.display());
            assert!(!text.to_lowercase().contains("thursday"), "{}", p.display());
            let mode = crate::fsutil::mode_of(&std::fs::metadata(&p).unwrap());
            assert!(mode.is_none_or(|m| m == 0o600), "{}", p.display());
        }
    }

    #[test]
    fn prune_forgets_old_fingerprints_and_a_second_handle_sees_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fp.db");
        let store = FingerprintStore::open(&path).unwrap();
        store.record("secrets/db.md", SECRET).unwrap();
        let other = FingerprintStore::open(&path).unwrap();
        assert!(other.contains(SECRET).unwrap().is_some());
        assert_eq!(store.prune(1).unwrap(), 0);
        let removed = store.prune_before(crate::probe::now_ms() + 1).unwrap();
        assert_eq!(removed, shingles(SECRET).len() + markers(SECRET).len());
        assert_eq!(store.contains(SECRET).unwrap(), None);
    }

    #[test]
    fn the_store_is_shareable_between_threads() {
        fn assert_sync<T: Send + Sync>() {}
        assert_sync::<FingerprintStore>();
    }
}
