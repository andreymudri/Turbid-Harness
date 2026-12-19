//! Schema dialects: normalization of each tool's `input_schema` to the JSON Schema keywords
//! a local backend kind accepts, the hint kept in a property's description for a dropped
//! constraint, the parsing of a backend's 400 that names a rejected keyword, and the store
//! of keywords a backend has been seen to reject.
//! Design adapted from jcode's `crates/jcode-schema-dialect` (MIT, (c) 2025 Jeremy Huang).

use crate::config::BackendKind;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// The JSON Schema subset a backend kind understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Anthropic: schemas are sent untouched.
    Passthrough,
    Ollama,
    LlamaCpp,
    Vllm,
    Sglang,
    LmStudio,
}

const COMMON: &[&str] = &[
    "type",
    "properties",
    "required",
    "items",
    "enum",
    "const",
    "description",
    "title",
    "default",
    "additionalProperties",
    "anyOf",
    "oneOf",
    "allOf",
    "$ref",
    "$defs",
    "definitions",
    "nullable",
    "format",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "pattern",
    "examples",
];
const EXTENDED: &[&str] = &[
    "prefixItems",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
];
const OLLAMA_REMOVED: &[&str] = &["$ref", "$defs", "definitions", "pattern", "format"];
const MAX_REF_DEPTH: usize = 8;

impl Dialect {
    /// The dialect for a backend kind; Anthropic is `Passthrough`.
    pub fn for_kind(kind: &BackendKind) -> Self {
        match kind {
            BackendKind::Anthropic => Self::Passthrough,
            BackendKind::Ollama => Self::Ollama,
            BackendKind::LlamaCpp => Self::LlamaCpp,
            BackendKind::Vllm => Self::Vllm,
            BackendKind::Sglang => Self::Sglang,
            BackendKind::LmStudio => Self::LmStudio,
            // Both send OpenAI-style function schemas, which vLLM's dialect describes.
            BackendKind::Openai | BackendKind::Qe => Self::Vllm,
        }
    }

    /// Keywords this dialect accepts in a JSON Schema (allowlist). A `learned` keyword is
    /// refused in every non-passthrough dialect.
    pub fn accepts(self, keyword: &str, learned: &[String]) -> bool {
        match self {
            Self::Passthrough => true,
            _ if learned.iter().any(|l| l == keyword) => false,
            Self::Ollama => COMMON.contains(&keyword) && !OLLAMA_REMOVED.contains(&keyword),
            _ => COMMON.contains(&keyword) || EXTENDED.contains(&keyword),
        }
    }
}

/// How a keyword's value holds sub-schemas.
enum Child {
    SchemaOrList,
    SchemaList,
    /// A map whose keys are names, not keywords, and whose values are schemas.
    NameMap,
    Opaque,
}

fn child_kind(keyword: &str) -> Child {
    match keyword {
        "items" | "additionalProperties" => Child::SchemaOrList,
        "anyOf" | "oneOf" | "allOf" | "prefixItems" => Child::SchemaList,
        "properties" | "$defs" | "definitions" => Child::NameMap,
        _ => Child::Opaque,
    }
}

/// Normalize every tool's `input_schema` in `tools` in place; returns the sorted, deduped
/// keywords dropped. With `describe`, a dropped constraint becomes a hint appended to the
/// nearest `description` ("(must match pattern ^a), (at least 3 items)"). `Passthrough`
/// never mutates.
pub fn normalize(
    tools: &mut [Value],
    dialect: Dialect,
    learned: &[String],
    describe: bool,
) -> Vec<String> {
    let mut dropped = BTreeSet::new();
    if dialect == Dialect::Passthrough {
        return Vec::new();
    }
    for tool in tools {
        let Some(schema) = tool.get_mut("input_schema") else {
            continue;
        };
        if dialect == Dialect::Ollama {
            let root = schema.clone();
            inline_refs(schema, &root, 0, &mut Vec::new(), &mut dropped);
            // Inlined definitions are not a dropped constraint.
            if let Value::Object(m) = schema {
                m.remove("$defs");
                m.remove("definitions");
            }
        }
        clean(schema, dialect, learned, describe, &mut dropped);
    }
    dropped.into_iter().collect()
}

fn ref_name(r: &str) -> Option<&str> {
    r.strip_prefix("#/$defs/")
        .or_else(|| r.strip_prefix("#/definitions/"))
}

