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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    UnknownField,
    UnparsedEvent,
    BackendError,
    Panic,
    VaultError,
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
        let id = incident_id(kind, signature)?;
        let path = self.path(&id);
        let now = now_ms();
        let incident = match read_incident(&path) {
            Ok(mut existing) => {
                existing.count = existing.count.saturating_add(1);
                existing.last_seen_ms = now.max(existing.last_seen_ms);
                existing.versions = versions;
                if existing.fixture.is_none() {
                    existing.fixture = fixture;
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
                fixture,
                state: IncidentState::Open,
            },
        };
        self.write(&incident)?;
        Ok(incident)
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
    pub fn set_state(&self, id: &str, state: IncidentState) -> anyhow::Result<()> {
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

/// Replaces every string leaf under the keys `text`, `content` (when it is a string),
/// `input`, `system` and `thinking` with `"<redacted N chars>"`, keeping the structure.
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
        assert_eq!(log.list().unwrap(), vec![b]);
        // No temp files are left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn incident_files_and_folder_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let incidents = dir.path().join("data/incidents");
        let log = IncidentLog::new(&incidents);
        let i = log
            .record(IncidentKind::Panic, "p", "t", v("0.1"), None)
            .unwrap();
        assert_eq!(mode(&incidents), 0o700);
        assert_eq!(mode(&incidents.join(format!("{}.json", i.id))), 0o600);
    }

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
}
