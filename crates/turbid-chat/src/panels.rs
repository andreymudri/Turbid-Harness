//! Full-screen panels over the conversation: `/diff` (the working tree against `HEAD`) and
//! `/stats` (14 days of Claude and local use). The data is gathered off the UI loop.

use crate::diff::{Change, MAX_READ};
use crate::sessions::{SessionRoute, list_with_journal};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

/// An open panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Panel {
    Diff(DiffView),
    Stats(StatsView),
}

/// One changed file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileDiff {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    /// `None` for a binary or too large file; [`FileDiff::note`] says which.
    pub change: Option<Change>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiffView {
    pub files: Vec<FileDiff>,
    pub sel: usize,
    /// Rows of the selected file's diff scrolled past.
    pub scroll: usize,
}

/// One day of `/stats`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DayRow {
    /// `12-15`, the local date.
    pub label: String,
    /// Claude tokens read (input and cache) and written, from Claude Code's session files.
    pub claude_in: u64,
    pub claude_out: u64,
    /// From the daemon's traces; `None` when the daemon could not be asked.
    pub local: Option<turbid_core::trace::Totals>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StatsView {
    /// Newest first.
    pub days: Vec<DayRow>,
    pub note: String,
    pub scroll: usize,
}

/// How many days `/stats` shows.
pub const STATS_DAYS: usize = 14;

/// The most files `/diff` lists.
pub const MAX_FILES: usize = 200;

/// The changes of the working tree against `HEAD`, from `git` in `cwd`.
pub fn load_diff(cwd: &Path) -> Result<Vec<FileDiff>, String> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|e| format!("Could not run git: {e}"))
    };
    let out = git(&["diff", "HEAD", "--numstat", "--no-renames", "-z"])?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git diff HEAD failed: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    // The paths are the repo root's, whatever folder the chat runs in.
    let top = git(&["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|o| o.status.success())
        .map_or_else(
            || cwd.to_path_buf(),
            |o| std::path::PathBuf::from(String::from_utf8_lossy(&o.stdout).trim_end()),
        );
    let mut files = Vec::new();
    // With -z, each entry is "added\tremoved\tpath\0".
    for entry in text.split('\0').filter(|e| !e.is_empty()).take(MAX_FILES) {
        let mut parts = entry.splitn(3, '\t');
        let (Some(a), Some(r), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let added = a.parse().unwrap_or(0);
        let removed = r.parse().unwrap_or(0);
        if a == "-" {
            files.push(FileDiff {
                path: path.to_owned(),
                added,
                removed,
                change: None,
                note: Some("binary".to_owned()),
            });
            continue;
        }
        let old = git(&["show", &format!("HEAD:{path}")])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
            .unwrap_or_default();
        let new = match crate::diff::read_current(&top.join(path).to_string_lossy()) {
            Ok(n) => n.unwrap_or_default(),
            Err(e) => {
                files.push(FileDiff {
                    path: path.to_owned(),
                    added,
                    removed,
                    change: None,
                    note: Some(e),
                });
                continue;
            }
        };
        if old.len() as u64 > MAX_READ {
            files.push(FileDiff {
                path: path.to_owned(),
                added,
                removed,
                change: None,
                note: Some("too large to show".to_owned()),
            });
            continue;
        }
        files.push(FileDiff {
            path: path.to_owned(),
            added,
            removed,
            change: Some(Change {
                path: path.to_owned(),
                hunks: vec![(String::from_utf8_lossy(&old).into_owned(), new)],
                first_line: Some(1),
            }),
            note: None,
        });
    }
    if files.is_empty() {
        return Err("No changes against HEAD".to_owned());
    }
    Ok(files)
}

/// `2026-12-15T18:04:05.123Z` (UTC) as Unix milliseconds.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let ms = match s.get(19..20) {
        Some(".") => {
            let frac: String = s[20..].chars().take_while(char::is_ascii_digit).collect();
            let frac = format!("{frac:0<3}");
            frac.get(..3)?.parse::<i64>().ok()?
        }
        _ => 0,
    };
    let days = days_from_civil(y, mo, d);
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + ms)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `12-15` for a day that starts at `start_ms`, in the zone `utc_offset_s`.
pub fn day_label(start_ms: i64, utc_offset_s: i32) -> String {
    let days = (start_ms.div_euclid(1000) + i64::from(utc_offset_s)).div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{m:02}-{d:02}")
}

/// Claude tokens per day in this folder's sessions that only ran on Claude: (read, written)
/// for each interval `starts[i]..starts[i+1]` (the last up to `end`). A message repeated
/// across lines or files (streaming, resumes) counts once.
pub fn claude_usage(dir: &Path, journal: &Path, starts: &[i64], end: i64) -> Vec<(u64, u64)> {
    let mut out = vec![(0u64, 0u64); starts.len()];
    let Some(&first) = starts.first() else {
        return out;
    };
    let since =
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(u64::try_from(first).unwrap_or(0));
    let mut seen = HashSet::new();
    for si in list_with_journal(dir, journal) {
        if si.route != SessionRoute::Claude || si.modified < since {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&si.path) else {
            continue;
        };
        for line in text.lines() {
            if !line.contains("\"usage\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if v["type"] != "assistant" {
                continue;
            }
            let Some(ts) = v["timestamp"].as_str().and_then(parse_timestamp) else {
                continue;
            };
            if ts < first || ts >= end {
                continue;
            }
            let id = v["message"]["id"].as_str().unwrap_or_default().to_owned();
            if !id.is_empty() && !seen.insert(id) {
                continue;
            }
            let u = &v["message"]["usage"];
            let get = |k: &str| u[k].as_u64().unwrap_or(0);
            let read = get("input_tokens")
                + get("cache_creation_input_tokens")
                + get("cache_read_input_tokens");
            let i = starts.partition_point(|s| *s <= ts).saturating_sub(1);
            out[i].0 += read;
            out[i].1 += get("output_tokens");
        }
    }
    out
}

