//! Plugin protocol (ADR-007): plugins are executables that speak JSON-RPC 2.0 over stdio,
//! one JSON object per line. The daemon calls a hook with an [`RpcCall`] and reads an
//! [`RpcReply`]; the `event` hook is a notification (no `id`, no reply).
//!
//! | method       | params              | result              |
//! | ------------ | ------------------- | ------------------- |
//! | `route`      | [`RouteParams`]     | [`RouteResult`]     |
//! | `request`    | [`RequestParams`]   | [`RequestResult`]   |
//! | `stream_end` | [`StreamEndParams`] | [`StreamEndResult`] |
//! | `event`      | [`EventParams`]     | none                |

use crate::protocol::TraceRecord;
use crate::types::{RequestClass, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const JSONRPC: &str = "2.0";
pub const ROUTE: &str = "route";
pub const REQUEST: &str = "request";
pub const STREAM_END: &str = "stream_end";
pub const EVENT: &str = "event";

/// A JSON-RPC 2.0 request, or a notification when `id` is `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcCall {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcCall {
    pub fn new(id: u64, method: &str, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id: Some(id),
            method: method.to_owned(),
            params,
        }
    }

    pub fn notification(method: &str, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.to_owned(),
            id: None,
            method: method.to_owned(),
            params,
        }
    }
}

/// A JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A JSON-RPC 2.0 response: `result` or `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcReply {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcReply {
    /// The typed result, or a message naming what was wrong with the reply.
    pub fn into_result<T: serde::de::DeserializeOwned>(self) -> Result<T, String> {
        if let Some(e) = self.error {
            return Err(format!("plugin error {}: {}", e.code, e.message));
        }
        let Some(result) = self.result else {
            return Err("plugin reply has neither result nor error".into());
        };
        serde_json::from_value(result)
            .map_err(|e| format!("plugin result does not match the hook: {e}"))
    }
}

/// `route`: called after the router chose its candidates, before the first is tried.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteParams {
    pub class: RequestClass,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    pub candidates: Vec<Target>,
    #[serde(default)]
    pub rule: Option<String>,
}

/// `route` answer: a reordered (or shortened) candidate list, or a veto with its reason.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RouteResult {
    #[serde(default)]
    pub candidates: Option<Vec<Target>>,
    #[serde(default)]
    pub veto: Option<String>,
}

/// `request`: called before a body is sent to a local target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestParams {
    pub class: RequestClass,
    pub body: Value,
}

/// `request` answer: the rewritten body, or `None` to leave it alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestResult {
    #[serde(default)]
    pub body: Option<Value>,
}

/// `stream_end`: called after each local stream with the guard's verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamEndParams {
    pub trace_id: String,
    pub class: RequestClass,
    pub target: Target,
    pub verdict: String,
    #[serde(default)]
    pub guard: Option<String>,
}

/// `stream_end` answer: `escalate` starts a cool-off to Claude for this session and class.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamEndResult {
    #[serde(default)]
    pub escalate: bool,
}

/// `event` notification: every trace, read-only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventParams {
    pub trace: TraceRecord,
}

