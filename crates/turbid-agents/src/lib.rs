//! Local agents with read-only tools, sandboxed to the repo (ADR-016). Plan task T7.

use std::path::PathBuf;
use turbid_core::protocol::Inference;

#[derive(Debug, Clone, PartialEq)]
pub struct AgentSpec {
    /// e.g. `explore`; recorded as `origin = "local_<name>"` in traces.
    pub name: String,
    /// Backend name from config.
    pub backend: String,
    pub system: String,
    /// Subset of `read`, `grep`, `glob`, `list`.
    pub tools: Vec<String>,
    pub max_steps: u32,
    /// Sandbox root; no tool may read outside it.
    pub root: PathBuf,
    /// Stop after this many malformed or failing tool calls in a row.
    pub max_bad_tool_calls: u32,
    pub session: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Done,
    StepBudget,
    BadToolCalls,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentOutcome {
    pub text: String,
    pub steps: u32,
    pub tool_calls: u32,
    pub trace_ids: Vec<String>,
    pub stopped: StopReason,
}

/// A tool the agent can call that lives outside this crate, e.g. `vault_search` (T9 wraps
/// the vault client in one).
#[async_trait::async_trait]
pub trait ExternalTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema of the tool input, as sent in the Anthropic `tools` array.
    fn input_schema(&self) -> serde_json::Value;
    async fn call(&self, input: serde_json::Value) -> anyhow::Result<String>;
}

/// Built-in agents: `explore` and `review`. Returns (system prompt, default tools).
pub fn builtin(_name: &str) -> Option<(&'static str, Vec<String>)> {
    todo!("plan task T7")
}

/// Run the tool loop until the model answers without tool calls or a budget runs out.
pub async fn run(
    _inference: &dyn Inference,
    _spec: &AgentSpec,
    _task: &str,
    _external: &[std::sync::Arc<dyn ExternalTool>],
) -> anyhow::Result<AgentOutcome> {
    todo!("plan task T7")
}
