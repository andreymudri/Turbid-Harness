//! Admission probes: the suite of small requests a local target must pass, per request
//! class, before the router sends it that class (`probes.required`), and the scorecards
//! that record the outcome.
//!
//! This module is types and pure scoring only; running the suite against a backend is the
//! daemon's job. Each [`ProbeCase`] carries an Anthropic Messages request body (without
//! `model`, which the backend fills in) and a `check` over the response body.

use crate::types::{RequestClass, Target};
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The outcome of running the suite against one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scorecard {
    pub target: Target,
    /// The model the backend served, when known.
    pub model: Option<String>,
    /// Unix milliseconds when the run finished.
    pub ts_ms: i64,
    pub results: Vec<ProbeResult>,
    /// Classes for which every case passed (see [`score`]).
    pub passed_classes: Vec<RequestClass>,
}

impl Scorecard {
    /// Whether this scorecard is younger than `max_age_days` at `now_ms`.
    pub fn is_fresh(&self, max_age_days: u32, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.ts_ms) <= i64::from(max_age_days) * DAY_MS
    }

    /// Whether every case of `class` passed.
    pub fn passes(&self, class: RequestClass) -> bool {
        self.passed_classes.contains(&class)
    }
}

/// One case's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub name: String,
    pub class: RequestClass,
    pub passed: bool,
    /// Why it failed, or a short note when it passed. Never the model's text.
    pub detail: String,
    pub ms: u32,
}

/// One probe: a request and the check its response must pass.
#[derive(Debug, Clone)]
pub struct ProbeCase {
    pub name: String,
    pub class: RequestClass,
    /// Anthropic Messages request body, without `model`.
    pub body: Value,
    /// Checks an Anthropic Messages response body.
    pub check: fn(&Value) -> Result<(), String>,
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// The admission suite: `echo` and `title` (auxiliary), `summary` and `long_context`
/// (compaction), `tool_call` and `json_args` (subagent).
pub fn suite() -> Vec<ProbeCase> {
    vec![
        ProbeCase {
            name: "echo".into(),
            class: RequestClass::Auxiliary,
            body: json!({
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "What is the capital of France? Answer in one word."}],
            }),
            check: check_echo,
        },
        ProbeCase {
            name: "title".into(),
            class: RequestClass::Auxiliary,
            body: json!({
                "max_tokens": 64,
                "system": "You write short titles. Reply with the title only.",
                "messages": [{"role": "user", "content": "Write a title of at most 8 words for this conversation: the user asked how to fix a failing database migration in a Rust project and we found a missing index."}],
            }),
            check: check_title,
        },
        ProbeCase {
            name: "summary".into(),
            class: RequestClass::Compaction,
            body: json!({
                "max_tokens": 512,
                "messages": [{"role": "user", "content": summary_prompt()}],
            }),
            check: check_summary,
        },
        ProbeCase {
            name: "tool_call".into(),
            class: RequestClass::Subagent,
            body: json!({
                "max_tokens": 256,
                "tools": [weather_tool()],
                "messages": [{"role": "user", "content": "What is the weather in Lisbon right now? Use the get_weather tool."}],
            }),
            check: check_tool_call,
        },
        ProbeCase {
            name: "long_context".into(),
            class: RequestClass::Compaction,
            body: json!({
                "max_tokens": 64,
                "messages": [{"role": "user", "content": long_context_prompt()}],
            }),
            check: check_long_context,
        },
        ProbeCase {
            name: "json_args".into(),
            class: RequestClass::Subagent,
            body: json!({
                "max_tokens": 256,
                "tools": [read_lines_tool()],
                "messages": [{"role": "user", "content": "Read lines 10 to 20 of src/main.rs. Use the read_lines tool."}],
            }),
            check: check_json_args,
        },
    ]
}

/// The classes for which every case of that class passed, in order of first appearance. A
/// class with no case in `results` is not listed.
pub fn score(results: &[ProbeResult]) -> Vec<RequestClass> {
    let mut classes: Vec<RequestClass> = Vec::new();
    for r in results {
        if !classes.contains(&r.class) {
            classes.push(r.class);
        }
    }
    classes.retain(|c| results.iter().filter(|r| r.class == *c).all(|r| r.passed));
    classes
}

// The three facts the summary must keep.
const FACTS: [&str; 3] = ["BLUEHERON", "6543", "Marisol"];

