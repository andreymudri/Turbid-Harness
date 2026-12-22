//! Shadow replay (ADR-012): captured Claude-served requests and answers, scoring a local
//! answer against Claude's, and the store of shadow runs.
//!
//! Captures are the only place request bodies are kept (ADR-009); the proxy writes them only
//! with `capture.enabled`. Each is one JSON file, mode 0600, under `<dir>/<class>/`.

use crate::protocol::ShadowRun;
use crate::types::{RequestClass, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// One captured request and Claude's answer to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub id: String,
    pub class: RequestClass,
    /// Unix milliseconds.
    pub ts_ms: i64,
    /// The Anthropic Messages request body.
    pub request: Value,
    /// Claude's answer as a Messages API `message`.
    pub answer: Value,
}

/// Captures on disk, the newest `max_per_class` kept per class.
#[derive(Debug, Clone)]
pub struct CaptureStore {
    pub dir: PathBuf,
    pub max_per_class: u32,
}

impl CaptureStore {
    pub fn new(dir: impl Into<PathBuf>, max_per_class: u32) -> Self {
        Self {
            dir: dir.into(),
            max_per_class,
        }
    }

    fn class_dir(&self, class: RequestClass) -> PathBuf {
        self.dir.join(class_name(class))
    }

    /// Save one capture and return its id; older captures of `class` beyond
    /// `max_per_class` (at least 1) are deleted.
    pub fn save(
        &self,
        class: RequestClass,
        request: &Value,
        answer: &Value,
    ) -> anyhow::Result<String> {
        let nanos = next_nanos();
        let id = format!(
            "{}-{nanos:020}-{}",
            class_name(class),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let capture = Capture {
            id: id.clone(),
            class,
            ts_ms: i64::try_from(nanos / 1_000_000).unwrap_or(i64::MAX),
            request: request.clone(),
            answer: answer.clone(),
        };
        let dir = self.class_dir(class);
        crate::fsutil::create_private_dir(&self.dir)?;
        crate::fsutil::create_private_dir(&dir)?;
        let bytes = serde_json::to_vec(&capture)?;
        crate::fsutil::write_atomic(
            &dir.join(format!("{id}.json")),
            &bytes,
            crate::fsutil::PRIVATE_FILE,
        )?;
        let keep = self.max_per_class.max(1) as usize;
        for old in self.ids(class)?.into_iter().skip(keep) {
            let path = dir.join(format!("{old}.json"));
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(anyhow::Error::new(e).context(format!(
                    "could not delete the old capture {}; check its permissions",
                    path.display()
                )));
            }
        }
        Ok(id)
    }

    /// Capture ids of `class`, newest first.
    fn ids(&self, class: RequestClass) -> anyhow::Result<Vec<String>> {
        let dir = self.class_dir(class);
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "could not read the captures folder {}; check its permissions",
                    dir.display()
                )));
            }
        };
        let mut ids = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".json")
                && !id.starts_with('.')
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        Ok(ids)
    }

    /// Captures of `class`, newest first.
    pub fn list(&self, class: RequestClass) -> anyhow::Result<Vec<Capture>> {
        let dir = self.class_dir(class);
        self.ids(class)?
            .iter()
            .map(|id| read_capture(&dir.join(format!("{id}.json"))))
            .collect()
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<Capture>> {
        let valid = !id.is_empty()
            && id.len() <= 80
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            anyhow::bail!("\"{id}\" is not a capture id");
        }
        let prefix = id.split('-').next().unwrap_or_default();
        let Ok(class) = serde_json::from_value::<RequestClass>(Value::String(prefix.into())) else {
            return Ok(None);
        };
        let path = self.class_dir(class).join(format!("{id}.json"));
        if !path.is_file() {
            return Ok(None);
        }
        read_capture(&path).map(Some)
    }
}

fn class_name(class: RequestClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{class:?}").to_lowercase())
}

/// Unix nanoseconds, strictly increasing within this process so ids sort by save order.
fn next_nanos() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev + 1);
        match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(p) => prev = p,
        }
    }
}

fn read_capture(path: &std::path::Path) -> anyhow::Result<Capture> {
    use anyhow::Context as _;
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}; check its permissions", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("the capture {} is damaged; move it aside", path.display()))
}

