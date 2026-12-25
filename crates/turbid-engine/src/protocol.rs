//! Claude Code's stream-json protocol, as Turbid reads and writes it.
//!
//! Every line is parsed in two steps: first into a [`Value`], then by its `type` (and `subtype`)
//! into a typed variant. A line whose type Turbid does not know becomes [`Inbound::Unknown`] with
//! the whole value kept, and fields Turbid does not read are ignored, so a newer Claude Code that
//! adds events or fields never breaks a parse. Only a line that is not JSON at all is an error.
//!
//! The shapes were recorded from claude 2.1.346 (see `tests/fixtures/`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// One line Claude Code wrote on stdout.
#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    /// `type: "system"`; `init` and `status` are the subtypes the chat reads most.
    System(SystemMsg),
    /// A complete assistant message (one per content block when partial messages are on).
    Assistant(AssistantMsg),
    /// A user message: the echo of what the host sent (`is_replay`) or a tool result.
    User(UserMsg),
    /// A raw Messages API stream event (`--include-partial-messages`).
    StreamEvent(StreamEventMsg),
    /// The end of a turn.
    Result(ResultMsg),
    /// Claude Code asks the host something, such as permission for a tool.
    ControlRequest(ControlRequestIn),
    /// Claude Code answers a control request the host sent.
    ControlResponse(ControlResponseIn),
    /// Any other line, kept whole so the chat can show it as unsupported.
    Unknown(Value),
}

#[derive(Debug, thiserror::Error)]
#[error("line is not JSON: {0}")]
pub struct ParseError(#[from] serde_json::Error);

impl Inbound {
    /// Parse one stdout line. Fails only when the line is not a JSON value.
    pub fn parse(line: &str) -> Result<Self, ParseError> {
        let value: Value = serde_json::from_str(line)?;
        Ok(Self::from_value(value))
    }

    /// Classify an already parsed value. Never fails: anything unexpected is `Unknown`.
    pub fn from_value(value: Value) -> Self {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let typed = match kind {
            "system" => typed(&value).map(Self::System),
            "assistant" => typed(&value).map(Self::Assistant),
            "user" => typed(&value).map(Self::User),
            "stream_event" => typed(&value).map(Self::StreamEvent),
            "result" => typed(&value).map(Self::Result),
            "control_request" => typed(&value).map(Self::ControlRequest),
            "control_response" => typed(&value).map(Self::ControlResponse),
            _ => None,
        };
        typed.unwrap_or(Self::Unknown(value))
    }

    /// The session id the line carries, if any.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::System(m) => m.session_id.as_deref(),
            Self::Assistant(m) => m.session_id.as_deref(),
            Self::User(m) => m.session_id.as_deref(),
            Self::StreamEvent(m) => m.session_id.as_deref(),
            Self::Result(m) => m.session_id.as_deref(),
            _ => None,
        }
    }
}

fn typed<T: serde::de::DeserializeOwned>(value: &Value) -> Option<T> {
    T::deserialize(value).ok()
}

/// `type: "system"`. The fields of each subtype stay in `rest`; [`SystemMsg::init`] reads the
/// `init` ones.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SystemMsg {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// What `system/init` says about the session.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct SystemInit {
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, rename = "permissionMode")]
    pub permission_mode: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub slash_commands: Vec<String>,
}

impl SystemMsg {
    pub fn init(&self) -> Option<SystemInit> {
        (self.subtype == "init")
            .then(|| SystemInit::deserialize(Value::Object(self.rest.clone())).ok())
            .flatten()
    }