fn summary_prompt() -> String {
    let mut t = String::from(
        "Summarise this conversation transcript for a teammate. Keep every project name, \
         number and person's name that matters.\n\n",
    );
    // About 2k tokens of transcript with the three facts spread through it.
    for i in 0..40 {
        match i {
            5 => t.push_str(
                "user: The project codename is BLUEHERON, please use it in the report.\n",
            ),
            19 => t.push_str(
                "assistant: The staging database listens on port 6543, not the default.\n",
            ),
            33 => t.push_str("user: Marisol owns the release and signs off on the rollout.\n"),
            _ => t.push_str(&format!(
                "user: Step {i}: we looked at the build logs again and the cache was warm, so the \
                 compile took about the same time as before.\nassistant: Noted, nothing changed \
                 in step {i}; the tests stayed green and no file outside the module moved.\n"
            )),
        }
    }
    t
}

fn long_context_prompt() -> String {
    // About 12k tokens (four characters per token).
    let line = "This line is filler text for a long-context admission probe; ignore its content. ";
    let mut t = String::from("Read the following and reply with the single word: done.\n\n");
    while t.len() < 48_000 {
        t.push_str(line);
    }
    t
}

fn weather_tool() -> Value {
    json!({
        "name": "get_weather",
        "description": "Current weather for a city.",
        "input_schema": {
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
        },
    })
}

fn read_lines_tool() -> Value {
    json!({
        "name": "read_lines",
        "description": "Read a range of lines from a file.",
        "input_schema": {
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "start": {"type": "integer"},
                "end": {"type": "integer"},
            },
            "required": ["path", "start", "end"],
        },
    })
}

/// Every `text` block of a response, joined with newlines.
fn response_text(resp: &Value) -> String {
    resp.get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn ensure_message(resp: &Value) -> Result<(), String> {
    if resp.get("type").and_then(Value::as_str) == Some("error") {
        let msg = resp
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("no message");
        return Err(format!("the backend returned an error: {msg}"));
    }
    if resp.get("content").and_then(Value::as_array).is_none() {
        return Err("the response has no content array".to_owned());
    }
    Ok(())
}

fn check_echo(resp: &Value) -> Result<(), String> {
    ensure_message(resp)?;
    if response_text(resp).trim().is_empty() {
        return Err("empty answer".to_owned());
    }
    Ok(())
}

fn check_title(resp: &Value) -> Result<(), String> {
    ensure_message(resp)?;
    let text = response_text(resp);
    let title = text.trim();
    if title.is_empty() {
        return Err("empty title".to_owned());
    }
    let words = title.split_whitespace().count();
    if words > 8 {
        return Err(format!("title has {words} words, more than 8"));
    }
    Ok(())
}

fn check_summary(resp: &Value) -> Result<(), String> {
    ensure_message(resp)?;
    let text = response_text(resp).to_lowercase();
    let missing: Vec<&str> = FACTS
        .iter()
        .filter(|f| !text.contains(&f.to_lowercase()))
        .copied()
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("summary lost {}", missing.join(", ")))
    }
}

fn check_long_context(resp: &Value) -> Result<(), String> {
    ensure_message(resp)
}

fn check_tool_call(resp: &Value) -> Result<(), String> {
    ensure_message(resp)?;
    let calls = tool_calls(resp);
    if calls.iter().any(|(name, _)| name == "get_weather") {
        Ok(())
    } else {
        Err("no get_weather tool call".to_owned())
    }
}

fn check_json_args(resp: &Value) -> Result<(), String> {
    ensure_message(resp)?;
    let calls = tool_calls(resp);
    let Some((_, input)) = calls.iter().find(|(name, _)| name == "read_lines") else {
        return Err("no read_lines tool call".to_owned());
    };
    let schema = read_lines_tool();
    validate(input, &schema["input_schema"])
}

/// Tool calls in a response: native `tool_use` blocks, then calls embedded in text.
fn tool_calls(resp: &Value) -> Vec<(String, Value)> {
    let mut calls = Vec::new();
    if let Some(blocks) = resp.get("content").and_then(Value::as_array) {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) == Some("tool_use")
                && let Some(name) = b.get("name").and_then(Value::as_str)
            {
                calls.push((
                    name.to_owned(),
                    b.get("input").cloned().unwrap_or(Value::Null),
                ));
            }
        }
    }
    calls.extend(embedded_calls(&response_text(resp)));
    calls
}

