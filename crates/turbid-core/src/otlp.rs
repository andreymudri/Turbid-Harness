//! OpenTelemetry export encoding (ADR-023): traces as an OTLP/HTTP JSON
//! `ExportTraceServiceRequest`, one span per trace, with GenAI semantic-convention attribute
//! names. Only the keys in [`ATTRIBUTE_KEYS`] are ever written, all of them metadata, so no
//! prompt or answer text can reach a span (ADR-009).

use crate::config::BackendKind;
use crate::protocol::{TraceRecord, Verdict};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;

/// Every attribute key a span may carry.
pub const ATTRIBUTE_KEYS: &[&str] = &[
    "gen_ai.operation.name",
    "gen_ai.system",
    "gen_ai.request.model",
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "turbid.class",
    "turbid.target",
    "turbid.rule",
    "turbid.verdict",
    "turbid.escalated_to",
    "turbid.origin",
];

/// Spans for `traces`. `gen_ai.system` is `anthropic` for `claude:` targets and `local` for
/// others; use [`spans_with_kinds`] to name the backend kind instead.
pub fn spans(service: &str, traces: &[TraceRecord]) -> Value {
    spans_with_kinds(service, traces, &HashMap::new())
}

/// Spans for `traces`, `kinds` mapping a backend name (the part after `local:`) to its kind
/// for `gen_ai.system`. `gen_ai.request.model` is the target's name (backend or Claude alias).
pub fn spans_with_kinds(
    service: &str,
    traces: &[TraceRecord],
    kinds: &HashMap<String, BackendKind>,
) -> Value {
    let spans: Vec<Value> = traces.iter().map(|t| span(t, kinds)).collect();
    json!({
        "resourceSpans": [{
            "resource": {"attributes": [string_attr("service.name", service)]},
            "scopeSpans": [{
                "scope": {"name": "turbid", "version": env!("CARGO_PKG_VERSION")},
                "spans": spans,
            }],
        }],
    })
}

/// OTLP `SPAN_KIND_CLIENT`.
const SPAN_KIND_CLIENT: u8 = 3;
/// OTLP `STATUS_CODE_OK` and `STATUS_CODE_ERROR`.
const STATUS_OK: u8 = 1;
const STATUS_ERROR: u8 = 2;

fn span(t: &TraceRecord, kinds: &HashMap<String, BackendKind>) -> Value {
    let (prefix, name) = t.target.split_once(':').unwrap_or(("local", &t.target));
    let system = if prefix == "claude" {
        "anthropic".to_owned()
    } else {
        kinds
            .get(name)
            .and_then(|k| serde_json::to_value(k).ok())
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "local".to_owned())
    };
    let start = u64::try_from(t.ts_ms)
        .unwrap_or(0)
        .saturating_mul(1_000_000);
    let end = start.saturating_add(u64::from(t.duration_ms).saturating_mul(1_000_000));
    let mut attributes = vec![
        string_attr("gen_ai.operation.name", "chat"),
        string_attr("gen_ai.system", &system),
        string_attr("gen_ai.request.model", name),
        int_attr("gen_ai.usage.input_tokens", t.tokens_in),
        int_attr("gen_ai.usage.output_tokens", t.tokens_out),
        string_attr("turbid.class", &serde_name(&t.class)),
        string_attr("turbid.target", &t.target),
        string_attr("turbid.verdict", &serde_name(&t.verdict)),
    ];
    for (key, value) in [
        ("turbid.rule", &t.rule),
        ("turbid.escalated_to", &t.escalated_to),
        ("turbid.origin", &t.origin),
    ] {
        if let Some(v) = value {
            attributes.push(string_attr(key, v));
        }
    }
    let status = if t.verdict == Verdict::Failed {
        STATUS_ERROR
    } else {
        STATUS_OK
    };
    json!({
        "traceId": hex(&Sha256::digest(t.id.as_bytes())[..16]),
        "spanId": hex(&Sha256::digest(format!("span:{}", t.id).as_bytes())[..8]),
        "name": format!("chat {name}"),
        "kind": SPAN_KIND_CLIENT,
        "startTimeUnixNano": start.to_string(),
        "endTimeUnixNano": end.to_string(),
        "attributes": attributes,
        "status": {"code": status},
    })
}

fn string_attr(key: &str, value: &str) -> Value {
    json!({"key": key, "value": {"stringValue": value}})
}

/// OTLP JSON writes 64-bit integers as decimal strings.
fn int_attr(key: &str, value: u32) -> Value {
    json!({"key": key, "value": {"intValue": value.to_string()}})
}