fn inline_refs(
    node: &mut Value,
    root: &Value,
    depth: usize,
    stack: &mut Vec<String>,
    dropped: &mut BTreeSet<String>,
) {
    let Value::Object(map) = node else { return };
    if let Some(Value::String(r)) = map.get("$ref").cloned() {
        let target = ref_name(&r).and_then(|n| {
            ["$defs", "definitions"]
                .iter()
                .find_map(|k| root.get(k).and_then(|d| d.get(n)))
        });
        let mut resolved = match target {
            Some(t) if depth < MAX_REF_DEPTH && !stack.contains(&r) => {
                let mut t = t.clone();
                stack.push(r.clone());
                inline_refs(&mut t, root, depth + 1, stack, dropped);
                stack.pop();
                t
            }
            Some(_) => serde_json::json!({"type": "object"}),
            None => {
                dropped.insert("$ref".to_string());
                serde_json::json!({"type": "object"})
            }
        };
        map.remove("$ref");
        if let Value::Object(res) = &mut resolved {
            for (k, v) in std::mem::take(map) {
                res.insert(k, v);
            }
        }
        *node = resolved;
        // Siblings merged above were not walked; walk the merged node's other children.
        if let Value::Object(map) = node {
            walk_children(map, |c| inline_refs(c, root, depth, stack, dropped));
        }
        return;
    }
    walk_children(map, |c| inline_refs(c, root, depth, stack, dropped));
}

/// Calls `f` on every direct sub-schema of the schema object `map`.
fn walk_children(map: &mut Map<String, Value>, mut f: impl FnMut(&mut Value)) {
    for (key, value) in map.iter_mut() {
        match (child_kind(key), value) {
            (Child::SchemaOrList, v @ Value::Object(_)) => f(v),
            (Child::SchemaOrList | Child::SchemaList, Value::Array(list)) => {
                list.iter_mut().for_each(&mut f);
            }
            (Child::NameMap, Value::Object(names)) => names.values_mut().for_each(&mut f),
            _ => {}
        }
    }
}

fn hint(keyword: &str, value: &Value) -> Option<String> {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    Some(match keyword {
        "pattern" => format!("must match pattern {}", text(value)),
        "format" => format!("format {}", text(value)),
        "minItems" => format!("at least {} items", text(value)),
        "maxItems" => format!("at most {} items", text(value)),
        "minLength" => format!("at least {} characters", text(value)),
        "maxLength" => format!("at most {} characters", text(value)),
        "minimum" => format!("at least {}", text(value)),
        "maximum" => format!("at most {}", text(value)),
        "exclusiveMinimum" => format!("greater than {}", text(value)),
        "exclusiveMaximum" => format!("less than {}", text(value)),
        "multipleOf" => format!("a multiple of {}", text(value)),
        "uniqueItems" if value == &Value::Bool(true) => "items must be unique".to_string(),
        _ => return None,
    })
}

fn clean(
    node: &mut Value,
    dialect: Dialect,
    learned: &[String],
    describe: bool,
    dropped: &mut BTreeSet<String>,
) {
    let Value::Object(map) = node else { return };
    let mut hints = Vec::new();
    let doomed: Vec<String> = map
        .keys()
        .filter(|k| !dialect.accepts(k, learned))
        .cloned()
        .collect();
    for key in doomed {
        if let Some(value) = map.remove(&key) {
            if describe && let Some(h) = hint(&key, &value) {
                hints.push(format!("({h})"));
            }
            dropped.insert(key);
        }
    }
    if !hints.is_empty() {
        let extra = hints.join(", ");
        let merged = match map.get("description") {
            Some(Value::String(d)) if !d.is_empty() => format!("{d} {extra}"),
            _ => extra,
        };
        map.insert("description".into(), Value::String(merged));
    }
    walk_children(map, |c| clean(c, dialect, learned, describe, dropped));
}

/// Keywords every schema is built from; a backend never rejects these, so a body that
/// seems to blame one is echoed text and is never returned or learned.
const STRUCTURAL: &[&str] = &[
    "type",
    "properties",
    "required",
    "items",
    "description",
    "enum",
    "anyOf",
    "oneOf",
    "allOf",
    "$ref",
    "title",
    "default",
    "const",
];

fn valid_keyword(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 40
        && !STRUCTURAL.contains(&word)
        && word
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '$' || c == '_')
}

/// The human-readable message of a backend's error body: `error.message`, `message` or a
/// string `error` when the body is JSON, else the text itself.
fn error_message(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return body.to_string();
    };
    let pick = v
        .pointer("/error/message")
        .or_else(|| v.get("message"))
        .or_else(|| v.get("error"))
        .and_then(Value::as_str);
    pick.map_or_else(|| body.to_string(), str::to_string)
}