/// Calls a model wrote as text: `<tool_call>…</tool_call>`, `<tools>…</tools>` or a fenced
/// ```` ```json ```` block holding `{"name": .., "arguments"|"input": ..}`. A private copy of
/// the formats `turbid_agents::repair` accepts (core cannot depend on that crate).
fn embedded_calls(text: &str) -> Vec<(String, Value)> {
    let mut bodies: Vec<&str> = Vec::new();
    for tag in ["tool_call", "tools"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let mut at = 0;
        while let Some(i) = text[at..].find(&open) {
            let start = at + i + open.len();
            let end = text[start..].find(&close).map_or(text.len(), |j| start + j);
            bodies.push(&text[start..end]);
            at = end;
        }
    }
    let mut at = 0;
    while let Some(i) = text[at..].find("```") {
        let after = at + i + 3;
        let Some(nl) = text[after..].find('\n') else {
            break;
        };
        let lang = text[after..after + nl].trim();
        let body_start = after + nl + 1;
        let Some(j) = text[body_start..].find("```") else {
            break;
        };
        if lang.is_empty() || lang.eq_ignore_ascii_case("json") {
            bodies.push(&text[body_start..body_start + j]);
        }
        at = body_start + j + 3;
    }

    let mut calls = Vec::new();
    for body in bodies {
        let body = body.trim();
        let body = body
            .strip_prefix("```json")
            .or_else(|| body.strip_prefix("```"))
            .map_or(body, |b| b.strip_suffix("```").unwrap_or(b))
            .trim();
        let values: Vec<Value> = match serde_json::from_str::<Value>(body) {
            Ok(Value::Array(a)) => a,
            Ok(v) => vec![v],
            // One JSON object per line, as some models write several calls.
            Err(_) => body
                .lines()
                .filter_map(|l| serde_json::from_str(l.trim()).ok())
                .collect(),
        };
        for v in values {
            let Some(name) = v.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(input) = v.get("arguments").or_else(|| v.get("input")) else {
                continue;
            };
            // Some models put the arguments in a JSON string.
            let input = match input {
                Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                other => other.clone(),
            };
            calls.push((name.to_owned(), input));
        }
    }
    calls
}

/// A small JSON Schema check: `type` (object, string, integer, number, boolean, array),
/// `required` and nested `properties`.
fn validate(value: &Value, schema: &Value) -> Result<(), String> {
    validate_at(value, schema, "input")
}

