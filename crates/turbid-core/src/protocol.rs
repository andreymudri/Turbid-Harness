//! Control protocol between the daemon and its clients (CLI, TUI, MCP server, status line).
//!
//! Transport: a Unix socket at `Paths::control_socket()`, newline-delimited JSON. A client
//! sends [`RpcRequest`] lines and reads [`ServerMessage`] lines; responses carry the request
//! `id`, events (after `subscribe`) carry none. Methods and their param/result types are
//! listed in [`Method`].

use crate::config::{AuthMode, Features, Mode};
use crate::types::{Priority, RequestClass};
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