    /// `system/status`: `requesting`, `compacting`, … or `None` when it cleared.
    pub fn status(&self) -> Option<Option<String>> {
        (self.subtype == "status").then(|| {
            self.rest
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    }

    /// The permission mode a `system/status` reports when it changed.
    pub fn mode(&self) -> Option<&str> {
        (self.subtype == "status")
            .then(|| self.rest.get("permissionMode").and_then(Value::as_str))
            .flatten()
    }

    /// A human-readable message some subtypes carry (`permission_denied`, `informational`).
    pub fn message(&self) -> Option<&str> {
        self.rest.get("message").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AssistantMsg {
    pub message: ApiMessage,
    #[serde(default)]
    pub parent_tool_use_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
}

/// A Messages API message as Claude Code passes it on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ApiMessage {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "blocks")]
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

/// One content block. `Other` keeps blocks Turbid does not draw specially (server tool use,
/// redacted thinking, documents, …).
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(String),
    Thinking(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Value,
        is_error: bool,
    },
    Image(Value),
    Other(Value),
}

impl ContentBlock {
    pub fn from_value(v: Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        match v.get("type").and_then(Value::as_str) {
            Some("text") => s("text").map_or(Self::Other(v.clone()), Self::Text),
            Some("thinking") => s("thinking").map_or(Self::Other(v.clone()), Self::Thinking),
            Some("tool_use") => match (s("id"), s("name")) {
                (Some(id), Some(name)) => Self::ToolUse {
                    id,
                    name,
                    input: v.get("input").cloned().unwrap_or(Value::Null),
                },
                _ => Self::Other(v),
            },
            Some("tool_result") => match s("tool_use_id") {
                Some(tool_use_id) => Self::ToolResult {
                    tool_use_id,
                    content: v.get("content").cloned().unwrap_or(Value::Null),
                    is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                },
                None => Self::Other(v),
            },
            Some("image") => Self::Image(v.get("source").cloned().unwrap_or(Value::Null)),
            _ => Self::Other(v),
        }
    }
}

/// `content` is either a string (one text block) or an array of blocks.
fn blocks<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ContentBlock>, D::Error> {
    Ok(content_blocks(Value::deserialize(d)?))
}

/// The blocks of a `content` value: a string is one text block.
pub fn content_blocks(v: Value) -> Vec<ContentBlock> {
    match v {
        Value::String(s) => vec![ContentBlock::Text(s)],
        Value::Array(items) => items.into_iter().map(ContentBlock::from_value).collect(),
        Value::Null => Vec::new(),
        other => vec![ContentBlock::Other(other)],
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UserMsg {
    pub message: UserContent,
    #[serde(default)]
    pub parent_tool_use_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    /// Set on the echo of a message the host sent (`--replay-user-messages`).
    #[serde(default, rename = "isReplay")]
    pub is_replay: bool,
    /// Structured tool output (`type: "create"`, `structuredPatch`, …) next to a tool result.
    #[serde(default)]
    pub tool_use_result: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UserContent {
    #[serde(default, deserialize_with = "blocks")]
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct StreamEventMsg {
    #[serde(deserialize_with = "stream_event")]
    pub event: StreamEvent,
    #[serde(default)]
    pub parent_tool_use_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// The Messages API streaming events Turbid draws.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    MessageStart {
        id: Option<String>,
    },
    BlockStart {
        index: u64,
        block: ContentBlock,
    },
    TextDelta {
        index: u64,
        text: String,
    },
    ThinkingDelta {
        index: u64,
        text: String,
    },
    InputJsonDelta {
        index: u64,
        partial_json: String,
    },
    BlockStop {
        index: u64,
    },
    MessageDelta {
        stop_reason: Option<String>,
        usage: Option<Usage>,
    },
    MessageStop,
    Other(Value),
}

fn stream_event<'de, D: serde::Deserializer<'de>>(d: D) -> Result<StreamEvent, D::Error> {
    Ok(StreamEvent::from_value(Value::deserialize(d)?))
}

impl StreamEvent {
    pub fn from_value(v: Value) -> Self {
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        let delta = v.get("delta");
        let dstr = |k: &str| {
            delta
                .and_then(|d| d.get(k))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        match v.get("type").and_then(Value::as_str) {
            Some("message_start") => Self::MessageStart {
                id: v
                    .pointer("/message/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
            Some("content_block_start") => Self::BlockStart {
                index,
                block: ContentBlock::from_value(
                    v.get("content_block").cloned().unwrap_or(Value::Null),
                ),
            },
            Some("content_block_delta") => {
                match delta.and_then(|d| d.get("type")).and_then(Value::as_str) {
                    Some("text_delta") => dstr("text").map_or(Self::Other(v.clone()), |text| {
                        Self::TextDelta { index, text }
                    }),
                    Some("thinking_delta") => {
                        dstr("thinking").map_or(Self::Other(v.clone()), |text| {
                            Self::ThinkingDelta { index, text }
                        })
                    }
                    Some("input_json_delta") => {
                        dstr("partial_json").map_or(Self::Other(v.clone()), |partial_json| {
                            Self::InputJsonDelta {
                                index,
                                partial_json,
                            }
                        })
                    }
                    _ => Self::Other(v),
                }
            }
            Some("content_block_stop") => Self::BlockStop { index },
            Some("message_delta") => Self::MessageDelta {
                stop_reason: dstr("stop_reason"),
                usage: v.get("usage").and_then(|u| Usage::deserialize(u).ok()),
            },
            Some("message_stop") => Self::MessageStop,
            _ => Self::Other(v),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ResultMsg {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub total_cost_usd: Option<f64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub num_turns: Option<u64>,
    #[serde(default)]
    pub usage: Option<Usage>,
    #[serde(default)]
    pub terminal_reason: Option<String>,
    /// Per model: what Claude Code knows about it, such as its context window.
    #[serde(default, rename = "modelUsage")]
    pub model_usage: std::collections::BTreeMap<String, ModelUsage>,
}

/// One entry of a result's `modelUsage`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ModelUsage {
    #[serde(default, rename = "contextWindow")]
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ControlRequestIn {
    pub request_id: String,
    #[serde(deserialize_with = "control_in")]
    pub request: ControlIn,
}

/// What Claude Code asks the host.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlIn {
    CanUseTool(CanUseTool),
    Other { subtype: String, raw: Value },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CanUseTool {
    pub tool_name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub description: Option<String>,
    /// Permission rules Claude Code proposes for "allow and remember"; sent back verbatim as
    /// `updatedPermissions`.
    #[serde(default)]
    pub permission_suggestions: Vec<Value>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// Set when the tool runs inside a subagent.
    #[serde(default)]
    pub agent_id: Option<String>,
}

fn control_in<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ControlIn, D::Error> {
    let v = Value::deserialize(d)?;
    let subtype = v
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if subtype == "can_use_tool"
        && let Ok(c) = CanUseTool::deserialize(&v)
    {
        return Ok(ControlIn::CanUseTool(c));
    }
    Ok(ControlIn::Other { subtype, raw: v })
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ControlResponseIn {
    pub response: ControlResponseBody,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ControlResponseBody {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub request_id: String,
    #[serde(default)]
    pub response: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

impl ControlResponseBody {
    pub fn result(&self) -> Result<Value, String> {
        if self.subtype == "success" {
            Ok(self.response.clone().unwrap_or(Value::Null))
        } else {
            Err(self
                .error
                .clone()
                .unwrap_or_else(|| format!("control request failed ({})", self.subtype)))
        }
    }
}

/// What the `initialize` control request returns.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct InitInfo {
    #[serde(default)]
    pub commands: Vec<CommandInfo>,
    #[serde(default)]
    pub agents: Vec<AgentInfo>,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub current_permission_mode: Option<String>,
    #[serde(default)]
    pub claude_code_version: Option<String>,
    #[serde(default)]
    pub output_style: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub argument_hint: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub builtin: bool,
    /// ` (user)`, ` (plugin-name)`: where a skill or command comes from.
    #[serde(default)]
    pub description_ending: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub value: String,
    #[serde(default)]
    pub resolved_model: Option<String>,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub supported_effort_levels: Vec<String>,
}

/// Permission modes Claude Code accepts in `set_permission_mode`, in Shift+Tab order.
pub const PERMISSION_MODES: [&str; 5] = [
    "default",
    "acceptEdits",
    "plan",
    "auto",
    "bypassPermissions",
];

/// Control requests the host sends.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum ControlOut {
    Initialize,
    Interrupt,
    SetPermissionMode {
        mode: String,
    },
    SetModel {
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    RewindFiles {
        user_message_id: String,
    },
    /// Take back a user message Claude Code has not started on; answered with
    /// `{"cancelled": bool}`. Host code uses `EngineHandle::withdraw`, which also keeps the
    /// journal right.
    CancelAsyncMessage {
        message_uuid: String,
    },
    /// What fills the context, the data of Claude Code's `/context`. `detail`: `summary`
    /// answers from the last response's usage without extra token-count calls.
    GetContextUsage {
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// The host's answer to a `can_use_tool` request.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionAnswer {
    /// Allow this once, optionally with edited input; `remember` carries the suggestions to
    /// apply (the "allow and remember" choice).
    Allow {
        updated_input: Value,
        remember: Vec<Value>,
    },
    /// Deny with a message Claude sees; `interrupt` also stops the turn.
    Deny { message: String, interrupt: bool },
}

/// Builders for the lines the host writes on Claude Code's stdin.
pub mod out {
    use super::*;

    /// A user message. `uuid` is echoed back by `--replay-user-messages`, which is how the
    /// journal knows Claude Code received it.
    pub fn user(uuid: &str, content: Vec<Value>) -> Value {
        json!({
            "type": "user",
            "uuid": uuid,
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "session_id": "",
        })
    }

    pub fn text(text: &str) -> Value {
        json!({"type": "text", "text": text})
    }

    pub fn image_base64(media_type: &str, data: &str) -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
    }

    pub fn control_request(request_id: &str, request: &ControlOut) -> Value {
        json!({"type": "control_request", "request_id": request_id, "request": request})
    }

    pub fn permission(request_id: &str, answer: &PermissionAnswer) -> Value {
        let response = match answer {
            PermissionAnswer::Allow {
                updated_input,
                remember,
            } => {
                let mut r = json!({"behavior": "allow", "updatedInput": updated_input});
                if !remember.is_empty() {
                    r["updatedPermissions"] = Value::Array(remember.clone());
                }
                r
            }
            PermissionAnswer::Deny { message, interrupt } => {
                json!({"behavior": "deny", "message": message, "interrupt": interrupt})
            }
        };
        json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response},
        })
    }

    /// An error answer to a control request Turbid does not handle, so Claude Code is never
    /// left waiting.
    pub fn control_error(request_id: &str, error: &str) -> Value {
        json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": request_id, "error": error},
        })
    }
}
