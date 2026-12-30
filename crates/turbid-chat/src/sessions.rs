//! Claude Code's saved sessions for a folder, for `/resume`.
//!
//! Claude Code keeps one JSONL file per session in `~/.claude/projects/<slug>/`, where the slug
//! is the working directory with `/` and `.` replaced by `-`. Turbid reads only what the picker
//! shows (title, last message, age) and, when one is chosen, the user and assistant text to put
//! back on screen. Which route a session ran on comes from Turbid's journal; a session the
//! journal does not know but whose file shows a non-Anthropic endpoint is treated as local,
//! because it may hold prompts that must never reach Claude.

use serde_json::Value;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Sessions listed at most, newest first.
pub const MAX_SESSIONS: usize = 50;
/// Session files larger than this are listed by name only.
const MAX_SCAN: u64 = 32 * 1024 * 1024;

/// Where a session may be resumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRoute {
    /// Only ever ran on Claude.
    Claude,
    /// Ran on this local route (`local:<backend>`) at least once.
    Local(String),
    /// Not started by Turbid's chat and sent through a custom endpoint: maybe local.
    Proxied,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    pub last: String,
    pub modified: SystemTime,
    /// The file names a non-Anthropic endpoint (`api-request-route` with a custom provider).
    pub custom_endpoint: bool,
    pub route: SessionRoute,
    /// The name given with `/rename` (then also the title).
    pub name: Option<String>,
    /// A crash interrupted it, and this was not sent (maybe nothing).
    pub unsent: Option<crate::recover::Unsent>,
}

/// One message to show again after a resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryItem {
    User(String),
    Assistant(String),
}

/// `~/.claude`, or `$CLAUDE_CONFIG_DIR` when set.
pub fn claude_dir(home: &Path, config_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    match config_dir {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => home.join(".claude"),
    }
}

/// Longest slug Claude Code uses as is; longer ones are cut and get a hash suffix.
const MAX_SLUG: usize = 200;

/// Claude Code's folder name for `cwd`: every character that is not an ASCII letter or digit
/// becomes `-`, once per UTF-16 unit (so an emoji becomes `--`). Checked against claude
/// 2.1.346.
pub fn slug(cwd: &Path) -> String {
    let mut out = String::new();
    for c in cwd.to_string_lossy().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.push_str(&"-".repeat(c.len_utf16()));
        }
    }
    out
}

/// The projects folder Claude Code uses for `cwd`. A slug over 200 characters is cut to 200
/// and Claude Code adds `-<hash>`; the folder with that prefix is used.
pub fn project_dir(claude_dir: &Path, cwd: &Path) -> PathBuf {
    let projects = claude_dir.join("projects");
    let slug = slug(cwd);
    if slug.len() <= MAX_SLUG {
        return projects.join(slug);
    }
    let prefix = format!("{}-", &slug[..MAX_SLUG]);
    std::fs::read_dir(&projects)
        .ok()
        .and_then(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with(&prefix))
        })
        .map_or_else(|| projects.join(&slug[..MAX_SLUG]), |n| projects.join(n))
}

/// The text of a user or assistant `message.content` (a string or blocks), or `None` for
/// tool results, meta lines and command echoes.
fn text_of(v: &Value) -> Option<String> {
    let content = v.get("message")?.get("content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let t = text.trim();
    if t.is_empty() || t.starts_with('<') {
        return None;
    }
    Some(t.to_owned())
}

fn is_meta(v: &Value) -> bool {
    v.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
        || v.get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

/// Read one session file: title, last message, endpoint.
fn scan(path: &Path) -> (String, String, bool) {
    let mut title = String::new();
    let mut last = String::new();
    let mut custom = false;
    let Ok(f) = std::fs::File::open(path) else {
        return (title, last, custom);
    };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("api-request-route") => {
                // A local model is only reachable through a custom ANTHROPIC_BASE_URL.
                if v.get("provider").and_then(Value::as_str) == Some("customEndpoint") {
                    custom = true;
                }
            }
            Some("user") if !is_meta(&v) => {
                if let Some(t) = text_of(&v) {
                    if title.is_empty() {
                        title = t.clone();
                    }
                    last = t;
                }
            }
            Some("assistant") if !is_meta(&v) => {
                if let Some(t) = text_of(&v) {
                    last = t;
                }
            }
            _ => {}
        }
    }
    (title, last, custom)
}

/// The sessions in `dir`, newest first. `route_of` names the routes Turbid's journal recorded
/// for a session id.
pub fn list(dir: &Path, route_of: &dyn Fn(&str) -> Vec<String>) -> Vec<SessionInfo> {
    list_capped(dir, route_of, MAX_SCAN)
}

/// The sessions in `dir`, with the routes Turbid's journal at `journal` recorded for each.
pub fn list_with_journal(dir: &Path, journal: &Path) -> Vec<SessionInfo> {
    let j = turbid_engine::Journal::open(journal).ok();
    let route_of = |id: &str| {
        j.as_ref()
            .and_then(|j| j.routes_of_session(id).ok())
            .unwrap_or_default()
    };
    let mut list = list(dir, &route_of);
    if let Some(j) = &j {
        for si in &mut list {
            if let Ok(Some(name)) = j.name_of(&si.id) {
                si.title.clone_from(&name);
                si.name = Some(name);
            }
        }
    }
    list
}

/// [`list`] with the size above which a file is not read (and counts as maybe local).
pub fn list_capped(
    dir: &Path,
    route_of: &dyn Fn(&str) -> Vec<String>,
    max_scan: u64,
) -> Vec<SessionInfo> {
    let mut files = files(dir);
    files.truncate(MAX_SESSIONS);
    files
        .into_iter()
        .filter_map(|(modified, path, len)| info(path, modified, len, route_of, max_scan))
        .collect()
}