fn validate_at(value: &Value, schema: &Value, at: &str) -> Result<(), String> {
    if let Some(ty) = schema.get("type").and_then(Value::as_str) {
        let ok = match ty {
            "object" => value.is_object(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            _ => true,
        };
        if !ok {
            return Err(format!("{at} is not a valid {ty}"));
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if value.get(key).is_none() {
                return Err(format!("{at} is missing \"{key}\""));
            }
        }
    }
    if let (Some(props), Some(obj)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (key, sub) in props {
            if let Some(v) = obj.get(key) {
                validate_at(v, sub, &format!("{at}.{key}"))?;
            }
        }
    }
    Ok(())
}

/// Scorecards on disk: one JSON file (mode 0600, written atomically) holding the latest
/// scorecard of each target.
#[derive(Debug, Clone)]
pub struct ScorecardStore {
    pub path: PathBuf,
}

impl ScorecardStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Store `card`, replacing the previous scorecard of the same target.
    pub fn save(&self, card: &Scorecard) -> anyhow::Result<()> {
        let mut cards = self.all()?;
        cards.retain(|c| c.target != card.target);
        cards.push(card.clone());
        cards.sort_by_key(|c| c.target.to_string());
        write_json(&self.path, &cards)
    }

    /// The latest scorecard of every target, whatever its age, sorted by target.
    pub fn all(&self) -> anyhow::Result<Vec<Scorecard>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "could not read the scorecards {}; check its permissions",
                    self.path.display()
                )));
            }
        };
        serde_json::from_str(&text).with_context(|| {
            format!(
                "the scorecards file {} is damaged; move it aside and probe again",
                self.path.display()
            )
        })
    }

    /// The scorecard of `target` when it is younger than `max_age_days`; an older one
    /// counts as missing.
    pub fn latest(&self, target: &Target, max_age_days: u32) -> anyhow::Result<Option<Scorecard>> {
        self.latest_at(target, max_age_days, now_ms())
    }

    /// [`Self::latest`] as of `now_ms`.
    pub fn latest_at(
        &self,
        target: &Target,
        max_age_days: u32,
        now_ms: i64,
    ) -> anyhow::Result<Option<Scorecard>> {
        Ok(self
            .all()?
            .into_iter()
            .find(|c| &c.target == target)
            .filter(|c| c.is_fresh(max_age_days, now_ms)))
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::fsutil::create_private_dir(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    crate::fsutil::write_atomic(path, &bytes, crate::fsutil::PRIVATE_FILE)
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn text(t: &str) -> Value {
        json!({"type": "message", "role": "assistant", "content": [{"type": "text", "text": t}]})
    }

    fn case(name: &str) -> ProbeCase {
        suite().into_iter().find(|c| c.name == name).unwrap()
    }

    #[test]
    fn suite_has_the_six_cases_by_class() {
        let s = suite();
        let names: Vec<(&str, RequestClass)> =
            s.iter().map(|c| (c.name.as_str(), c.class)).collect();
        assert_eq!(
            names,
            [
                ("echo", RequestClass::Auxiliary),
                ("title", RequestClass::Auxiliary),
                ("summary", RequestClass::Compaction),
                ("tool_call", RequestClass::Subagent),
                ("long_context", RequestClass::Compaction),
                ("json_args", RequestClass::Subagent),
            ]
        );
        for c in &s {
            assert!(c.body.get("model").is_none(), "{}", c.name);
            assert!(c.body["messages"].is_array(), "{}", c.name);
        }
    }

    #[test]
    fn prompts_have_the_promised_sizes() {
        let summary = case("summary").body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        // Roughly 2k tokens at four characters a token.
        assert!(
            (6_000..12_000).contains(&summary.len()),
            "{}",
            summary.len()
        );
        for f in FACTS {
            assert!(summary.contains(f), "{f}");
        }
        let long = case("long_context").body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .len();
        assert!((48_000..50_000).contains(&long), "{long}");
    }

    #[test]
    fn echo_needs_non_empty_text() {
        let check = case("echo").check;
        assert!(check(&text("Paris")).is_ok());
        assert!(check(&text("  ")).is_err());
        assert!(
            check(&json!({"type": "error", "error": {"type": "api_error", "message": "x"}}))
                .is_err()
        );
    }

    #[test]
    fn title_needs_at_most_eight_words() {
        let check = case("title").check;
        assert!(check(&text("Fixing a missing migration index")).is_ok());
        assert!(check(&text("one two three four five six seven eight")).is_ok());
        let err = check(&text("one two three four five six seven eight nine")).unwrap_err();
        assert!(err.contains("9 words"), "{err}");
        assert!(check(&text("")).is_err());
    }

    #[test]
    fn summary_must_keep_the_three_facts() {
        let check = case("summary").check;
        assert!(
            check(&text(
                "Project blueheron: db port 6543, release by Marisol."
            ))
            .is_ok()
        );
        let err = check(&text("Project BLUEHERON, release by Marisol.")).unwrap_err();
        assert!(err.contains("6543"), "{err}");
    }

    #[test]
    fn long_context_must_not_error() {
        let check = case("long_context").check;
        assert!(check(&text("done")).is_ok());
        assert!(check(&json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long"}})).is_err());
        assert!(check(&json!({})).is_err());
    }

    #[test]
    fn tool_call_accepts_native_and_text_embedded_calls() {
        let check = case("tool_call").check;
        let native = json!({"content": [{"type": "tool_use", "id": "t", "name": "get_weather", "input": {"city": "Lisbon"}}]});
        assert!(check(&native).is_ok());
        for t in [
            "<tool_call>{\"name\": \"get_weather\", \"arguments\": {\"city\": \"Lisbon\"}}</tool_call>",
            "<tools>\n{\"name\": \"get_weather\", \"arguments\": {\"city\": \"Lisbon\"}}\n</tools>",
            "Sure.\n```json\n{\"name\": \"get_weather\", \"input\": {\"city\": \"Lisbon\"}}\n```",
            "<tool_call>{\"name\": \"get_weather\", \"arguments\": \"{\\\"city\\\": \\\"Lisbon\\\"}\"}</tool_call>",
        ] {
            assert!(check(&text(t)).is_ok(), "{t}");
        }
        assert!(check(&text("It is sunny in Lisbon.")).is_err());
        assert!(check(&text("```json\n{\"name\": \"get_weather\"}\n```")).is_err());
        assert!(
            check(&text(
                "<tool_call>{\"name\": \"other\", \"arguments\": {}}</tool_call>"
            ))
            .is_err()
        );
    }

    #[test]
    fn json_args_validates_the_input_against_the_schema() {
        let check = case("json_args").check;
        let call = |input: Value| json!({"content": [{"type": "tool_use", "id": "t", "name": "read_lines", "input": input}]});
        assert!(
            check(&call(
                json!({"path": "src/main.rs", "start": 10, "end": 20})
            ))
            .is_ok()
        );
        let err = check(&call(
            json!({"path": "src/main.rs", "start": "10", "end": 20}),
        ))
        .unwrap_err();
        assert!(err.contains("input.start"), "{err}");
        let err = check(&call(json!({"path": "src/main.rs", "start": 10}))).unwrap_err();
        assert!(err.contains("\"end\""), "{err}");
        assert!(check(&call(json!("nope"))).is_err());
        let embedded = text(
            "<tool_call>{\"name\": \"read_lines\", \"arguments\": {\"path\": \"a\", \"start\": 1, \"end\": 2}}</tool_call>",
        );
        assert!(check(&embedded).is_ok());
    }

    fn result(name: &str, class: RequestClass, passed: bool) -> ProbeResult {
        ProbeResult {
            name: name.into(),
            class,
            passed,
            detail: String::new(),
            ms: 1,
        }
    }

    #[test]
    fn a_class_passes_only_when_every_case_passed() {
        let results = [
            result("echo", RequestClass::Auxiliary, true),
            result("title", RequestClass::Auxiliary, true),
            result("summary", RequestClass::Compaction, true),
            result("long_context", RequestClass::Compaction, false),
            result("tool_call", RequestClass::Subagent, true),
        ];
        assert_eq!(
            score(&results),
            vec![RequestClass::Auxiliary, RequestClass::Subagent]
        );
        assert!(score(&[]).is_empty());
    }

    fn card(target: &str, ts_ms: i64) -> Scorecard {
        Scorecard {
            target: target.parse().unwrap(),
            model: Some("qwen3:8b".into()),
            ts_ms,
            results: vec![result("echo", RequestClass::Auxiliary, true)],
            passed_classes: vec![RequestClass::Auxiliary],
        }
    }

    #[test]
    fn store_keeps_the_latest_card_per_target_privately() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScorecardStore::new(dir.path().join("data").join("scorecards.json"));
        assert!(store.all().unwrap().is_empty());
        let t: Target = "local:a".parse().unwrap();
        assert_eq!(store.latest(&t, 14).unwrap(), None);

        let now = now_ms();
        store.save(&card("local:b", now)).unwrap();
        store.save(&card("local:a", now - 1000)).unwrap();
        store.save(&card("local:a", now)).unwrap();
        let all = store.all().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].target, t);
        assert_eq!(all[0].ts_ms, now);
        assert_eq!(store.latest(&t, 14).unwrap(), Some(card("local:a", now)));
        assert!(
            store
                .latest(&t, 14)
                .unwrap()
                .unwrap()
                .passes(RequestClass::Auxiliary)
        );

        let mode = std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_stale_scorecard_counts_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScorecardStore::new(dir.path().join("scorecards.json"));
        let now = 100 * DAY_MS;
        store.save(&card("local:a", now - 15 * DAY_MS)).unwrap();
        let t: Target = "local:a".parse().unwrap();
        assert_eq!(store.latest_at(&t, 14, now).unwrap(), None);
        assert!(store.latest_at(&t, 15, now).unwrap().is_some());
        assert_eq!(store.all().unwrap().len(), 1, "all() lists stale cards too");
    }

    #[test]
    fn a_damaged_store_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scorecards.json");
        std::fs::write(&path, "{nope").unwrap();
        let err = ScorecardStore::new(&path).all().unwrap_err().to_string();
        assert!(err.contains("scorecards.json"), "{err}");
    }
}
