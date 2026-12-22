//! Incidents: things Turbid failed to handle (ADR-013). Implemented by plan task T3.

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Incident {
    /// Stable id derived from `kind` + `signature`, e.g. `i-3f2a9c1e`.
    pub id: String,
    pub kind: IncidentKind,
    /// What identifies "the same problem", e.g. the unknown field name.
    pub signature: String,
    pub title: String,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub count: u32,
    pub versions: Versions,
    /// Redacted fixture (no prompt text), JSON.
    pub fixture: Option<serde_json::Value>,
    pub state: IncidentState,
    /// The trace of the request that first hit this incident, when there was one.
    #[serde(default)]
    pub trace_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    UnknownField,
    UnparsedEvent,
    BackendError,
    Panic,
    VaultError,
    /// The stream guard rejected a local model's output (ADR-005).
    GuardFailure,
    /// An error Turbid had no handling for.
    UnhandledError,
    /// A local server cut a prompt to its served context (numbers only, never text).
    ContextTruncated,
    /// A session stopped past the quality gates' block limit (the last reason, no code).
    GateForcedRelease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentState {
    Open,
    Drafted,
    Fixed,
    Dismissed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Versions {
    pub turbid: String,
    pub claude_code: Option<String>,
    pub backend: Option<String>,
}

/// One JSON file per incident in `dir`; recording the same signature again bumps `count`.
pub struct IncidentLog {
    pub dir: PathBuf,
}

impl IncidentLog {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }
    pub fn record(
        &self,
        kind: IncidentKind,
        signature: &str,
        title: &str,
        versions: Versions,
        fixture: Option<serde_json::Value>,
    ) -> anyhow::Result<Incident> {
        self.record_traced(kind, signature, title, versions, fixture, None)
    }
    /// [`IncidentLog::record`] naming the trace that hit it; an existing incident keeps its
    /// first trace id.
    pub fn record_traced(
        &self,
        kind: IncidentKind,
        signature: &str,
        title: &str,
        versions: Versions,
        fixture: Option<serde_json::Value>,
        trace_id: Option<&str>,
    ) -> anyhow::Result<Incident> {
        self.record_traced_with(kind, signature, title, versions, move || fixture, trace_id)
    }

    /// [`IncidentLog::record_traced`] with the fixture built only when the incident is new
    /// (or has none yet): a repeat only bumps the count. Records are serialized across
    /// threads and processes by a lock file in the folder, so no count is lost.
    pub fn record_traced_with(
        &self,
        kind: IncidentKind,
        signature: &str,
        title: &str,
        versions: Versions,
        fixture: impl FnOnce() -> Option<serde_json::Value>,
        trace_id: Option<&str>,
    ) -> anyhow::Result<Incident> {
        let id = incident_id(kind, signature)?;
        let _lock = self.lock()?;
        let path = self.path(&id);
        let now = now_ms();
        let incident = match read_incident(&path) {
            Ok(mut existing) => {
                existing.count = existing.count.saturating_add(1);
                existing.last_seen_ms = now.max(existing.last_seen_ms);
                existing.versions = versions;
                if existing.fixture.is_none() {
                    existing.fixture = fixture();
                }
                if existing.trace_id.is_none() {
                    existing.trace_id = trace_id.map(str::to_owned);
                }
                existing
            }
            Err(_) => Incident {
                id,
                kind,
                signature: signature.to_owned(),
                title: title.to_owned(),
                first_seen_ms: now,
                last_seen_ms: now,
                count: 1,
                versions,
                fixture: fixture(),
                state: IncidentState::Open,
                trace_id: trace_id.map(str::to_owned),
            },
        };
        self.write(&incident)?;
        Ok(incident)
    }

    /// An exclusive lock on the folder's `.lock` file, held until the file is dropped.
    fn lock(&self) -> anyhow::Result<std::fs::File> {
        crate::fsutil::create_private_dir(&self.dir).with_context(|| {
            format!(
                "could not create the incidents folder {}; check that it is writable",
                self.dir.display()
            )
        })?;
        let path = self.dir.join(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("could not open {}; check its permissions", path.display()))?;
        file.lock()
            .with_context(|| format!("could not lock {}", path.display()))?;
        Ok(file)
    }
    pub fn list(&self) -> anyhow::Result<Vec<Incident>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "could not read the incidents folder {}; check its permissions",
                    self.dir.display()
                )));
            }
        };
        let mut out = Vec::new();
        for entry in entries {
            let path = match entry {
                Ok(e) => e.path(),
                Err(e) => {
                    tracing::warn!(error = %e, "skipping an unreadable incident entry");
                    continue;
                }
            };
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match read_incident(&path) {
                Ok(i) => out.push(i),
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "skipping an unreadable incident file");
                }
            }
        }
        out.sort_by_key(|i| std::cmp::Reverse(i.last_seen_ms));
        Ok(out)
    }
    /// The incident `id`, or `None` when there is none. An id that is not of the
    /// `i-<hex>` form is an error.
    pub fn get(&self, id: &str) -> anyhow::Result<Option<Incident>> {
        check_id(id)?;
        let path = self.path(id);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map(Some).with_context(|| {
                format!(
                    "the incident file {} is damaged; delete it and let the incident recur",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::Error::new(e).context(format!(
                "could not read {}; check its permissions",
                path.display()
            ))),
        }
    }
    pub fn set_state(&self, id: &str, state: IncidentState) -> anyhow::Result<()> {
        let _lock = self.lock()?;
        let path = self.path(id);
        let mut incident = read_incident(&path).map_err(|_| {
            anyhow::anyhow!(
                "no incident {id} in {}; check the id against the incident list",
                self.dir.display()
            )
        })?;
        incident.state = state;
        self.write(&incident)
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn write(&self, incident: &Incident) -> anyhow::Result<()> {
        crate::fsutil::create_private_dir(&self.dir).with_context(|| {
            format!(
                "could not create the incidents folder {}; check that it is writable",
                self.dir.display()
            )
        })?;
        let mut text = serde_json::to_string_pretty(incident)?;
        text.push('\n');
        write_atomic(&self.path(&incident.id), text.as_bytes())
    }
}

/// Incident ids are `i-` and lowercase hex, so they never name a path outside the folder.
fn check_id(id: &str) -> anyhow::Result<()> {
    let ok = id
        .strip_prefix("i-")
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if !ok {
        anyhow::bail!("\"{id}\" is not an incident id such as i-3f2a9c1e");
    }
    Ok(())
}

/// The top-level keys of a Messages request `body` outside the fields Anthropic's Messages
/// API documents, sorted. Nested keys are not looked at; a non-object body has none.
pub fn unknown_fields(body: &serde_json::Value) -> Vec<String> {
    const KNOWN: [&str; 19] = [
        "model",
        "messages",
        "system",
        "max_tokens",
        "metadata",
        "stop_sequences",
        "stream",
        "temperature",
        "top_p",
        "top_k",
        "tools",
        "tool_choice",
        "thinking",
        "container",
        "mcp_servers",
        "service_tier",
        "context_management",
        "output_format",
        "betas",
    ];
    let mut out: Vec<String> = body
        .as_object()
        .map(|map| {
            map.keys()
                .filter(|k| !KNOWN.contains(&k.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Longest name [`safe_name`] shows as it is.
const MAX_SHOWN_NAME: usize = 64;

/// `name` as it may appear in an incident signature or title, a trace, or a prompt built
/// from them: itself when it is 1 to 64 chars of `[A-Za-z0-9_.:-]`, else [`opaque_name`].
/// Use it for names that come from the request or config; names a model or backend made up
/// go through [`opaque_name`] directly.
pub fn safe_name(name: &str, what: &str) -> String {
    let plain = !name.is_empty()
        && name.len() <= MAX_SHOWN_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'));
    if plain {
        name.to_owned()
    } else {
        opaque_name(name, what)
    }
}

/// `<{what}, N chars, h:XXXXXXXX>`: the length and a short hash of `name`, never its text, so
/// the same name maps to the same label without free text reaching incidents or prompts.
pub fn opaque_name(name: &str, what: &str) -> String {
    let hex = crate::trust::sha256_hex(name.as_bytes());
    format!("<{what}, {} chars, h:{}>", name.chars().count(), &hex[..8])
}

/// `i-` + the first 8 hex digits of sha256(`kind` + NUL + `signature`), with `kind` in its
/// snake_case wire form.
fn incident_id(kind: IncidentKind, signature: &str) -> anyhow::Result<String> {
    let kind = match serde_json::to_value(kind)? {
        serde_json::Value::String(s) => s,
        other => anyhow::bail!("unexpected incident kind {other}"),
    };
    let mut data = kind.into_bytes();
    data.push(0);
    data.extend_from_slice(signature.as_bytes());
    let hex = crate::trust::sha256_hex(&data);
    Ok(format!("i-{}", &hex[..8]))
}

fn read_incident(path: &Path) -> anyhow::Result<Incident> {
    let text = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Writes `bytes` privately (0600) through a fresh temp file and a rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    crate::fsutil::write_atomic(path, bytes, crate::fsutil::PRIVATE_FILE)
}

const REDACTED_KEYS: [&str; 4] = ["text", "input", "system", "thinking"];

/// Strings longer than this many chars are redacted wherever they sit.
const MAX_KEPT_CHARS: usize = 32;

/// Replaces every string leaf under the keys `text`, `content` (when it is a string),
/// `input`, `system` and `thinking`, and every other string longer than 32 chars, with
/// `"<redacted N chars>"`, keeping the structure and every key.
pub fn redact(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let redact_whole =
                        REDACTED_KEYS.contains(&k.as_str()) || (k == "content" && v.is_string());
                    let v = if redact_whole {
                        redact_all(v)
                    } else {
                        redact(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::String(s) if s.chars().count() > MAX_KEPT_CHARS => redact_all(value),
        other => other.clone(),
    }
}

/// Replaces every string leaf in `value`.
fn redact_all(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(s) => Value::String(format!("<redacted {} chars>", s.chars().count())),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_all(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_all).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(turbid: &str) -> Versions {
        Versions {
            turbid: turbid.into(),
            claude_code: Some("2.1.0".into()),
            backend: None,
        }
    }

    #[test]
    fn id_is_prefix_of_sha256_of_kind_and_signature() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(&dir.path().join("incidents"));
        let i = log
            .record(IncidentKind::UnknownField, "foo", "t", v("0.1"), None)
            .unwrap();
        // sha256("unknown_field\0foo"), computed independently with `sha256sum`.
        assert_eq!(i.id, format!("i-{}", &EXPECTED_SHA[..8]));
        assert!(
            dir.path()
                .join("incidents")
                .join(format!("{}.json", i.id))
                .exists()
        );
        assert_eq!(i.count, 1);
        assert_eq!(i.state, IncidentState::Open);
        assert_eq!(i.first_seen_ms, i.last_seen_ms);
    }

    const EXPECTED_SHA: &str = "bd8595669b73d6c89b8873f29c83d4b6a366a797d482f8e33d7c6262603ebd29";

    #[test]
    fn recording_again_bumps_and_keeps_first_values() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        let a = log
            .record(
                IncidentKind::BackendError,
                "sig",
                "first",
                v("0.1"),
                Some(json!({"n": 1})),
            )
            .unwrap();
        log.set_state(&a.id, IncidentState::Drafted).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = log
            .record(
                IncidentKind::BackendError,
                "sig",
                "second",
                v("0.2"),
                Some(json!({"n": 2})),
            )
            .unwrap();
        assert_eq!(b.id, a.id);
        assert_eq!(b.count, 2);
        assert_eq!(b.first_seen_ms, a.first_seen_ms);
        assert!(b.last_seen_ms > a.last_seen_ms);
        assert_eq!(b.versions, v("0.2"));
        assert_eq!(b.state, IncidentState::Drafted);
        assert_eq!(b.fixture, Some(json!({"n": 1})));
        let id = b.id.clone();
        assert_eq!(log.list().unwrap(), vec![b]);
        // No temp files are left behind (the lock file stays).
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [".lock".to_owned(), format!("{id}.json")]);
    }

    fn mode(p: &Path) -> Option<u32> {
        crate::fsutil::mode_of(&std::fs::metadata(p).unwrap())
    }

    #[test]
    fn incident_files_and_folder_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let incidents = dir.path().join("data/incidents");
        let log = IncidentLog::new(&incidents);
        let i = log
            .record(IncidentKind::Panic, "p", "t", v("0.1"), None)
            .unwrap();
        assert!(mode(&incidents).is_none_or(|m| m == 0o700));
        assert!(mode(&incidents.join(format!("{}.json", i.id))).is_none_or(|m| m == 0o600));
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_never_follows_a_planted_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        let target = dir.path().join("x.json");
        // Every temp name the old scheme could pick.
        for name in [
            format!(".x.json.tmp-{}", std::process::id()),
            ".x.json.tmp".to_owned(),
        ] {
            std::os::unix::fs::symlink(&victim, dir.path().join(name)).unwrap();
        }
        write_atomic(&target, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert!(!std::fs::symlink_metadata(&target).unwrap().is_symlink());
    }

    #[test]
    fn concurrent_write_atomic_calls_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("same.json");
        let handles: Vec<_> = (0..16)
            .map(|n| {
                let target = target.clone();
                std::thread::spawn(move || {
                    (0..20)
                        .map(|_| write_atomic(&target, format!("{n}").as_bytes()))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for h in handles {
            for r in h.join().unwrap() {
                r.unwrap();
            }
        }
        // Only the target remains: no temp files are left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn file_is_pretty_json() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        let i = log
            .record(IncidentKind::Panic, "p", "t", v("0.1"), None)
            .unwrap();
        let text = std::fs::read_to_string(dir.path().join(format!("{}.json", i.id))).unwrap();
        assert!(text.starts_with("{\n  \""));
    }

    #[test]
    fn list_sorts_newest_first_and_skips_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        assert!(
            IncidentLog::new(&dir.path().join("none"))
                .list()
                .unwrap()
                .is_empty()
        );
        let a = log
            .record(IncidentKind::Panic, "a", "a", v("0.1"), None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = log
            .record(IncidentKind::Panic, "b", "b", v("0.1"), None)
            .unwrap();
        std::fs::write(dir.path().join("i-broken.json"), "not json").unwrap();
        let ids: Vec<String> = log.list().unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![b.id, a.id]);
    }

    #[test]
    fn set_state_on_unknown_id_errors() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        assert!(log.set_state("i-00000000", IncidentState::Fixed).is_err());
    }

    #[test]
    fn redact_replaces_prompt_strings_and_keeps_structure() {
        let body = json!({
            "model": "qwen3:8b",
            "max_tokens": 10,
            "system": [{"type": "text", "text": "be brief"}],
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                    {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "src/a.rs", "n": 3}},
                    {"type": "text", "text": "ok"}
                ]}
            ]
        });
        let out = redact(&body);
        assert_eq!(
            out,
            json!({
                "model": "qwen3:8b",
                "max_tokens": 10,
                "system": [{"type": "<redacted 4 chars>", "text": "<redacted 8 chars>"}],
                "messages": [
                    {"role": "user", "content": "<redacted 5 chars>"},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "<redacted 3 chars>", "signature": "sig"},
                        {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "<redacted 8 chars>", "n": 3}},
                        {"type": "text", "text": "<redacted 2 chars>"}
                    ]}
                ]
            })
        );
    }
    #[test]
    fn new_kinds_have_snake_case_wire_names() {
        assert_eq!(
            serde_json::to_value(IncidentKind::GuardFailure).unwrap(),
            json!("guard_failure")
        );
        assert_eq!(
            serde_json::to_value(IncidentKind::UnhandledError).unwrap(),
            json!("unhandled_error")
        );
        assert_eq!(
            serde_json::to_value(IncidentKind::ContextTruncated).unwrap(),
            json!("context_truncated")
        );
        assert_eq!(
            serde_json::from_value::<IncidentKind>(json!("context_truncated")).unwrap(),
            IncidentKind::ContextTruncated
        );
    }

    #[test]
    fn unknown_fields_lists_keys_outside_the_messages_api() {
        let body = json!({
            "model": "m", "messages": [], "system": "s", "max_tokens": 1, "metadata": {},
            "stop_sequences": [], "stream": true, "temperature": 0.1, "top_p": 1, "top_k": 1,
            "tools": [], "tool_choice": {}, "thinking": {}, "container": "c",
            "mcp_servers": [], "service_tier": "auto", "context_management": {},
            "output_format": {}, "betas": []
        });
        assert_eq!(unknown_fields(&body), Vec::<String>::new());
        let mut body = body;
        body["zeta_field"] = json!(1);
        body["alpha_field"] = json!({"text": "nested keys are not looked at"});
        assert_eq!(unknown_fields(&body), ["alpha_field", "zeta_field"]);
        assert_eq!(unknown_fields(&json!([1, 2])), Vec::<String>::new());
    }

    #[test]
    fn get_returns_a_recorded_incident_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        assert_eq!(log.get("i-00000000").unwrap(), None);
        let a = log
            .record(IncidentKind::GuardFailure, "g", "t", v("0.3"), None)
            .unwrap();
        assert_eq!(log.get(&a.id).unwrap(), Some(a));
        assert!(log.get("../escape").is_err(), "ids are not paths");
    }

    #[test]
    fn concurrent_records_of_one_signature_all_count() {
        let dir = tempfile::tempdir().unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    // A log per thread, as the daemon and the MCP servers each have their own.
                    let log = IncidentLog::new(&path);
                    for _ in 0..25 {
                        log.record(IncidentKind::BackendError, "b 500", "t", v("0.3"), None)
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let all = IncidentLog::new(dir.path()).list().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].count, 200);
    }

    #[test]
    fn the_fixture_is_built_only_for_a_new_incident() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        let built = std::cell::Cell::new(0);
        for _ in 0..3 {
            log.record_traced_with(
                IncidentKind::GuardFailure,
                "g",
                "t",
                v("0.3"),
                || {
                    built.set(built.get() + 1);
                    Some(serde_json::json!({"request": "shape"}))
                },
                None,
            )
            .unwrap();
        }
        assert_eq!(built.get(), 1);
    }

    #[test]
    fn record_traced_keeps_the_first_trace_id() {
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        let a = log
            .record_traced(
                IncidentKind::UnhandledError,
                "e",
                "t",
                v("0.3"),
                None,
                Some("t1"),
            )
            .unwrap();
        assert_eq!(a.trace_id.as_deref(), Some("t1"));
        let b = log
            .record_traced(
                IncidentKind::UnhandledError,
                "e",
                "t",
                v("0.3"),
                None,
                Some("t2"),
            )
            .unwrap();
        assert_eq!(b.trace_id.as_deref(), Some("t1"));
        let c = log
            .record(IncidentKind::Panic, "p", "t", v("0.3"), None)
            .unwrap();
        assert_eq!(c.trace_id, None);
    }

    #[test]
    fn m2_incident_files_still_read() {
        let m2 = json!({
            "id": "i-0123abcd", "kind": "panic", "signature": "p", "title": "t",
            "first_seen_ms": 1, "last_seen_ms": 1, "count": 1,
            "versions": {"turbid": "0.2.0", "claude_code": null, "backend": null},
            "fixture": null, "state": "open"
        });
        let i: Incident = serde_json::from_value(m2).unwrap();
        assert_eq!(i.trace_id, None);
    }

    #[test]
    fn redact_replaces_long_strings_anywhere() {
        let long = "x".repeat(33);
        let exact = "y".repeat(32);
        let body = json!({
            "model": "qwen3:8b",
            "metadata": {"user_id": long, "short": exact},
            "tools": [{"name": "read", "description": long}],
            "messages": [{"role": "user", "content": [{"type": "image", "source": {"data": long}}]}]
        });
        let out = redact(&body);
        assert_eq!(
            out,
            json!({
                "model": "qwen3:8b",
                "metadata": {"user_id": "<redacted 33 chars>", "short": exact},
                "tools": [{"name": "read", "description": "<redacted 33 chars>"}],
                "messages": [{"role": "user", "content": [{"type": "image", "source": {"data": "<redacted 33 chars>"}}]}]
            })
        );
    }

    #[test]
    fn a_recorded_fixture_never_contains_the_prompt() {
        // Prompt text longer than 32 chars is redacted wherever it sits; shorter prompt
        // text only under the keys that carry it (`text`, `thinking`, `content`, `input`,
        // `system`).
        const LONG: &str = "SENTINEL prompt text that must never be stored";
        const SHORT: &str = "SENTINEL-short";
        let body = json!({
            "model": "qwen3:8b",
            "max_tokens": 64,
            "system": SHORT,
            "metadata": {"user_id": LONG},
            "unknown_extension": {"note": LONG, "nested": [LONG]},
            "tools": [{"name": "read", "description": LONG, "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": SHORT},
                {"role": "user", "content": [{"type": "text", "text": SHORT}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": SHORT, "signature": "sig"},
                    {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": SHORT}},
                    {"type": "text", "text": LONG}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": SHORT},
                    {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": SHORT}]}
                ]}
            ]
        });
        let dir = tempfile::tempdir().unwrap();
        let log = IncidentLog::new(dir.path());
        let i = log
            .record(
                IncidentKind::UnknownField,
                "unknown_extension",
                "t",
                v("0.3"),
                Some(redact(&body)),
            )
            .unwrap();
        let text = std::fs::read_to_string(dir.path().join(format!("{}.json", i.id))).unwrap();
        assert!(!text.contains("SENTINEL"), "{text}");
        let fixture = i.fixture.unwrap();
        assert_eq!(
            fixture["model"], "qwen3:8b",
            "structure and short values kept"
        );
        assert_eq!(fixture["messages"][2]["content"][1]["name"], "read");
        assert!(fixture["unknown_extension"].get("nested").is_some());
    }
}
