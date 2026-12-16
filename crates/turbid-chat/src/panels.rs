//! Full-screen panels over the conversation: `/diff` (the working tree against `HEAD`) and
//! `/stats` (14 days of Claude and local use). The data is gathered off the UI loop.

use crate::diff::{Change, MAX_READ};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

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
    /// The gates' summary line over the same days ([`turbid_core::gates::events`]), when the
    /// gates left events.
    pub gates: Option<String>,
    pub scroll: usize,
}

/// How many days `/stats` shows.
pub const STATS_DAYS: usize = 14;

/// The most files `/diff` lists.
pub const MAX_FILES: usize = 200;

/// How long one `git` call of `/diff` or `/review` may take before it is stopped.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Run `cmd` with `stdin` fed to it, killing it at `timeout`, so a hung command (a git
/// lock, a network filesystem) does not hang the panel or `/review` forever.
pub fn run_with_timeout(
    mut cmd: std::process::Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    what: &str,
) -> Result<Output, String> {
    use std::io::{Read as _, Write as _};
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not run {what}: {e}"))?;
    if let (Some(data), Some(mut w)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = w.write_all(&data);
        });
    }
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{what} took longer than {} s and was stopped",
                    timeout.as_secs_f64()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("Could not run {what}: {e}")),
        }
    };
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// `git args` in `cwd`, stopped at [`GIT_TIMEOUT`].
pub fn git_run(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, String> {
    let mut cmd = std::process::Command::new(git_program());
    cmd.args(args).current_dir(cwd);
    run_with_timeout(cmd, stdin, GIT_TIMEOUT, &format!("git {}", args.join(" ")))
}

#[cfg(not(test))]
fn git_program() -> PathBuf {
    PathBuf::from("git")
}

#[cfg(test)]
thread_local! {
    /// A stand-in for `git` on this test's thread (a wrapper that logs its calls).
    static GIT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn git_program() -> PathBuf {
    GIT.with(|g| g.borrow().clone())
        .unwrap_or_else(|| PathBuf::from("git"))
}

/// The repository's top folder, or `cwd` when git cannot say.
pub fn toplevel(cwd: &Path) -> PathBuf {
    git_run(cwd, &["rev-parse", "--show-toplevel"], None)
        .ok()
        .filter(|o| o.status.success())
        .map_or_else(
            || cwd.to_path_buf(),
            |o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim_end()),
        )
}

/// Files git does not track and does not ignore, relative to the repo's top folder `top`.
pub fn untracked(top: &Path) -> Vec<String> {
    git_run(
        top,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        None,
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

/// The contents at `HEAD` of `paths`, with two `git cat-file` calls whatever their number:
/// one asks the sizes, one reads only the objects up to [`MAX_READ`]. A path missing at `HEAD`
/// maps to `Some(empty)`; one too large to read maps to `None`.
fn head_contents(top: &Path, paths: &[&str]) -> Vec<Option<Vec<u8>>> {
    let mut result = vec![Some(Vec::new()); paths.len()];
    // A path with a newline cannot go through the batch protocol; it shows as new.
    let asked: Vec<usize> = (0..paths.len())
        .filter(|&i| !paths[i].contains('\n'))
        .collect();
    if asked.is_empty() {
        return result;
    }
    let query: String = asked
        .iter()
        .map(|&i| format!("HEAD:{}\n", paths[i]))
        .collect();
    let Ok(sizes) = git_run(top, &["cat-file", "--batch-check"], Some(query.as_bytes())) else {
        return result;
    };
    let sizes = String::from_utf8_lossy(&sizes.stdout).into_owned();
    let mut wanted = Vec::new();
    for (&i, line) in asked.iter().zip(sizes.lines()) {
        // "<oid> <type> <size>", or "<name> missing".
        let parts: Vec<&str> = line.split(' ').collect();
        if let [oid, "blob", size] = parts[..] {
            match size.parse::<u64>() {
                Ok(n) if n <= MAX_READ => wanted.push((i, oid.to_owned())),
                _ => result[i] = None,
            }
        }
    }
    if wanted.is_empty() {
        return result;
    }
    let query: String = wanted.iter().map(|(_, oid)| format!("{oid}\n")).collect();
    let Ok(out) = git_run(top, &["cat-file", "--batch"], Some(query.as_bytes())) else {
        return result;
    };
    // Each object: "<oid> <type> <size>\n<content>\n".
    let bytes = out.stdout;
    let mut at = 0;
    for (i, _) in wanted {
        let Some(nl) = bytes[at..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(&bytes[at..at + nl]).into_owned();
        at += nl + 1;
        let Some(size) = header
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse::<usize>().ok())
        else {
            break;
        };
        if at + size > bytes.len() {
            break;
        }
        result[i] = Some(bytes[at..at + size].to_vec());
        at += size + 1;
    }
    result
}

/// The changes of the working tree against `HEAD`, from `git` in `cwd`, untracked files
/// included as new files.
pub fn load_diff(cwd: &Path) -> Result<Vec<FileDiff>, String> {
    let out = git_run(
        cwd,
        &["diff", "HEAD", "--numstat", "--no-renames", "-z"],
        None,
    )?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git diff HEAD failed: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    // The paths are the repo root's, whatever folder the chat runs in.
    let top = toplevel(cwd);
    // With -z, each entry is "added\tremoved\tpath\0".
    let mut entries: Vec<(String, String, String)> = text
        .split('\0')
        .filter(|e| !e.is_empty())
        .filter_map(|entry| {
            let mut parts = entry.splitn(3, '\t');
            Some((
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
            ))
        })
        .take(MAX_FILES)
        .collect();
    let tracked = entries.len();
    let room = MAX_FILES - tracked;
    for path in untracked(&top).into_iter().take(room) {
        entries.push((String::new(), "0".to_owned(), path));
    }
    let text_paths: Vec<&str> = entries[..tracked]
        .iter()
        .filter(|(a, _, _)| a != "-")
        .map(|(_, _, p)| p.as_str())
        .collect();
    let mut olds = head_contents(&top, &text_paths).into_iter();

    let mut files = Vec::new();
    for (n, (a, r, path)) in entries.into_iter().enumerate() {
        let is_new = n >= tracked;
        let removed = r.parse().unwrap_or(0);
        let mut file = FileDiff {
            path: path.clone(),
            added: a.parse().unwrap_or(0),
            removed,
            change: None,
            note: None,
        };
        if a == "-" {
            file.note = Some("binary".to_owned());
            files.push(file);
            continue;
        }
        let old = if is_new {
            Some(Vec::new())
        } else {
            olds.next().unwrap_or(Some(Vec::new()))
        };
        let new = match crate::diff::read_current(&top.join(&path).to_string_lossy()) {
            Ok(n) => n.unwrap_or_default(),
            Err(e) => {
                file.note = Some(e);
                files.push(file);
                continue;
            }
        };
        let Some(old) = old else {
            file.note = Some("too large to show".to_owned());
            files.push(file);
            continue;
        };
        if is_new {
            if new.contains('\0') {
                file.note = Some("binary".to_owned());
                files.push(file);
                continue;
            }
            file.added = new.lines().count();
        }
        file.change = Some(Change {
            path: path.clone(),
            hunks: vec![(String::from_utf8_lossy(&old).into_owned(), new)],
            first_line: Some(1),
        });
        files.push(file);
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
    let j = turbid_engine::Journal::open(journal).ok();
    let ran_local = |id: &str| {
        j.as_ref()
            .and_then(|j| j.routes_of_session(id).ok())
            .unwrap_or_default()
            .iter()
            .any(|r| r.starts_with("local:"))
    };
    let mut seen = HashSet::new();
    // Every session touched since the first day, however many and however big, with its
    // subagents' files (`<id>/subagents/*.jsonl`) counted as part of it.
    for (id, path) in jsonl_files(dir, since) {
        if ran_local(&id) {
            continue;
        }
        let mut files = vec![path];
        files.extend(
            jsonl_files(&dir.join(&id).join("subagents"), since)
                .into_iter()
                .map(|(_, p)| p),
        );
        let mut rows = Vec::new();
        let mut custom = false;
        for f in &files {
            if !usage_rows(f, first, end, &mut rows) {
                custom = true;
                break;
            }
        }
        // Sent through a custom endpoint, maybe a local model: not Claude's use.
        if custom {
            continue;
        }
        for (msg, ts, read, written) in rows {
            if !msg.is_empty() && !seen.insert(msg) {
                continue;
            }
            let i = starts.partition_point(|s| *s <= ts).saturating_sub(1);
            out[i].0 += read;
            out[i].1 += written;
        }
    }
    out
}

/// The regular `*.jsonl` files of `dir` modified since `since`, with their stems.
fn jsonl_files(dir: &Path, since: std::time::SystemTime) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter(|p| {
            std::fs::symlink_metadata(p)
                .is_ok_and(|m| m.is_file() && m.modified().is_ok_and(|t| t >= since))
        })
        .filter_map(|p| Some((p.file_stem()?.to_string_lossy().into_owned(), p)))
        .collect()
}

/// Add the usage of `path`'s assistant messages in `[first, end)` to `rows` as
/// `(message id, time, tokens read, tokens written)`, reading line by line. False when a line
/// shows the session went through a custom endpoint.
fn usage_rows(path: &Path, first: i64, end: i64, rows: &mut Vec<(String, i64, u64, u64)>) -> bool {
    use std::io::BufRead as _;
    let Ok(f) = std::fs::File::open(path) else {
        return true;
    };
    let mut r = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return true,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        // A route line ends the session's count; any other line naming the endpoint (a
        // reply quoting it) is read as usual.
        if line.contains("customEndpoint")
            && let Ok(v) = serde_json::from_str::<Value>(&line)
            && v["type"] == "api-request-route"
            && v["provider"] == "customEndpoint"
        {
            return false;
        }
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
        let u = &v["message"]["usage"];
        let get = |k: &str| u[k].as_u64().unwrap_or(0);
        let read = get("input_tokens")
            + get("cache_creation_input_tokens")
            + get("cache_read_input_tokens");
        rows.push((id, ts, read, get("output_tokens")));
    }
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
    fn claude_usage_counts_subagents_big_and_many_sessions_but_not_custom_endpoints() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let d = tmp.path();
        let user =
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "hi"}});
        let ts = "2026-12-14T10:00:00Z";
        session(d, "main", &[user.clone(), reply("m1", ts, 0, 1)]);
        let sub = d.join("main/subagents");
        std::fs::create_dir_all(&sub).unwrap_or_else(|e| panic!("{e}"));
        session(&sub, "agent-1", &[reply("a1", ts, 0, 10)]);
        // Over the 32 MB `/resume` reads: still counted.
        let pad = serde_json::json!({"type": "user", "message": {"role": "user",
            "content": "x".repeat(33 * 1024 * 1024)}});
        session(d, "big", &[pad, reply("b1", ts, 0, 100)]);
        // More sessions than `/resume` lists.
        for i in 0..60 {
            session(
                d,
                &format!("many{i}"),
                &[reply(&format!("n{i}"), ts, 0, 1000)],
            );
        }
        // Sent through a custom endpoint (maybe a local model): not Claude's.
        session(
            d,
            "proxied",
            &[
                reply("p1", ts, 0, 100_000),
                serde_json::json!({"type": "api-request-route", "provider": "customEndpoint"}),
            ],
        );
        let journal = d.join("journal.db");
        let d14 = parse_timestamp("2026-12-14T00:00:00Z").unwrap_or_default();
        let u = claude_usage(d, &journal, &[d14], d14 + 86_400_000);
        assert_eq!(u, vec![(6300, 1 + 10 + 100 + 60_000)]);
    }

    /// A commit that works whatever the user's git config says about signing.
    const COMMIT: &[&str] = &[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "x",
    ];

    /// A custom endpoint in a subagent's file drops the whole session; a reply that only
    /// mentions the word still counts.
    #[test]
    fn claude_usage_drops_sessions_routed_through_a_custom_endpoint_by_a_subagent() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let d = tmp.path();
        let ts = "2026-12-14T10:00:00Z";
        session(d, "routed", &[reply("r1", ts, 0, 1000)]);
        let sub = d.join("routed/subagents");
        std::fs::create_dir_all(&sub).unwrap_or_else(|e| panic!("{e}"));
        session(
            &sub,
            "agent-1",
            &[
                reply("r2", ts, 0, 10),
                serde_json::json!({"type": "api-request-route", "provider": "customEndpoint"}),
            ],
        );
        let mut mention = reply("k1", ts, 0, 7);
        mention["message"]["content"][0]["text"] = "set provider to customEndpoint".into();
        session(d, "talks", &[mention]);
        let journal = d.join("journal.db");
        let d14 = parse_timestamp("2026-12-14T00:00:00Z").unwrap_or_default();
        let u = claude_usage(d, &journal, &[d14], d14 + 86_400_000);
        assert_eq!(u, vec![(100, 7)]);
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
        assert!(git(COMMIT), "the test commit failed");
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

    #[test]
    fn a_command_past_its_time_is_stopped() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 5"]);
        let t = std::time::Instant::now();
        let e = run_with_timeout(cmd, None, std::time::Duration::from_millis(200), "sleep")
            .unwrap_err();
        assert!(e.contains("sleep took longer than"), "{e}");
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        let mut cmd = std::process::Command::new("cat");
        cmd.arg("-");
        let o = run_with_timeout(cmd, Some(b"fed"), std::time::Duration::from_secs(5), "cat")
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(o.stdout, b"fed");
    }

    #[test]
    fn the_diff_shows_untracked_files_many_files_and_skips_huge_old_ones() {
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
        std::fs::write(d.join("big.txt"), "x\n".repeat(1_500_000))
            .unwrap_or_else(|e| panic!("{e}"));
        for i in 0..50 {
            std::fs::write(d.join(format!("f{i:02}.txt")), "a\n").unwrap_or_else(|e| panic!("{e}"));
        }
        git(&["add", "."]);
        assert!(git(COMMIT), "the test commit failed");
        std::fs::write(d.join("big.txt"), "small now\n").unwrap_or_else(|e| panic!("{e}"));
        for i in 0..50 {
            std::fs::write(d.join(format!("f{i:02}.txt")), "b\n").unwrap_or_else(|e| panic!("{e}"));
        }
        std::fs::write(d.join(".gitignore"), "ignored.txt\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join("ignored.txt"), "no\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir(d.join("sub")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join("sub/new.txt"), "fresh\nfile\n").unwrap_or_else(|e| panic!("{e}"));

        let files = load_diff(&d.join("sub")).unwrap_or_else(|e| panic!("{e}"));
        let big = files
            .iter()
            .find(|f| f.path == "big.txt")
            .unwrap_or_else(|| panic!("big"));
        assert_eq!(big.note.as_deref(), Some("too large to show"));
        let changed = files
            .iter()
            .filter(|f| f.path.starts_with('f') && f.change.is_some())
            .count();
        assert_eq!(changed, 50);
        let f = files
            .iter()
            .find(|f| f.path == "f07.txt")
            .unwrap_or_else(|| panic!("f07"));
        assert_eq!(
            f.change.as_ref().map(|c| c.hunks[0].clone()),
            Some(("a\n".into(), "b\n".into()))
        );
        let new = files
            .iter()
            .find(|f| f.path == "sub/new.txt")
            .unwrap_or_else(|| panic!("untracked file missing: {files:?}"));
        assert_eq!((new.added, new.removed), (2, 0));
        assert_eq!(
            new.change.as_ref().map(|c| c.hunks[0].clone()),
            Some((String::new(), "fresh\nfile\n".into()))
        );
        assert!(files.iter().any(|f| f.path == ".gitignore"));
        assert!(!files.iter().any(|f| f.path == "ignored.txt"));
    }

    /// Fifty changed files cost two `git cat-file` calls, and an old version over
    /// `MAX_READ` is sized but never read.
    #[test]
    fn the_diff_reads_old_versions_in_two_batches_and_skips_huge_blobs() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let d = tmp.path().join("repo");
        std::fs::create_dir(&d).unwrap_or_else(|e| panic!("{e}"));
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&d)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !git(&["init", "-q"]) {
            return;
        }
        std::fs::write(d.join("big.txt"), "x\n".repeat(1_500_000))
            .unwrap_or_else(|e| panic!("{e}"));
        for i in 0..50 {
            std::fs::write(d.join(format!("f{i:02}.txt")), "a\n").unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(git(&["add", "."]));
        assert!(git(COMMIT), "the test commit failed");
        std::fs::write(d.join("big.txt"), "small now\n").unwrap_or_else(|e| panic!("{e}"));
        for i in 0..50 {
            std::fs::write(d.join(format!("f{i:02}.txt")), "b\n").unwrap_or_else(|e| panic!("{e}"));
        }
        let big_oid = std::process::Command::new("git")
            .args(["rev-parse", "HEAD:big.txt"])
            .current_dir(&d)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        assert!(!big_oid.is_empty());

        // A `git` that logs each call, and what `cat-file --batch` is asked to read.
        let calls = tmp.path().join("calls");
        let batch = tmp.path().join("batch");
        let wrapper = tmp.path().join("git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1 $2\" = 'cat-file --batch' ]; then\n  tee -a '{}' | exec git \"$@\"\nfi\nexec git \"$@\"\n",
                calls.display(),
                batch.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e}"));
        GIT.with(|g| *g.borrow_mut() = Some(wrapper));
        let files = load_diff(&d);
        GIT.with(|g| *g.borrow_mut() = None);
        let files = files.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(files.len(), 51);

        let calls = std::fs::read_to_string(&calls).unwrap_or_default();
        let cat_files: Vec<&str> = calls
            .lines()
            .filter(|l| l.starts_with("cat-file"))
            .collect();
        assert_eq!(
            cat_files,
            vec!["cat-file --batch-check", "cat-file --batch"],
            "{calls}"
        );
        let batch = std::fs::read_to_string(&batch).unwrap_or_default();
        assert_eq!(batch.lines().count(), 50, "{batch}");
        assert!(!batch.contains(&big_oid), "the huge blob was read: {batch}");
    }
}
