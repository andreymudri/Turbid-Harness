//! Control protocol between the daemon and its clients (CLI, TUI, MCP server, status line).
//!
//! Transport: a Unix socket at `Paths::control_socket()`, newline-delimited JSON. A client
//! sends [`RpcRequest`] lines and reads [`ServerMessage`] lines; responses carry the request
//! `id`, events (after `subscribe`) carry none. Methods and their param/result types are
//! listed in [`Method`].

use crate::config::{AuthMode, Features, Mode};
use crate::probe::Scorecard;
use crate::tuner::Proposal;
use crate::types::{Priority, RequestClass, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub method: Method,
}

/// Every method, tagged by name, with its params. The result type is in each doc line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Method {
    /// -> [`Hello`]
    Hello { client: String, protocol: u32 },
    /// -> [`StatusReport`]
    Status,
    /// -> [`InferResponse`]
    Infer(InferRequest),
    /// -> `Vec<TraceRecord>`, newest first
    RecentTraces { limit: u32 },
    /// -> `()`; sets a live-layer key such as `features.vault` or `mode`
    SetLive { key: String, value: Value },
    /// -> `()`; then the connection receives [`Event`]s until it closes
    Subscribe,
    /// -> `()`; asks the daemon to exit after in-flight requests finish
    Shutdown,
    /// -> `()`; pins `session` (or, when `None`, every session) to `target`; a `None`
    /// target goes back to automatic routing
    Pin {
        #[serde(default)]
        session: Option<String>,
        #[serde(default)]
        target: Option<Target>,
    },
    /// -> [`WhyReport`] for `trace_id`, or for the latest trace when `None`
    Why {
        #[serde(default)]
        trace_id: Option<String>,
    },
    /// -> [`Scorecard`]; runs the admission suite against `target` and stores the result
    Probe { target: Target },
    /// -> `Vec<Scorecard>`, the latest of each target
    Scorecards,
    /// -> `Vec<Proposal>`, newest first
    Proposals,
    /// -> [`Proposal`] in its new state; approving writes its `new_toml` to its file
    DecideProposal { id: String, approve: bool },
    /// -> `Vec<Proposal>`, the proposals this run created
    Tune,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(RpcResponse),
    Event(EventEnvelope),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: RpcErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    BadRequest,
    UnknownBackend,
    BackendUnavailable,
    /// The GPU scheduler paused local work (ADR-018).
    Paused,
    /// Privacy routing refused to send content off the machine (ADR-019).
    PrivacyBlocked,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Trace(TraceRecord),
    Backend(BackendStatus),
    GpuPaused { reason: String },
    GpuResumed,
    Incident(IncidentSummary),
    ConfigChanged,
    ProbeFinished(Scorecard),
    ProposalCreated(Proposal),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub daemon_version: String,
    pub protocol: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusReport {
    pub daemon_version: String,
    pub uptime_s: u64,
    pub mode: Mode,
    pub auth: AuthMode,
    pub features: Features,
    pub backends: Vec<BackendStatus>,
    pub gpu_paused: Option<String>,
    pub repo_file: Option<String>,
    /// The proxy's listen address while it runs.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Live pins: `(session, target)`, a `None` session pinning every session.
    #[serde(default)]
    pub pins: Vec<(Option<String>, Target)>,
}

/// Why a request went where it did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhyReport {
    pub trace: TraceRecord,
    /// One human sentence per line.
    pub explanation: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendStatus {
    pub name: String,
    pub kind: crate::config::BackendKind,
    pub healthy: bool,
    pub enabled: bool,
    pub model: Option<String>,
    pub context: Option<u32>,
    pub slots: u32,
    pub busy: u32,
    pub queued: u32,
    pub detail: Option<String>,
}