/// The newest session of this folder, reading no more files than it takes to find it.
pub fn newest(dir: &Path, journal: &Path) -> Option<SessionInfo> {
    files(dir)
        .into_iter()
        .filter_map(|(_, path, _)| one(dir, journal, path.file_stem()?.to_str()?))
        .next()
}

/// The session files in `dir`, newest first.
fn files(dir: &Path) -> Vec<(SystemTime, PathBuf, u64)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(SystemTime, PathBuf, u64)> = rd
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| {
            // symlink_metadata: a link is not followed, and only regular files are read.
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            m.is_file().then(|| {
                (
                    m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    e.path(),
                    m.len(),
                )
            })
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files
}

/// One session file, or `None` when it holds no message.
fn info(
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    route_of: &dyn Fn(&str) -> Vec<String>,
    max_scan: u64,
) -> Option<SessionInfo> {
    let id = path.file_stem()?.to_string_lossy().into_owned();
    let (title, last, custom_endpoint) = if len <= max_scan {
        scan(&path)
    } else {
        (String::new(), String::new(), true)
    };
    if title.is_empty() && last.is_empty() && len <= max_scan {
        return None;
    }
    let routes = route_of(&id);
    let route = classify(&routes, custom_endpoint);
    Some(SessionInfo {
        id,
        path,
        title,
        last,
        modified,
        custom_endpoint,
        route,
        name: None,
        unsent: None,
    })
}

/// The session `id` of this folder, or the one named so with `/rename`.
pub fn one(dir: &Path, journal: &Path, id: &str) -> Option<SessionInfo> {
    // An id is a file name, never a path out of the folder.
    let plain = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    let path = dir.join(format!("{id}.jsonl"));
    let meta = plain
        .then(|| std::fs::symlink_metadata(&path).ok())
        .flatten()
        .filter(std::fs::Metadata::is_file);
    let Some(meta) = meta else {
        return list_with_journal(dir, journal)
            .into_iter()
            .find(|s| s.name.as_deref() == Some(id));
    };
    let j = turbid_engine::Journal::open(journal).ok();
    let route_of = |id: &str| {
        j.as_ref()
            .and_then(|j| j.routes_of_session(id).ok())
            .unwrap_or_default()
    };
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let mut si = info(path, modified, meta.len(), &route_of, MAX_SCAN)?;
    if let Some(Ok(Some(name))) = j.as_ref().map(|j| j.name_of(&si.id)) {
        si.title.clone_from(&name);
        si.name = Some(name);
    }
    Some(si)
}

/// Local if the journal ever saw it on a local route. Otherwise Proxied when the file names a
/// custom endpoint, even if the journal only saw Claude: the session may have been continued on
/// a local model outside the chat (`turbid run --claude-ui --local`), which the journal does
/// not see. Claude only when nothing points to a custom endpoint.
pub fn classify(routes: &[String], custom_endpoint: bool) -> SessionRoute {
    if let Some(l) = routes.iter().find(|r| r.starts_with("local:")) {
        return SessionRoute::Local(l.clone());
    }
    if custom_endpoint {
        SessionRoute::Proxied
    } else {
        SessionRoute::Claude
    }
}

/// The user and assistant text of a session, in order, at most `max` items (the latest).
pub fn history(path: &Path, max: usize) -> Vec<HistoryItem> {
    history_capped(path, max, MAX_SCAN)
}

/// [`history`] reading at most the last `max_scan` bytes of the file.
pub fn history_capped(path: &Path, max: usize, max_scan: u64) -> Vec<HistoryItem> {
    use std::io::{Seek as _, SeekFrom};
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    // A big session: only its end, where the latest messages are. The first line read there
    // is most likely cut, so it is skipped.
    let cut = meta.len() > max_scan;
    if cut && f.seek(SeekFrom::Start(meta.len() - max_scan)).is_err() {
        return Vec::new();
    }
    let mut lines = BufReader::new(f)
        .split(b'\n')
        .map_while(Result::ok)
        .map(|l| String::from_utf8_lossy(&l).into_owned());
    if cut {
        lines.next();
    }
    let mut out = Vec::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if is_meta(&v) {
            continue;
        }
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                if let Some(t) = text_of(&v) {
                    out.push(HistoryItem::User(t));
                }
            }
            Some("assistant") => {
                if let Some(t) = text_of(&v) {
                    out.push(HistoryItem::Assistant(t));
                }
            }
            _ => {}
        }
    }
    let skip = out.len().saturating_sub(max);
    out.split_off(skip)
}

/// "3m", "2h", "5d": how long ago.
pub fn age(modified: SystemTime, now: SystemTime) -> String {
    let s = now
        .duration_since(modified)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

#[cfg(test)]
mod capped_history_tests {
    use super::*;

    #[test]
    fn a_session_over_the_scan_size_shows_its_latest_messages() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("s.jsonl");
        let text: String = (0..100)
            .map(|i| {
                format!(
                    "{}\n",
                    serde_json::json!({"type": "user", "message": {"role": "user",
                        "content": format!("message {i:03}")}})
                )
            })
            .collect();
        std::fs::write(&path, &text).unwrap_or_else(|e| panic!("{e}"));
        let all = history_capped(&path, 1000, u64::MAX);
        assert_eq!(all.len(), 100);
        let tail = history_capped(&path, 1000, 1000);
        assert!(!tail.is_empty() && tail.len() < 100, "{}", tail.len());
        assert_eq!(tail.last(), Some(&HistoryItem::User("message 099".into())));
        // The first, partial line is skipped, not misread.
        assert!(
            tail.iter()
                .all(|h| matches!(h, HistoryItem::User(t) if t.starts_with("message ")))
        );
    }
}