/// The schema keyword a backend's 400 error body blames, if any. Only the error message is
/// searched, and of the markers found the one nearest its start wins, so schema or
/// description text echoed after it cannot steer the result.
pub fn rejected_keyword(error_text: &str) -> Option<String> {
    let message = error_message(error_text);
    let lower = message.to_ascii_lowercase();
    // (marker, the keyword must be quoted or braced when the marker has no colon)
    const MARKERS: &[(&str, bool)] = &[
        ("keyword:", false),
        ("feature:", false),
        ("unrecognized schema:", false),
        ("keyword ", true),
    ];
    // What follows "Unrecognized schema:" is an echoed schema; only its first key counts.
    let schema_at = lower.find("unrecognized schema:");
    let mut best: Option<(usize, String)> = None;
    for (marker, needs_quote) in MARKERS {
        for (at, _) in lower.match_indices(marker) {
            if schema_at.is_some_and(|s| at > s) {
                break;
            }
            if best.as_ref().is_some_and(|(b, _)| *b <= at) {
                break;
            }
            let rest = message[at + marker.len()..].trim_start();
            let stripped = rest.trim_start_matches(['{', ' ', '"', '\'', '`', '\\']);
            let quoted = stripped.len() != rest.len();
            if *needs_quote && !quoted {
                continue;
            }
            let word: String = stripped
                .chars()
                .take_while(|c| c.is_ascii_alphabetic() || *c == '$' || *c == '_')
                .collect();
            if valid_keyword(&word) {
                best = Some((at, word));
                break;
            }
        }
    }
    best.map(|(_, w)| w)
}

/// Learned rejections, per backend name, in a JSON file (0600, written atomically).
pub struct QuirkStore {
    path: PathBuf,
}

