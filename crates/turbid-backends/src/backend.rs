//! The backend contract (ADR-002). Adapters in `ollama` and `llamacpp`; helpers here are
//! implemented by plan task T4.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub count_tokens: bool,
    pub tool_choice: bool,
    pub cache_control: bool,
    pub thinking: bool,
    pub max_context: Option<u32>,
    pub slots: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub name: String,
    pub size_bytes: Option<u64>,
    pub loaded: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("backend unreachable: {0}")]
    Unreachable(String),
    /// The request exceeded the served context; message reworded for Claude Code.
    #[error("prompt is too long: {tokens} tokens > {limit} maximum")]
    ContextExceeded { tokens: u32, limit: u32 },
    #[error("backend returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("invalid response: {0}")]
    Invalid(String),
}

#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> Capabilities;
    async fn health(&self) -> Result<Health, BackendError>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError>;
    /// Non-streaming Anthropic Messages call. `body["model"]` is filled with the configured
    /// model when absent, and unsupported fields are stripped first.
    async fn messages(&self, body: Value) -> Result<Value, BackendError>;
    /// Load the model and keep it resident for `keep_alive` (None = server default).
    async fn load(&self, keep_alive: Option<Duration>) -> Result<(), BackendError>;
    async fn unload(&self) -> Result<(), BackendError>;
}

/// Remove request fields the backend does not support (`tool_choice`, `cache_control`
/// anywhere in the body, `thinking`), per `caps`. Implemented by plan task T4.
pub fn strip_unsupported(_body: &mut Value, _caps: &Capabilities) {
    todo!("plan task T4")
}

/// Build a backend from config. Implemented by plan task T4.
pub fn from_config(
    _name: &str,
    _cfg: &turbid_core::config::BackendConfig,
) -> anyhow::Result<std::sync::Arc<dyn Backend>> {
    todo!("plan task T4")
}