/// A non-streaming Anthropic Messages request for a named local backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferRequest {
    pub backend: String,
    pub priority: Priority,
    pub class: RequestClass,
    #[serde(default)]
    pub session: Option<String>,
    /// Which tool or agent asked, e.g. `local_explore`; recorded in the trace.
    #[serde(default)]
    pub origin: Option<String>,
    /// Root of the repo the request comes from. The daemon resolves the config (and so the
    /// meaning of `backend`) for this directory; `None` uses the daemon's own config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_dir: Option<String>,
    /// Anthropic Messages API body (`model` may be omitted; the backend's model is used).
    pub body: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferResponse {
    /// Anthropic Messages API response body.
    pub body: Value,
    pub trace_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ok,
    Repaired,
    Failed,
    Escalated,
    Paused,
}

/// One row of the trace store (ADR-009). Metadata only, never prompt text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub id: String,
    /// Unix milliseconds.
    pub ts_ms: i64,
    pub session: Option<String>,
    pub class: RequestClass,
    pub agent_type: Option<String>,
    pub origin: Option<String>,
    /// Target as written in config, e.g. `local:qwen8b`.
    pub target: String,
    pub rule: Option<String>,
    pub reason: String,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub ttft_ms: Option<u32>,
    pub duration_ms: u32,
    pub verdict: Verdict,
    pub detail: Option<String>,
    pub escalated_to: Option<String>,
    /// What this request would have cost on Claude, in USD.
    pub cost_avoided_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentSummary {
    pub id: String,
    pub title: String,
    pub count: u32,
}

/// What MCP tools and agents need from the daemon. Implemented over the socket by
/// `client::ControlClient`, and by in-memory fakes in tests.
#[async_trait::async_trait]
pub trait Inference: Send + Sync {
    async fn infer(&self, req: InferRequest) -> anyhow::Result<InferResponse>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Scorecard;
    use crate::tuner::{Proposal, ProposalState, ProposalTarget};
    use crate::types::Target;

    #[test]
    fn method_wire_shape_is_stable() {
        let req = RpcRequest {
            id: 7,
            method: Method::RecentTraces { limit: 5 },
        };
        let s = serde_json::to_string(&req).unwrap();
        assert_eq!(
            s,
            r#"{"id":7,"method":{"method":"recent_traces","params":{"limit":5}}}"#
        );
        let back: RpcRequest = serde_json::from_str(&s).unwrap();
        assert_eq!(back, req);
    }

    fn wire(method: Method) -> String {
        let s = serde_json::to_string(&RpcRequest {
            id: 1,
            method: method.clone(),
        })
        .unwrap();
        let back: RpcRequest = serde_json::from_str(&s).unwrap();
        assert_eq!(back.method, method);
        s
    }