/// The start of each of the last [`STATS_DAYS`] local days, oldest first, and the end of today.
pub fn day_starts(now_ms: i64, utc_offset_s: i32) -> (Vec<i64>, i64) {
    const DAY: i64 = 86_400_000;
    let today = turbid_tui::day_start_ms(now_ms, utc_offset_s);
    let n = i64::try_from(STATS_DAYS).unwrap_or(14);
    (
        (0..n).map(|k| today - (n - 1 - k) * DAY).collect(),
        today + DAY,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_and_day_labels() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_timestamp("2026-12-15T18:04:05.123Z"),
            Some(1_797_357_845_123)
        );
        assert_eq!(
            parse_timestamp("2026-12-15T18:04:05.5Z"),
            Some(1_797_357_845_500)
        );
        assert_eq!(parse_timestamp("yesterday"), None);
        assert_eq!(day_label(1_797_357_845_123, 0), "12-15");
        // 18:04 UTC is already the next day at +08:00.
        assert_eq!(
            day_label(1_797_357_845_123 + 6 * 3_600_000, 8 * 3600),
            "12-16"
        );
        assert_eq!(day_label(0, -3 * 3600), "12-31");
        let (starts, end) = day_starts(1_797_357_845_123, 0);
        assert_eq!(starts.len(), STATS_DAYS);
        assert_eq!(day_label(starts[STATS_DAYS - 1], 0), "12-15");
        assert_eq!(day_label(starts[0], 0), "12-02");
        assert_eq!(end - starts[STATS_DAYS - 1], 86_400_000);
    }

    fn session(dir: &Path, id: &str, lines: &[Value]) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(dir.join(format!("{id}.jsonl")), text).unwrap_or_else(|e| panic!("{e}"));
    }

    fn reply(id: &str, ts: &str, input: u64, output: u64) -> Value {
        serde_json::json!({"type": "assistant", "timestamp": ts, "message": {"id": id,
            "role": "assistant", "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": input, "cache_read_input_tokens": 100, "output_tokens": output}}})
    }

    #[test]
    fn claude_usage_counts_each_message_once_on_its_day() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let d = tmp.path();
        let user =
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "hi"}});
        session(
            d,
            "s1",
            &[
                user.clone(),
                reply("m1", "2026-12-14T10:00:00Z", 10, 5),
                // The same message streamed on two lines.
                reply("m1", "2026-12-14T10:00:01Z", 10, 5),
                reply("m2", "2026-12-15T10:00:00Z", 20, 7),
                reply("m3", "2020-01-01T00:00:00Z", 999, 999),
            ],
        );
        // A resumed copy repeats m2.
        session(
            d,
            "s2",
            &[user.clone(), reply("m2", "2026-12-15T10:00:00Z", 20, 7)],
        );
        // A session that ran on a local route is not Claude's.
        session(
            d,
            "s3",
            &[user, reply("m9", "2026-12-15T11:00:00Z", 1000, 1000)],
        );
        let journal = d.join("journal.db");
        turbid_engine::Journal::open(&journal)
            .and_then(|j| j.set_chat("c", Some("s3"), "local:qwen"))
            .unwrap_or_else(|e| panic!("{e}"));
        let day = 86_400_000;
        let d14 = parse_timestamp("2026-12-14T00:00:00Z").unwrap_or_default();
        let u = claude_usage(d, &journal, &[d14, d14 + day], d14 + 2 * day);
        assert_eq!(u, vec![(110, 5), (120, 7)]);
    }

    #[test]
    fn the_diff_lists_changed_files_against_head() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let d = tmp.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(d)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !git(&["init", "-q"]) {
            return;
        }
        std::fs::write(d.join("a.txt"), "one\ntwo\n").unwrap_or_else(|e| panic!("{e}"));
        git(&["add", "a.txt"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "x",
        ]);
        assert_eq!(load_diff(d).unwrap_err(), "No changes against HEAD");
        std::fs::write(d.join("a.txt"), "one\nTWO\nthree\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join("b.bin"), [0u8, 1, 2, 0]).unwrap_or_else(|e| panic!("{e}"));
        git(&["add", "b.bin"]);
        let files = load_diff(d).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(files.len(), 2);
        let a = &files[0];
        assert_eq!((a.path.as_str(), a.added, a.removed), ("a.txt", 2, 1));
        let c = a.change.as_ref().unwrap_or_else(|| panic!("a diff"));
        assert_eq!(
            c.hunks[0],
            ("one\ntwo\n".into(), "one\nTWO\nthree\n".into())
        );
        assert_eq!(files[1].note.as_deref(), Some("binary"));
        assert!(load_diff(&d.join("nope")).is_err());

        // From a subfolder: the paths git gives are the repo root's.
        std::fs::create_dir(d.join("sub")).unwrap_or_else(|e| panic!("{e}"));
        let files = load_diff(&d.join("sub")).unwrap_or_else(|e| panic!("{e}"));
        let c = files[0].change.as_ref().unwrap_or_else(|| panic!("a diff"));
        assert_eq!(c.hunks[0].1, "one\nTWO\nthree\n");
    }
}