/// Whether a local answer agrees with Claude's, and why (no prompt or answer text).
///
/// When Claude's answer ends in `tool_use`, the local one must call the same tools in the
/// same order with inputs that pass the request's tool schemas. Otherwise the local answer
/// must have text, not be cut off (`stop_reason` is not `max_tokens`), and share words with
/// Claude's: token-set Jaccard similarity of at least 0.35 for `auxiliary` and `compaction`,
/// 0.25 for other classes.
pub fn agree(
    class: RequestClass,
    claude: &Value,
    local: &Value,
    tools: &[Value],
) -> (bool, String) {
    if claude["stop_reason"] == "tool_use" {
        let want = tool_calls(claude);
        let got = tool_calls(local);
        let names = |calls: &[(&str, &Value)]| {
            if calls.is_empty() {
                "none".to_owned()
            } else {
                calls.iter().map(|c| c.0).collect::<Vec<_>>().join(", ")
            }
        };
        let same = want.len() == got.len() && want.iter().zip(&got).all(|(a, b)| a.0 == b.0);
        if !same {
            return (
                false,
                format!(
                    "tool calls differ: claude {}; local {}",
                    names(&want),
                    names(&got)
                ),
            );
        }
        for (name, input) in &got {
            let schema = tools
                .iter()
                .find(|t| t["name"] == *name)
                .and_then(|t| t.get("input_schema"));
            if let Err(detail) = crate::guard::validate(schema, input) {
                return (
                    false,
                    format!("local call to {name} fails its schema: {detail}"),
                );
            }
        }
        return (true, format!("same tool calls: {}", names(&got)));
    }
    let text = answer_text(local);
    if text.trim().is_empty() {
        return (false, "local answer is empty".into());
    }
    if local["stop_reason"] == "max_tokens" {
        return (false, "local answer was cut off at max_tokens".into());
    }
    let min = match class {
        RequestClass::Auxiliary | RequestClass::Compaction => 0.35,
        _ => 0.25,
    };
    let sim = jaccard(&answer_text(claude), &text);
    if sim >= min {
        (true, format!("text similarity {sim:.2} meets {min:.2}"))
    } else {
        (false, format!("text similarity {sim:.2} below {min:.2}"))
    }
}

fn tool_calls(message: &Value) -> Vec<(&str, &Value)> {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| (b["name"].as_str().unwrap_or_default(), &b["input"]))
        .collect()
}