impl QuirkStore {
    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    fn read(&self) -> BTreeMap<String, Vec<String>> {
        std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Keywords `backend` was seen to reject; empty when the file is missing or corrupt.
    pub fn learned(&self, backend: &str) -> Vec<String> {
        self.read().remove(backend).unwrap_or_default()
    }

    /// Records that `backend` rejects `keyword`. A keyword that does not look like a schema
    /// keyword is ignored.
    pub fn learn(&self, backend: &str, keyword: &str) -> anyhow::Result<()> {
        if !valid_keyword(keyword) {
            return Ok(());
        }
        let mut all = self.read();
        let list = all.entry(backend.to_string()).or_default();
        if list.iter().any(|k| k == keyword) {
            return Ok(());
        }
        list.push(keyword.to_string());
        list.sort();
        let bytes = serde_json::to_vec_pretty(&all)?;
        crate::fsutil::write_atomic(&self.path, &bytes, crate::fsutil::PRIVATE_FILE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt as _;

    const UNSUPPORTED: &[&str] = &[
        "not",
        "if",
        "then",
        "else",
        "patternProperties",
        "dependentRequired",
        "dependentSchemas",
        "unevaluatedProperties",
        "contains",
        "uniqueItems",
        "$schema",
        "$id",
        "$comment",
    ];

    fn tool_with_everything() -> Value {
        let mut inner = json!({"type": "string"});
        for k in UNSUPPORTED {
            inner[*k] = json!(1);
        }
        json!({"name": "t", "input_schema": {
            "type": "object",
            "$schema": "x",
            "properties": {"a": {"type": "array", "items": inner.clone(),
                "anyOf": [inner.clone()], "not": {}}},
            "additionalProperties": inner,
        }})
    }

    fn all_keys(v: &Value, out: &mut BTreeSet<String>) {
        if let Value::Object(m) = v {
            for (k, c) in m {
                if !matches!(k.as_str(), "properties") {
                    out.insert(k.clone());
                }
                all_keys(c, out);
            }
        } else if let Value::Array(l) = v {
            l.iter().for_each(|c| all_keys(c, out));
        }
    }

    #[test]
    fn every_dialect_drops_unsupported_keywords_at_depth() {
        for d in [
            Dialect::Ollama,
            Dialect::LlamaCpp,
            Dialect::Vllm,
            Dialect::Sglang,
            Dialect::LmStudio,
        ] {
            let mut tools = vec![tool_with_everything()];
            let dropped = normalize(&mut tools, d, &[], false);
            for k in UNSUPPORTED {
                assert!(dropped.contains(&(*k).to_string()), "{d:?} missed {k}");
            }
            let mut keys = BTreeSet::new();
            all_keys(&tools[0]["input_schema"], &mut keys);
            for k in UNSUPPORTED {
                assert!(!keys.contains(*k), "{d:?} kept {k}");
            }
            let mut sorted = dropped.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(dropped, sorted);
        }
    }

    #[test]
    fn passthrough_never_mutates() {
        let mut tools = vec![tool_with_everything()];
        let before = tools.clone();
        assert!(normalize(&mut tools, Dialect::Passthrough, &["type".into()], true).is_empty());
        assert_eq!(tools, before);
    }

    #[test]
    fn for_kind_maps_every_backend() {
        assert_eq!(
            Dialect::for_kind(&BackendKind::Anthropic),
            Dialect::Passthrough
        );
        assert_eq!(Dialect::for_kind(&BackendKind::Ollama), Dialect::Ollama);
        assert_eq!(Dialect::for_kind(&BackendKind::LmStudio), Dialect::LmStudio);
    }

    #[test]
    fn dialects_differ_on_extended_and_ollama_keywords() {
        let s = || {
            vec![json!({"input_schema": {"type": "object", "properties": {
                "n": {"type": "number", "exclusiveMinimum": 0, "multipleOf": 2,
                      "pattern": "^a", "format": "uri"}}}})]
        };
        let mut o = s();
        let d = normalize(&mut o, Dialect::Ollama, &[], false);
        assert_eq!(d, ["exclusiveMinimum", "format", "multipleOf", "pattern"]);
        let mut l = s();
        assert!(normalize(&mut l, Dialect::LlamaCpp, &[], false).is_empty());
        assert_eq!(l, s());
    }

    #[test]
    fn property_named_like_a_keyword_survives() {
        let mut t = vec![json!({"input_schema": {"type": "object", "properties": {
            "pattern": {"type": "string"}, "not": {"type": "string"},
            "$defs": {"type": "string"}}, "required": ["pattern"]}})];
        assert!(normalize(&mut t, Dialect::Ollama, &[], true).is_empty());
        let props = &t[0]["input_schema"]["properties"];
        assert!(props.get("pattern").is_some() && props.get("not").is_some());
        assert!(props.get("$defs").is_some());
    }

    #[test]
    fn ollama_inlines_refs_and_breaks_cycles() {
        let mut t = vec![json!({"input_schema": {
            "type": "object",
            "properties": {
                "a": {"$ref": "#/$defs/Leaf", "description": "mine"},
                "b": {"$ref": "#/definitions/Node"}},
            "$defs": {"Leaf": {"type": "string", "title": "L"}},
            "definitions": {"Node": {"type": "object",
                "properties": {"next": {"$ref": "#/definitions/Node"}}}}}})];
        let dropped = normalize(&mut t, Dialect::Ollama, &[], false);
        assert!(dropped.is_empty());
        let s = &t[0]["input_schema"];
        assert!(s.get("$defs").is_none() && s.get("definitions").is_none());
        assert_eq!(s["properties"]["a"]["type"], "string");
        assert_eq!(s["properties"]["a"]["description"], "mine");
        assert_eq!(
            s["properties"]["b"]["properties"]["next"],
            json!({"type": "object"})
        );
        assert!(!s.to_string().contains("$ref"));
    }

    #[test]
    fn describe_appends_hints() {
        let mut t = vec![json!({"input_schema": {"type": "object", "properties": {
            "p": {"type": "string", "description": "A path.", "pattern": "^a"},
            "l": {"type": "array", "uniqueItems": true, "maxItems": 2}}}})];
        normalize(&mut t, Dialect::Ollama, &[], true);
        let p = &t[0]["input_schema"]["properties"];
        assert_eq!(p["p"]["description"], "A path. (must match pattern ^a)");
        let mut l = vec![json!({"input_schema": {"type": "array", "uniqueItems": true}})];
        normalize(&mut l, Dialect::LlamaCpp, &[], true);
        assert_eq!(
            l[0]["input_schema"]["description"],
            "(items must be unique)"
        );
        let mut n = vec![json!({"input_schema": {"type": "string", "pattern": "^a"}})];
        normalize(&mut n, Dialect::Ollama, &[], false);
        assert!(n[0]["input_schema"].get("description").is_none());
    }

    #[test]
    fn learned_keywords_are_removed_everywhere() {
        let learned = vec!["minItems".to_string()];
        assert!(!Dialect::Vllm.accepts("minItems", &learned));
        assert!(Dialect::Vllm.accepts("minItems", &[]));
        let mut t = vec![json!({"input_schema": {"type": "array", "minItems": 3}})];
        let d = normalize(&mut t, Dialect::Sglang, &learned, true);
        assert_eq!(d, ["minItems"]);
        assert_eq!(t[0]["input_schema"]["description"], "(at least 3 items)");
    }

    #[test]
    fn rejected_keyword_recognises_backend_shapes() {
        let cases = [
            (
                "Unsupported JSON schema keyword: 'patternProperties'",
                Some("patternProperties"),
            ),
            (r#"invalid tool schema: unknown keyword "not""#, Some("not")),
            (
                r#"json_schema_to_grammar: Unrecognized schema: {"not": {"type": "x"}}"#,
                Some("not"),
            ),
            (
                "Unsupported schema feature: uniqueItems",
                Some("uniqueItems"),
            ),
            ("keyword is not supported", None),
            ("connection reset", None),
            ("Unsupported schema feature: a-very-odd", Some("a")),
            (
                "Unsupported schema feature: abcdefghijklmnopqrstuvwxyzabcdefghijklmnop",
                None,
            ),
        ];
        for (text, want) in cases {
            assert_eq!(rejected_keyword(text).as_deref(), want, "{text}");
        }
    }

    #[test]
    fn rejected_keyword_reads_json_wrapped_bodies() {
        let cases = [
            (
                r#"{"error":{"message":"Unsupported JSON schema keyword: 'patternProperties'"}}"#,
                Some("patternProperties"),
            ),
            (
                r#"{"error":{"code":400,"message":"invalid tool schema: unknown keyword \"not\"","type":"invalid_request_error"}}"#,
                Some("not"),
            ),
            (
                r#"{"error":{"message":"json_schema_to_grammar: Unrecognized schema: {\"not\": {\"type\": \"x\"}}"}}"#,
                Some("not"),
            ),
            (
                r#"{"message":"Unsupported schema feature: uniqueItems"}"#,
                Some("uniqueItems"),
            ),
            (
                r#"{"error":"Unsupported schema feature: contains"}"#,
                Some("contains"),
            ),
        ];
        for (text, want) in cases {
            assert_eq!(rejected_keyword(text).as_deref(), want, "{text}");
        }
        // Backslash-escaped text that is not valid JSON still parses.
        assert_eq!(
            rejected_keyword(r#"unknown keyword \"not\" (truncated"#).as_deref(),
            Some("not")
        );
    }

    #[test]
    fn echoed_text_cannot_name_structural_or_later_keywords() {
        let echo = r#"{"error":{"message":"bad request","detail":"Unsupported JSON schema keyword: 'not'"},"echo":"Unsupported JSON schema keyword: 'x'"}"#;
        assert_eq!(rejected_keyword(echo), None);
        let structural = r#"{"error":{"message":"Unsupported JSON schema keyword: 'properties'"}}"#;
        assert_eq!(rejected_keyword(structural), None);
        for k in STRUCTURAL {
            assert_eq!(
                rejected_keyword(&format!("unknown keyword: {k}")),
                None,
                "{k}"
            );
        }
        // The marker nearest the start wins over one inside the echoed schema.
        let nested = r#"{"error":{"message":"json_schema_to_grammar: Unrecognized schema: {\"not\": {\"description\": \"Unsupported JSON schema keyword: 'contains'\"}}"}}"#;
        assert_eq!(rejected_keyword(nested).as_deref(), Some("not"));
        let desc =
            r#"Unrecognized schema: {"description": "Unsupported schema feature: contains"}"#;
        assert_eq!(rejected_keyword(desc), None);
    }

    #[test]
    fn structural_keywords_are_never_learned() {
        let dir = tempfile::tempdir().unwrap();
        let store = QuirkStore::open(dir.path().join("q.json"));
        for k in STRUCTURAL {
            store.learn("b", k).unwrap();
        }
        assert!(store.learned("b").is_empty());
    }

    #[test]
    fn quirk_store_round_trips_with_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quirks.json");
        let store = QuirkStore::open(path.clone());
        assert!(store.learned("ollama").is_empty());
        store.learn("ollama", "not").unwrap();
        store.learn("ollama", "not").unwrap();
        store.learn("ollama", "contains").unwrap();
        store.learn("vllm", "if").unwrap();
        store.learn("vllm", "bad word!").unwrap();
        let reopened = QuirkStore::open(path.clone());
        assert_eq!(reopened.learned("ollama"), ["contains", "not"]);
        assert_eq!(reopened.learned("vllm"), ["if"]);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn corrupt_quirk_file_reads_as_empty_and_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quirks.json");
        std::fs::write(&path, b"{not json").unwrap();
        let store = QuirkStore::open(path);
        assert!(store.learned("ollama").is_empty());
        store.learn("ollama", "not").unwrap();
        assert_eq!(store.learned("ollama"), ["not"]);
    }
}