fn serde_name<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RequestClass;
    use serde_json::json;

    fn trace(id: &str, target: &str, verdict: Verdict) -> TraceRecord {
        TraceRecord {
            id: id.into(),
            ts_ms: 1_700_000_000_123,
            session: Some("PROMPT-SENTINEL-session".into()),
            class: RequestClass::Subagent,
            agent_type: Some("PROMPT-SENTINEL-agent".into()),
            origin: Some("local_explore".into()),
            target: target.into(),
            rule: Some("subagent-local".into()),
            reason: "PROMPT-SENTINEL reason".into(),
            tokens_in: 1200,
            tokens_out: 340,
            ttft_ms: Some(80),
            duration_ms: 1500,
            verdict,
            detail: Some("PROMPT-SENTINEL detail".into()),
            escalated_to: None,
            cost_avoided_usd: 0.01,
            guard: Some("PROMPT-SENTINEL guard".into()),
            signals: Default::default(),
        }
    }

    fn attrs(span: &Value) -> HashMap<String, Value> {
        span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["key"].as_str().unwrap().to_owned(), a["value"].clone()))
            .collect()
    }

    #[test]
    fn a_trace_becomes_one_genai_span() {
        let mut kinds = HashMap::new();
        kinds.insert("qwen".to_owned(), BackendKind::Vllm);
        let out = spans_with_kinds(
            "turbid-test",
            &[trace("tr-1", "local:qwen", Verdict::Ok)],
            &kinds,
        );
        let rs = &out["resourceSpans"][0];
        assert_eq!(
            rs["resource"]["attributes"],
            json!([{"key": "service.name", "value": {"stringValue": "turbid-test"}}])
        );
        assert_eq!(rs["scopeSpans"][0]["scope"]["name"], "turbid");
        let span = &rs["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "chat qwen");
        assert_eq!(span["kind"], 3);
        let trace_id = span["traceId"].as_str().unwrap();
        let span_id = span["spanId"].as_str().unwrap();
        assert_eq!(trace_id.len(), 32);
        assert_eq!(span_id.len(), 16);
        assert!(
            trace_id
                .chars()
                .chain(span_id.chars())
                .all(|c| c.is_ascii_hexdigit())
        );
        assert_eq!(span["startTimeUnixNano"], "1700000000123000000");
        assert_eq!(span["endTimeUnixNano"], "1700000001623000000");
        assert_eq!(span["status"], json!({"code": 1}));
        let a = attrs(span);
        assert_eq!(a["gen_ai.operation.name"], json!({"stringValue": "chat"}));
        assert_eq!(a["gen_ai.system"], json!({"stringValue": "vllm"}));
        assert_eq!(a["gen_ai.request.model"], json!({"stringValue": "qwen"}));
        assert_eq!(a["gen_ai.usage.input_tokens"], json!({"intValue": "1200"}));
        assert_eq!(a["gen_ai.usage.output_tokens"], json!({"intValue": "340"}));
        assert_eq!(a["turbid.class"], json!({"stringValue": "subagent"}));
        assert_eq!(a["turbid.target"], json!({"stringValue": "local:qwen"}));
        assert_eq!(a["turbid.rule"], json!({"stringValue": "subagent-local"}));
        assert_eq!(a["turbid.verdict"], json!({"stringValue": "ok"}));
        assert_eq!(a["turbid.origin"], json!({"stringValue": "local_explore"}));
        assert!(!a.contains_key("turbid.escalated_to"));
    }

    #[test]
    fn ids_are_stable_per_trace_and_distinct_across_traces() {
        let a = spans("t", &[trace("tr-1", "local:qwen", Verdict::Ok)]);
        let b = spans(
            "t",
            &[
                trace("tr-1", "local:qwen", Verdict::Ok),
                trace("tr-2", "local:qwen", Verdict::Ok),
            ],
        );
        let sa = &a["resourceSpans"][0]["scopeSpans"][0]["spans"];
        let sb = &b["resourceSpans"][0]["scopeSpans"][0]["spans"];
        assert_eq!(sa[0]["traceId"], sb[0]["traceId"]);
        assert_eq!(sa[0]["spanId"], sb[0]["spanId"]);
        assert_ne!(sb[0]["traceId"], sb[1]["traceId"]);
    }

    #[test]
    fn claude_targets_are_anthropic_and_failures_are_errors() {
        let mut escalated = trace("tr-3", "local:qwen", Verdict::Escalated);
        escalated.escalated_to = Some("claude:sonnet".into());
        let out = spans(
            "t",
            &[
                trace("tr-1", "claude:sonnet", Verdict::Ok),
                trace("tr-2", "local:qwen", Verdict::Failed),
                escalated,
            ],
        );
        let s = &out["resourceSpans"][0]["scopeSpans"][0]["spans"];
        assert_eq!(
            attrs(&s[0])["gen_ai.system"],
            json!({"stringValue": "anthropic"})
        );
        assert_eq!(
            attrs(&s[0])["gen_ai.request.model"],
            json!({"stringValue": "sonnet"})
        );
        assert_eq!(
            attrs(&s[1])["gen_ai.system"],
            json!({"stringValue": "local"})
        );
        assert_eq!(s[1]["status"], json!({"code": 2}));
        assert_eq!(
            attrs(&s[2])["turbid.escalated_to"],
            json!({"stringValue": "claude:sonnet"})
        );
        assert_eq!(
            attrs(&s[2])["turbid.verdict"],
            json!({"stringValue": "escalated"})
        );
    }

    #[test]
    fn spans_carry_only_allowlisted_keys_and_no_sentinel_text() {
        let mut t = trace("tr-1", "local:qwen", Verdict::Escalated);
        t.escalated_to = Some("claude:sonnet".into());
        let out = spans("t", &[t]);
        let span = &out["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        let a = attrs(span);
        assert_eq!(a.len(), ATTRIBUTE_KEYS.len());
        for key in a.keys() {
            assert!(
                ATTRIBUTE_KEYS.contains(&key.as_str()),
                "{key} is not allowlisted"
            );
        }
        assert!(!out.to_string().contains("PROMPT-SENTINEL"), "{out}");
    }

    #[test]
    fn no_traces_is_an_empty_span_list() {
        let out = spans("t", &[]);
        assert_eq!(out["resourceSpans"][0]["scopeSpans"][0]["spans"], json!([]));
    }
}
