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

/// The projects folder Claude Code uses for `cwd`.
pub fn project_dir(claude_dir: &Path, cwd: &Path) -> PathBuf {
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c })
        .collect();
    claude_dir.join("projects").join(slug)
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
    files.truncate(MAX_SESSIONS);
    files
        .into_iter()
        .filter_map(|(modified, path, len)| {
            let id = path.file_stem()?.to_string_lossy().into_owned();
            let (title, last, custom_endpoint) = if len <= MAX_SCAN {
                scan(&path)
            } else {
                (String::new(), String::new(), true)
            };
            if title.is_empty() && last.is_empty() && len <= MAX_SCAN {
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
            })
        })
        .collect()
}

/// Local if the journal ever saw it on a local route; Claude if the journal only saw Claude;
/// otherwise Proxied when the file names a custom endpoint, else Claude.
pub fn classify(routes: &[String], custom_endpoint: bool) -> SessionRoute {
    if let Some(l) = routes.iter().find(|r| r.starts_with("local:")) {
        return SessionRoute::Local(l.clone());
    }
    if !routes.is_empty() {
        return SessionRoute::Claude;
    }
    if custom_endpoint {
        SessionRoute::Proxied
    } else {
        SessionRoute::Claude
    }
}

/// The user and assistant text of a session, in order, at most `max` items (the latest).
pub fn history(path: &Path, max: usize) -> Vec<HistoryItem> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_SCAN {
        return Vec::new();
    }
    let Ok(f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in BufReader::new(f).lines().map_while(Result::ok) {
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
