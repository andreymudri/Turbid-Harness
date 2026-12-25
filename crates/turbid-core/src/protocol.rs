//! Control protocol between the daemon and its clients (CLI, TUI, MCP server, status line).
//!
//! Transport: a Unix socket at `Paths::control_socket()`, newline-delimited JSON. A client
//! sends [`RpcRequest`] lines and reads [`ServerMessage`] lines; responses carry the request
//! `id`, events (after `subscribe`) carry none. Methods and their param/result types are
//! listed in [`Method`].

use crate::config::{AuthMode, Features, Mode};
use crate::incident::{Incident, IncidentState};
use crate::probe::Scorecard;
use crate::tuner::Proposal;
use crate::types::{Priority, RequestClass, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

/// The most intervals one [`Method::DayTotals`] may ask for.
pub const MAX_DAY_TOTALS: usize = 400;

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
    /// -> `Option<u32>`: the prompt limit `infer` enforces for `backend`, in tokens (the
    /// smaller of its configured `context` and the context its server serves), so a caller
    /// can size its prompt to it; `None` when neither is known or the backend is unknown.
    ContextLimit {
        backend: String,
        #[serde(default)]
        repo_dir: Option<String>,
    },
    /// -> `Vec<TraceRecord>`, newest first
    RecentTraces { limit: u32 },
    /// -> `Vec<crate::trace::Totals>`, one per interval: from each start to the next, the last
    /// to `end_ms`. Starts must increase (at most [`MAX_DAY_TOTALS`]); the client picks the
    /// boundaries, so the daemon needs no time zone.
    DayTotals { starts_ms: Vec<i64>, end_ms: i64 },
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
        /// Allow leaving a live local pin (clearing it or pinning to Claude). Without it the
        /// daemon refuses, since that would send those sessions' history to Claude.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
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
    /// -> `Vec<Incident>`, newest first; only those in `state` when it is set
    Incidents {
        #[serde(default)]
        state: Option<IncidentState>,
    },
    /// -> [`Incident`] in its new state
    SetIncidentState { id: String, state: IncidentState },
    /// -> `String`, the id of the [`ShadowRun`] it started in the background; replays the
    /// newest `n` captured requests of `class` (default `shadow.min_samples`) against `target`
    Shadow {
        target: Target,
        class: RequestClass,
        #[serde(default)]
        n: Option<u32>,
    },
    /// -> `Vec<ShadowRun>`, newest first
    ShadowRuns,
    /// -> [`BrowseReply`]; runs steps in the browser Turbid Navigate is connected to
    Browse(BrowseRequest),
    /// -> `()`; then the connection carries the browser extension's own messages, one JSON
    /// object per line each way, until it closes
    BrowserAttach,
}

/// One `browse` call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowseRequest {
    /// Who asks: each client has its own current tab and gets differences against what it saw.
    pub client: String,
    pub steps: Vec<String>,
    /// The client's last tab when `None`; 0 for a new one.
    #[serde(default)]
    pub tab: Option<i64>,
    /// The files the steps name, each with the real path it was checked to be. A step that
    /// names one not in here is refused.
    #[serde(default)]
    pub files: std::collections::BTreeMap<String, std::path::PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowseReply {
    pub text: String,
    /// The page the client's tab ended on, when the steps looked at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Screenshots: base64 JPEG.
    #[serde(default)]
    pub images: Vec<String>,
}

// `Event::Trace` (a 360-byte `TraceRecord`) outweighs a response; a message lives for one
// line, and boxing it would change every `ServerMessage::Event` constructor.
#[allow(clippy::large_enum_variant)]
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
    GpuPaused {
        reason: String,
    },
    GpuResumed,
    Incident(IncidentSummary),
    ConfigChanged,
    ProbeFinished(Scorecard),
    ProposalCreated(Proposal),
    /// An incident was recorded or recurred. A struct variant: [`Incident`] has its own
    /// `kind` field, which would collide with this enum's `kind` tag.
    IncidentRecorded {
        incident: Incident,
    },
    /// A session's requests of `class` go to `to` for the next cool-off turns.
    Escalated {
        session: Option<String>,
        class: RequestClass,
        from: Target,
        to: Target,
        reason: String,
    },
    ShadowFinished(ShadowRun),
}