/// The candidates after a `route` answer. A veto gives an empty list (the reason is in
/// `result.veto`); no `candidates` keeps the original list; a list naming a target that was
/// not a candidate, or naming one twice, is rejected.
pub fn apply_route(candidates: &[Target], result: &RouteResult) -> Result<Vec<Target>, String> {
    if result.veto.is_some() {
        return Ok(Vec::new());
    }
    let Some(chosen) = &result.candidates else {
        return Ok(candidates.to_vec());
    };
    let mut out: Vec<Target> = Vec::with_capacity(chosen.len());
    for target in chosen {
        if !candidates.contains(target) {
            return Err(format!(
                "plugin returned {target}, which was not a candidate"
            ));
        }
        if out.contains(target) {
            return Err(format!("plugin returned {target} twice"));
        }
        out.push(target.clone());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Verdict;
    use serde_json::json;

    fn t(s: &str) -> Target {
        s.parse().unwrap()
    }

    #[test]
    fn calls_and_notifications_have_the_jsonrpc_shape() {
        let call = RpcCall::new(
            3,
            ROUTE,
            serde_json::to_value(RouteParams {
                class: RequestClass::Compaction,
                agent_type: None,
                session: Some("s".into()),
                candidates: vec![t("claude:sonnet"), t("local:qwen")],
                rule: Some("compaction".into()),
            })
            .unwrap(),
        );
        assert_eq!(
            serde_json::to_value(&call).unwrap(),
            json!({"jsonrpc": "2.0", "id": 3, "method": "route", "params": {
                "class": "compaction", "agent_type": null, "session": "s",
                "candidates": ["claude:sonnet", "local:qwen"], "rule": "compaction"}})
        );
        let note = RpcCall::notification(EVENT, json!({"x": 1}));
        let s = serde_json::to_string(&note).unwrap();
        assert_eq!(s, r#"{"jsonrpc":"2.0","method":"event","params":{"x":1}}"#);
        assert_eq!(serde_json::from_str::<RpcCall>(&s).unwrap(), note);
    }

    #[test]
    fn replies_decode_to_typed_results_or_errors() {
        let r: RpcReply = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":1,"result":{"candidates":["local:qwen"]}}"#,
        )
        .unwrap();
        assert_eq!(
            r.into_result::<RouteResult>().unwrap(),
            RouteResult {
                candidates: Some(vec![t("local:qwen")]),
                veto: None
            }
        );

        let r: RpcReply = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"no such hook"}}"#,
        )
        .unwrap();
        assert_eq!(
            r.into_result::<RouteResult>().unwrap_err(),
            "plugin error -32601: no such hook"
        );

        let r: RpcReply =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":3,"result":{"escalate":"yes"}}"#)
                .unwrap();
        assert!(
            r.into_result::<StreamEndResult>()
                .unwrap_err()
                .starts_with("plugin result does not match the hook: ")
        );

        let r: RpcReply = serde_json::from_str(r#"{"jsonrpc":"2.0","id":4}"#).unwrap();
        assert_eq!(
            r.into_result::<StreamEndResult>().unwrap_err(),
            "plugin reply has neither result nor error"
        );

        // Empty results mean "leave it alone".
        let r: RpcReply = serde_json::from_str(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#).unwrap();
        assert_eq!(
            r.into_result::<RequestResult>().unwrap(),
            RequestResult::default()
        );
    }

    #[test]
    fn hook_params_round_trip() {
        let p = StreamEndParams {
            trace_id: "tr1".into(),
            class: RequestClass::Main,
            target: t("local:qwen"),
            verdict: "failed".into(),
            guard: Some("the answer repeats the same text in a loop".into()),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["target"], "local:qwen");
        assert_eq!(serde_json::from_value::<StreamEndParams>(v).unwrap(), p);

        let e = EventParams {
            trace: TraceRecord {
                id: "tr1".into(),
                ts_ms: 1,
                session: None,
                class: RequestClass::Main,
                agent_type: None,
                origin: None,
                target: "local:qwen".into(),
                rule: None,
                reason: "rule".into(),
                tokens_in: 1,
                tokens_out: 2,
                ttft_ms: None,
                duration_ms: 3,
                verdict: Verdict::Ok,
                detail: None,
                escalated_to: None,
                cost_avoided_usd: 0.0,
                guard: None,
                signals: Default::default(),
            },
        };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<EventParams>(&s).unwrap(), e);
    }

    #[test]
    fn apply_route_reorders_vetoes_and_rejects_strangers() {
        let original = vec![t("local:qwen"), t("local:llama"), t("claude:sonnet")];
        assert_eq!(
            apply_route(&original, &RouteResult::default()).unwrap(),
            original
        );
        let reordered = RouteResult {
            candidates: Some(vec![t("claude:sonnet"), t("local:qwen")]),
            veto: None,
        };
        assert_eq!(
            apply_route(&original, &reordered).unwrap(),
            vec![t("claude:sonnet"), t("local:qwen")]
        );
        let veto = RouteResult {
            candidates: Some(vec![t("local:qwen")]),
            veto: Some("office hours".into()),
        };
        assert_eq!(apply_route(&original, &veto).unwrap(), Vec::<Target>::new());
        let stranger = RouteResult {
            candidates: Some(vec![t("local:qwen"), t("claude:opus")]),
            veto: None,
        };
        assert_eq!(
            apply_route(&original, &stranger).unwrap_err(),
            "plugin returned claude:opus, which was not a candidate"
        );
        let twice = RouteResult {
            candidates: Some(vec![t("local:qwen"), t("local:qwen")]),
            veto: None,
        };
        assert_eq!(
            apply_route(&original, &twice).unwrap_err(),
            "plugin returned local:qwen twice"
        );
    }
}