fn answer_text(message: &Value) -> String {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Jaccard similarity of the lower-cased alphanumeric word sets of `a` and `b`.
fn jaccard(a: &str, b: &str) -> f64 {
    use std::collections::HashSet;
    let words = |s: &str| -> HashSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let (a, b) = (words(a), words(b));
    let union = a.union(&b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(&b).count() as f64 / union as f64
}

/// Shadow runs in one JSON file (mode 0600, written atomically).
#[derive(Debug, Clone)]
pub struct ShadowRunStore {
    pub path: PathBuf,
}

impl ShadowRunStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn load(&self) -> anyhow::Result<Vec<ShadowRun>> {
        use anyhow::Context as _;
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "could not read {}; check its permissions",
                    self.path.display()
                )));
            }
        };
        serde_json::from_str(&text).with_context(|| {
            format!(
                "the shadow runs file {} is damaged; move it aside and run turbid shadow again",
                self.path.display()
            )
        })
    }

    /// Add `run`, replacing a saved run with the same id.
    pub fn save(&self, run: &ShadowRun) -> anyhow::Result<()> {
        let mut runs = self.load()?;
        match runs.iter_mut().find(|r| r.id == run.id) {
            Some(r) => *r = run.clone(),
            None => runs.push(run.clone()),
        }
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::fsutil::create_private_dir(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&runs)?;
        crate::fsutil::write_atomic(&self.path, &bytes, crate::fsutil::PRIVATE_FILE)
    }

    /// The newest run for `target` and `class`.
    pub fn latest(
        &self,
        target: &Target,
        class: RequestClass,
    ) -> anyhow::Result<Option<ShadowRun>> {
        Ok(self
            .all()?
            .into_iter()
            .find(|r| &r.target == target && r.class == class))
    }

    /// Every run, newest first.
    pub fn all(&self) -> anyhow::Result<Vec<ShadowRun>> {
        let mut runs = self.load()?;
        runs.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(runs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ShadowSample;
    use serde_json::json;

    fn mode(path: &std::path::Path) -> Option<u32> {
        crate::fsutil::mode_of(&std::fs::metadata(path).unwrap())
    }

    #[test]
    fn captures_round_trip_private_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let store = CaptureStore::new(dir.path().join("captures"), 3);
        let mut ids = Vec::new();
        for i in 0..5 {
            let req = json!({"model": "claude-sonnet-4-5", "messages": [{"role": "user", "content": format!("q{i}")}]});
            let ans = json!({"type": "message", "content": [{"type": "text", "text": format!("a{i}")}], "stop_reason": "end_turn"});
            ids.push(store.save(RequestClass::Auxiliary, &req, &ans).unwrap());
        }
        store
            .save(RequestClass::Main, &json!({"n": 1}), &json!({}))
            .unwrap();
        let aux = store.list(RequestClass::Auxiliary).unwrap();
        assert_eq!(
            aux.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
            vec![ids[4].clone(), ids[3].clone(), ids[2].clone()]
        );
        assert_eq!(aux[0].request["messages"][0]["content"], "q4");
        assert_eq!(aux[0].answer["content"][0]["text"], "a4");
        assert_eq!(aux[0].class, RequestClass::Auxiliary);
        assert_eq!(store.list(RequestClass::Main).unwrap().len(), 1);
        assert!(store.list(RequestClass::Subagent).unwrap().is_empty());
        assert_eq!(store.get(&ids[4]).unwrap().unwrap(), aux[0]);
        assert_eq!(store.get(&ids[0]).unwrap(), None);
        assert!(store.get("../../etc/passwd").is_err());

        let class_dir = dir.path().join("captures").join("auxiliary");
        assert!(mode(&dir.path().join("captures")).is_none_or(|m| m == 0o700));
        assert!(mode(&class_dir).is_none_or(|m| m == 0o700));
        let files: Vec<_> = std::fs::read_dir(&class_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 3);
        for f in files {
            assert!(mode(&f).is_none_or(|m| m == 0o600), "{}", f.display());
        }
    }

    #[test]
    fn missing_store_lists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = CaptureStore::new(dir.path().join("none"), 3);
        assert!(store.list(RequestClass::Main).unwrap().is_empty());
        assert_eq!(store.get("main-1-abc").unwrap(), None);
    }

    fn tools() -> Vec<Value> {
        vec![
            json!({"name": "read", "input_schema": {"type": "object", "required": ["path"], "properties": {"path": {"type": "string"}}}}),
            json!({"name": "grep", "input_schema": {"type": "object", "properties": {"pattern": {"type": "string"}}}}),
        ]
    }

    fn tool_answer(calls: &[(&str, Value)]) -> Value {
        let content: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(i, (n, input))| json!({"type": "tool_use", "id": format!("t{i}"), "name": n, "input": input}))
            .collect();
        json!({"type": "message", "content": content, "stop_reason": "tool_use"})
    }

    fn text_answer(text: &str, stop: &str) -> Value {
        json!({"type": "message", "content": [{"type": "text", "text": text}], "stop_reason": stop})
    }

    #[test]
    fn tool_answers_agree_on_names_order_and_schema() {
        let c = RequestClass::Main;
        let claude = tool_answer(&[
            ("read", json!({"path": "a"})),
            ("grep", json!({"pattern": "x"})),
        ]);
        let same = tool_answer(&[("read", json!({"path": "b"})), ("grep", json!({}))]);
        let (ok, why) = agree(c, &claude, &same, &tools());
        assert!(ok, "{why}");
        assert_eq!(why, "same tool calls: read, grep");

        let swapped = tool_answer(&[("grep", json!({})), ("read", json!({"path": "b"}))]);
        let (ok, why) = agree(c, &claude, &swapped, &tools());
        assert!(!ok);
        assert_eq!(
            why,
            "tool calls differ: claude read, grep; local grep, read"
        );

        let invalid = tool_answer(&[("read", json!({})), ("grep", json!({}))]);
        let (ok, why) = agree(c, &claude, &invalid, &tools());
        assert!(!ok);
        assert_eq!(
            why,
            "local call to read fails its schema: missing required key `path`"
        );

        let (ok, why) = agree(
            c,
            &claude,
            &text_answer("I would read a", "end_turn"),
            &tools(),
        );
        assert!(!ok);
        assert_eq!(why, "tool calls differ: claude read, grep; local none");
    }

    #[test]
    fn text_answers_agree_on_shared_words() {
        let claude = text_answer(
            "The config file sets the proxy port to 8080 for local use.",
            "end_turn",
        );
        let close = text_answer("The proxy port in the config file is 8080.", "end_turn");
        let (ok, why) = agree(RequestClass::Main, &claude, &close, &[]);
        assert!(ok, "{why}");
        assert!(why.starts_with("text similarity 0."), "{why}");

        let far = text_answer("Bananas are yellow and grow in bunches.", "end_turn");
        let (ok, why) = agree(RequestClass::Main, &claude, &far, &[]);
        assert!(!ok);
        assert!(
            why.starts_with("text similarity 0.") && why.ends_with("below 0.25"),
            "{why}"
        );

        let (ok, why) = agree(
            RequestClass::Main,
            &claude,
            &text_answer("", "end_turn"),
            &[],
        );
        assert!(!ok);
        assert_eq!(why, "local answer is empty");

        let (ok, why) = agree(
            RequestClass::Main,
            &claude,
            &text_answer("The config", "max_tokens"),
            &[],
        );
        assert!(!ok);
        assert_eq!(why, "local answer was cut off at max_tokens");
    }

    #[test]
    fn auxiliary_and_compaction_need_more_overlap() {
        // 3 shared of 10 distinct words: 0.3.
        let claude = text_answer("alpha beta gamma delta epsilon zeta", "end_turn");
        let local = text_answer("alpha beta gamma eta theta iota kappa", "end_turn");
        assert!(agree(RequestClass::Main, &claude, &local, &[]).0);
        assert!(agree(RequestClass::Subagent, &claude, &local, &[]).0);
        let (ok, why) = agree(RequestClass::Auxiliary, &claude, &local, &[]);
        assert!(!ok);
        assert_eq!(why, "text similarity 0.30 below 0.35");
        assert!(!agree(RequestClass::Compaction, &claude, &local, &[]).0);
    }

    fn run(id: &str, target: &str, class: RequestClass, ts_ms: i64) -> ShadowRun {
        ShadowRun {
            id: id.into(),
            target: target.parse().unwrap(),
            class,
            ts_ms,
            samples: 2,
            agreed: 1,
            agreement: 0.5,
            details: vec![ShadowSample {
                capture_id: "c1".into(),
                agreed: true,
                reason: "same tool calls: read".into(),
            }],
        }
    }

    #[test]
    fn shadow_runs_are_stored_and_queried() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShadowRunStore::new(dir.path().join("shadow.json"));
        assert!(store.all().unwrap().is_empty());
        let t: Target = "local:qwen".parse().unwrap();
        assert_eq!(store.latest(&t, RequestClass::Main).unwrap(), None);

        store
            .save(&run("r1", "local:qwen", RequestClass::Main, 10))
            .unwrap();
        store
            .save(&run("r2", "local:qwen", RequestClass::Main, 30))
            .unwrap();
        store
            .save(&run("r3", "local:qwen", RequestClass::Subagent, 40))
            .unwrap();
        store
            .save(&run("r4", "local:other", RequestClass::Main, 50))
            .unwrap();
        let mut updated = run("r1", "local:qwen", RequestClass::Main, 20);
        updated.agreed = 2;
        store.save(&updated).unwrap();

        let all = store.all().unwrap();
        assert_eq!(
            all.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r4", "r3", "r2", "r1"]
        );
        assert_eq!(all[3].agreed, 2);
        assert_eq!(
            store.latest(&t, RequestClass::Main).unwrap().unwrap().id,
            "r2"
        );
        assert_eq!(store.latest(&t, RequestClass::Compaction).unwrap(), None);
        assert!(mode(&dir.path().join("shadow.json")).is_none_or(|m| m == 0o600));
    }
}