/// One shadow replay: captured Claude-served requests of `class` sent to `target` and
/// scored against Claude's answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowRun {
    pub id: String,
    pub target: Target,
    pub class: RequestClass,
    /// Unix milliseconds.
    pub ts_ms: i64,
    pub samples: u32,
    pub agreed: u32,
    /// `agreed / samples`, 0.0 to 1.0.
    pub agreement: f64,
    pub details: Vec<ShadowSample>,
}

/// The verdict on one replayed capture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowSample {
    pub capture_id: String,
    pub agreed: bool,
    /// Why it agreed or not, without prompt or answer text.
    pub reason: String,
}

/// A live cool-off: `session`'s requests of `class` go to `to` for `turns_left` more turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EscalationView {
    pub session: String,
    pub class: RequestClass,
    pub turns_left: u32,
    pub to: Target,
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
    /// Live cool-offs after a guard failure.
    #[serde(default)]
    pub escalations: Vec<EscalationView>,
    /// Incidents in the `open` state.
    #[serde(default)]
    pub open_incidents: u32,
    /// Requests the daemon is serving now (proxied, or a shadow run); MCP calls show as
    /// `busy` and `queued` on their backends instead.
    #[serde(default)]
    pub inflight: u32,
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
    /// For a backend with `ssh`: `via ssh <dest>: up`, `…: starting` or
    /// `…: restarting in Ns: <ssh's last error line>`.
    #[serde(default)]
    pub tunnel: Option<String>,
    /// Not on this machine's GPU (another host or an ssh tunnel): the GPU pause does not
    /// hold it.
    #[serde(default)]
    pub remote: bool,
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
    /// The backend likely cut the prompt to the context it serves: the answer may miss part
    /// of what was sent.
    #[serde(default)]
    pub truncated: bool,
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
    /// The stream guard's verdict detail, such as the failure reason; never prompt text.
    #[serde(default)]
    pub guard: Option<String>,
    /// Signals from the served-context, command-risk, schema-dialect and prefix-cache checks.
    #[serde(default)]
    pub signals: Signals,
}

/// Signals about one request from the jcode-derived checks. Never prompt or answer text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Signals {
    /// Context the local server really serves, when known.
    pub served_context: Option<u32>,
    /// The configured `context` was larger than `served_context`.
    pub served_below_config: bool,
    /// The answer's input tokens suggest the server cut the prompt.
    pub truncation_suspected: bool,
    /// Command-risk result, e.g. `blocked destructive: deletes outside the workspace (h:1a2b3c4d)`.
    pub command_risk: Option<String>,
    /// Schema keywords dropped for the backend, e.g. `["patternProperties", "not"]`.
    pub schema_dropped: Vec<String>,
    /// How much of the prompt a local server could reuse from its prefix cache.
    pub prefix: Option<PrefixReuse>,
}

/// The prefix-cache estimate for one request to a local backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixReuse {
    /// Estimated prompt tokens the server could reuse from its cache.
    pub reused_tokens: u32,
    /// Estimated prompt tokens of the whole request.
    pub total_tokens: u32,
    /// Set when the miss is at least `prefix_cache.min_missed_tokens`.
    pub cause: Option<PrefixMissCause>,
    /// `usage.cache_read_input_tokens` when the backend reported it.
    pub reported_cache_read: Option<u32>,
}