    #[test]
    fn m2_methods_wire_shape_is_stable() {
        let t: Target = "local:qwen8b".parse().unwrap();
        let cases = [
            (
                Method::Pin {
                    session: Some("s1".into()),
                    target: Some(t.clone()),
                },
                r#"{"id":1,"method":{"method":"pin","params":{"session":"s1","target":"local:qwen8b"}}}"#,
            ),
            (
                Method::Pin {
                    session: None,
                    target: None,
                },
                r#"{"id":1,"method":{"method":"pin","params":{"session":null,"target":null}}}"#,
            ),
            (
                Method::Why {
                    trace_id: Some("t1".into()),
                },
                r#"{"id":1,"method":{"method":"why","params":{"trace_id":"t1"}}}"#,
            ),
            (
                Method::Probe { target: t.clone() },
                r#"{"id":1,"method":{"method":"probe","params":{"target":"local:qwen8b"}}}"#,
            ),
            (
                Method::Scorecards,
                r#"{"id":1,"method":{"method":"scorecards"}}"#,
            ),
            (
                Method::Proposals,
                r#"{"id":1,"method":{"method":"proposals"}}"#,
            ),
            (
                Method::DecideProposal {
                    id: "p-1".into(),
                    approve: true,
                },
                r#"{"id":1,"method":{"method":"decide_proposal","params":{"id":"p-1","approve":true}}}"#,
            ),
            (Method::Tune, r#"{"id":1,"method":{"method":"tune"}}"#),
        ];
        for (method, expect) in cases {
            assert_eq!(wire(method), expect);
        }
    }

    #[test]
    fn optional_params_may_be_omitted() {
        let req: RpcRequest =
            serde_json::from_str(r#"{"id":2,"method":{"method":"pin","params":{}}}"#).unwrap();
        assert_eq!(
            req.method,
            Method::Pin {
                session: None,
                target: None
            }
        );
        let req: RpcRequest =
            serde_json::from_str(r#"{"id":2,"method":{"method":"why","params":{}}}"#).unwrap();
        assert_eq!(req.method, Method::Why { trace_id: None });
    }

    fn scorecard() -> Scorecard {
        Scorecard {
            target: "local:qwen8b".parse().unwrap(),
            model: None,
            ts_ms: 5,
            results: vec![],
            passed_classes: vec![RequestClass::Auxiliary],
        }
    }

    #[test]
    fn m2_events_wire_shape_is_stable() {
        let e = Event::ProbeFinished(scorecard());
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(
            s,
            r#"{"kind":"probe_finished","target":"local:qwen8b","model":null,"ts_ms":5,"results":[],"passed_classes":["auxiliary"]}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);

        let p = Proposal {
            id: "p-1".into(),
            created_ms: 1,
            title: "t".into(),
            rationale: "r".into(),
            evidence: vec![],
            target_file: ProposalTarget::Repo,
            diff: String::new(),
            new_toml: String::new(),
            base_hash: String::new(),
            state: ProposalState::Open,
        };
        let e = Event::ProposalCreated(p);
        let s = serde_json::to_string(&e).unwrap();
        assert!(
            s.starts_with(r#"{"kind":"proposal_created","id":"p-1""#),
            "{s}"
        );
        assert!(s.contains(r#""target_file":"repo""#), "{s}");
        assert!(s.contains(r#""state":"open""#), "{s}");
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
    }

    #[test]
    fn status_report_reads_m1_lines_and_carries_proxy_and_pins() {
        let m1 = r#"{"daemon_version":"0.1.0","uptime_s":1,"mode":"auto","auth":"subscription","features":{},"backends":[],"gpu_paused":null,"repo_file":null}"#;
        let r: StatusReport = serde_json::from_str(m1).unwrap();
        assert_eq!(r.proxy, None);
        assert!(r.pins.is_empty());

        let mut r = r;
        r.proxy = Some("127.0.0.1:4791".into());
        r.pins = vec![
            (None, "claude:opus".parse().unwrap()),
            (Some("s1".into()), "local:qwen8b".parse().unwrap()),
        ];
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains(r#""proxy":"127.0.0.1:4791""#), "{s}");
        assert!(
            s.contains(r#""pins":[[null,"claude:opus"],["s1","local:qwen8b"]]"#),
            "{s}"
        );
        assert_eq!(serde_json::from_str::<StatusReport>(&s).unwrap(), r);
    }

    #[test]
    fn why_report_round_trips() {
        let trace: TraceRecord = serde_json::from_value(serde_json::json!({
            "id": "t1", "ts_ms": 1, "session": null, "class": "auxiliary", "agent_type": null,
            "origin": null, "target": "local:qwen8b", "rule": "routes[0]", "reason": "r",
            "tokens_in": 1, "tokens_out": 1, "ttft_ms": 3, "duration_ms": 4, "verdict": "ok",
            "detail": null, "escalated_to": null, "cost_avoided_usd": 0.0
        }))
        .unwrap();
        let w = WhyReport {
            trace,
            explanation: vec!["routes[0] matched class auxiliary".into()],
        };
        let s = serde_json::to_string(&w).unwrap();
        assert_eq!(serde_json::from_str::<WhyReport>(&s).unwrap(), w);
    }

    #[test]
    fn infer_repo_dir_is_optional_on_the_wire() {
        let old = r#"{"backend":"b","priority":"interactive","class":"mcp","body":{}}"#;
        let req: InferRequest = serde_json::from_str(old).unwrap();
        assert_eq!(req.repo_dir, None);
        assert!(!serde_json::to_string(&req).unwrap().contains("repo_dir"));
        let new =
            r#"{"backend":"b","priority":"interactive","class":"mcp","repo_dir":"/r","body":{}}"#;
        let req: InferRequest = serde_json::from_str(new).unwrap();
        assert_eq!(req.repo_dir.as_deref(), Some("/r"));
    }
}