/// Why a local backend had to reprocess more of the prompt than the previous request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixMissCause {
    FirstRequest,
    SystemChanged,
    ToolsChanged,
    HistoryRewritten,
    ModelChanged,
    EvictedByOtherSession,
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

    /// The prompt limit `infer` enforces for `backend`, in tokens (see
    /// [`Method::ContextLimit`]); `None` when unknown.
    async fn context_limit(&self, _backend: &str, _repo_dir: Option<String>) -> Option<u32> {
        None
    }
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
                    force: false,
                },
                r#"{"id":1,"method":{"method":"pin","params":{"session":"s1","target":"local:qwen8b"}}}"#,
            ),
            (
                Method::Pin {
                    session: None,
                    target: None,
                    force: false,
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
                target: None,
                force: false,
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
    fn m3_methods_wire_shape_is_stable() {
        use crate::incident::IncidentState;
        let t: Target = "local:qwen8b".parse().unwrap();
        let cases = [
            (
                Method::Incidents {
                    state: Some(IncidentState::Open),
                },
                r#"{"id":1,"method":{"method":"incidents","params":{"state":"open"}}}"#,
            ),
            (
                Method::Incidents { state: None },
                r#"{"id":1,"method":{"method":"incidents","params":{"state":null}}}"#,
            ),
            (
                Method::SetIncidentState {
                    id: "i-0123abcd".into(),
                    state: IncidentState::Dismissed,
                },
                r#"{"id":1,"method":{"method":"set_incident_state","params":{"id":"i-0123abcd","state":"dismissed"}}}"#,
            ),
            (
                Method::Shadow {
                    target: t.clone(),
                    class: RequestClass::Auxiliary,
                    n: Some(5),
                },
                r#"{"id":1,"method":{"method":"shadow","params":{"target":"local:qwen8b","class":"auxiliary","n":5}}}"#,
            ),
            (
                Method::ShadowRuns,
                r#"{"id":1,"method":{"method":"shadow_runs"}}"#,
            ),
        ];
        for (method, expect) in cases {
            assert_eq!(wire(method), expect);
        }
        let req: RpcRequest =
            serde_json::from_str(r#"{"id":2,"method":{"method":"incidents","params":{}}}"#)
                .unwrap();
        assert_eq!(req.method, Method::Incidents { state: None });
        let req: RpcRequest = serde_json::from_str(
            r#"{"id":2,"method":{"method":"shadow","params":{"target":"local:qwen8b","class":"compaction"}}}"#,
        )
        .unwrap();
        assert_eq!(
            req.method,
            Method::Shadow {
                target: t,
                class: RequestClass::Compaction,
                n: None
            }
        );
    }

    fn shadow_run() -> ShadowRun {
        ShadowRun {
            id: "s-1".into(),
            target: "local:qwen8b".parse().unwrap(),
            class: RequestClass::Auxiliary,
            ts_ms: 9,
            samples: 2,
            agreed: 1,
            agreement: 0.5,
            details: vec![
                ShadowSample {
                    capture_id: "c-1".into(),
                    agreed: true,
                    reason: "same tools".into(),
                },
                ShadowSample {
                    capture_id: "c-2".into(),
                    agreed: false,
                    reason: "empty answer".into(),
                },
            ],
        }
    }

    #[test]
    fn m3_events_wire_shape_is_stable() {
        use crate::incident::{Incident, IncidentKind, IncidentState, Versions};
        let incident = Incident {
            id: "i-0123abcd".into(),
            kind: IncidentKind::GuardFailure,
            signature: "schema_violation:read".into(),
            title: "t".into(),
            first_seen_ms: 1,
            last_seen_ms: 2,
            count: 1,
            versions: Versions::default(),
            fixture: None,
            state: IncidentState::Open,
            trace_id: Some("t1".into()),
        };
        let e = Event::IncidentRecorded {
            incident: incident.clone(),
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(
            s.starts_with(r#"{"kind":"incident_recorded","incident":{"id":"i-0123abcd","kind":"guard_failure""#),
            "{s}"
        );
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);

        let e = Event::Escalated {
            session: Some("s1".into()),
            class: RequestClass::Subagent,
            from: "local:qwen8b".parse().unwrap(),
            to: "claude:sonnet".parse().unwrap(),
            reason: "invalid tool call".into(),
        };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(
            s,
            r#"{"kind":"escalated","session":"s1","class":"subagent","from":"local:qwen8b","to":"claude:sonnet","reason":"invalid tool call"}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);

        let e = Event::ShadowFinished(shadow_run());
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(
            s,
            r#"{"kind":"shadow_finished","id":"s-1","target":"local:qwen8b","class":"auxiliary","ts_ms":9,"samples":2,"agreed":1,"agreement":0.5,"details":[{"capture_id":"c-1","agreed":true,"reason":"same tools"},{"capture_id":"c-2","agreed":false,"reason":"empty answer"}]}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
    }

    #[test]
    fn status_report_reads_m2_lines_and_carries_escalations_and_incidents() {
        let m2 = r#"{"daemon_version":"0.2.0","uptime_s":1,"mode":"auto","auth":"api-key","features":{},"backends":[],"gpu_paused":null,"repo_file":null,"proxy":null,"pins":[]}"#;
        let mut r: StatusReport = serde_json::from_str(m2).unwrap();
        assert!(r.escalations.is_empty());
        assert_eq!(r.open_incidents, 0);

        r.escalations = vec![EscalationView {
            session: "s1".into(),
            class: RequestClass::Subagent,
            turns_left: 2,
            to: "claude:sonnet".parse().unwrap(),
        }];
        r.open_incidents = 3;
        let s = serde_json::to_string(&r).unwrap();
        assert!(
            s.contains(r#""escalations":[{"session":"s1","class":"subagent","turns_left":2,"to":"claude:sonnet"}]"#),
            "{s}"
        );
        assert!(s.contains(r#""open_incidents":3"#), "{s}");
        assert_eq!(serde_json::from_str::<StatusReport>(&s).unwrap(), r);
    }

    #[test]
    fn trace_record_guard_is_optional_on_the_wire() {
        let m2 = serde_json::json!({
            "id": "t1", "ts_ms": 1, "session": null, "class": "auxiliary", "agent_type": null,
            "origin": null, "target": "local:qwen8b", "rule": null, "reason": "r",
            "tokens_in": 1, "tokens_out": 1, "ttft_ms": null, "duration_ms": 4, "verdict": "ok",
            "detail": null, "escalated_to": null, "cost_avoided_usd": 0.0
        });
        let mut t: TraceRecord = serde_json::from_value(m2).unwrap();
        assert_eq!(t.guard, None);
        t.guard = Some("repaired: leaked <tool_call> turned into tool_use".into());
        t.verdict = Verdict::Repaired;
        let s = serde_json::to_string(&t).unwrap();
        assert!(s.contains(r#""guard":"repaired: leaked"#), "{s}");
        assert_eq!(serde_json::from_str::<TraceRecord>(&s).unwrap(), t);
    }

    #[test]
    fn trace_record_signals_are_optional_on_the_wire() {
        let m3 = serde_json::json!({
            "id": "t1", "ts_ms": 1, "session": null, "class": "auxiliary", "agent_type": null,
            "origin": null, "target": "local:qwen8b", "rule": null, "reason": "r",
            "tokens_in": 1, "tokens_out": 1, "ttft_ms": null, "duration_ms": 4, "verdict": "ok",
            "detail": null, "escalated_to": null, "cost_avoided_usd": 0.0, "guard": null
        });
        let mut t: TraceRecord = serde_json::from_value(m3).unwrap();
        assert_eq!(t.signals, Signals::default());

        t.signals = Signals {
            served_context: Some(8192),
            served_below_config: true,
            truncation_suspected: true,
            command_risk: Some(
                "blocked destructive: deletes outside the workspace (h:1a2b3c4d)".into(),
            ),
            schema_dropped: vec!["patternProperties".into(), "not".into()],
            prefix: Some(PrefixReuse {
                reused_tokens: 100,
                total_tokens: 4000,
                cause: Some(PrefixMissCause::EvictedByOtherSession),
                reported_cache_read: None,
            }),
        };
        let s = serde_json::to_string(&t).unwrap();
        assert!(s.contains(r#""cause":"evicted_by_other_session""#), "{s}");
        assert!(s.contains(r#""served_context":8192"#), "{s}");
        assert_eq!(serde_json::from_str::<TraceRecord>(&s).unwrap(), t);

        // A partial `signals` object keeps the other defaults.
        let partial: Signals = serde_json::from_str(r#"{"truncation_suspected":true}"#).unwrap();
        assert!(partial.truncation_suspected);
        assert_eq!(partial.served_context, None);
        assert!(partial.schema_dropped.is_empty());
    }

    #[test]
    fn shadow_run_round_trips() {
        let run = shadow_run();
        let s = serde_json::to_string(&run).unwrap();
        assert_eq!(serde_json::from_str::<ShadowRun>(&s).unwrap(), run);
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
