//! Local agents with read-only tools, sandboxed to the repo (ADR-016). Plan task T7.

pub mod prompts;
pub mod repair;
pub mod tools;

pub use tools::{PrivacyGuard, is_secret};

use serde_json::{Value, json};
use std::path::PathBuf;
use turbid_core::protocol::{InferRequest, Inference};
use turbid_core::types::{Priority, RequestClass};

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
    /// When set (only while `features.privacy_routing` is on), `read` and `grep` results
    /// from `local_only` files record fingerprints in its store (ADR-019).
    pub privacy: Option<std::sync::Arc<PrivacyGuard>>,
    /// Where the backend runs when it is off this machine (`BackendConfig::leaves_machine`):
    /// the tools then leave local-only files out.
    pub remote_backend: Option<String>,
    /// The backend's context in tokens, when known: older tool results are elided to keep
    /// each request inside it.
    pub context: Option<u32>,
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
    /// Tool calls recovered from the model's text (see [`repair`]) and executed.
    pub repaired: u32,
    /// Local-only files (repo-relative) the agent's tools returned content from; empty
    /// without a privacy guard.
    pub local_only: Vec<String>,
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
pub fn builtin(name: &str) -> Option<(&'static str, Vec<String>)> {
    let system = match name {
        "explore" => prompts::EXPLORE,
        "review" => prompts::REVIEW,
        _ => return None,
    };
    let tools = tools::BUILTIN_TOOLS
        .iter()
        .map(|t| (*t).to_owned())
        .collect();
    Some((system, tools))
}

/// Most tokens the model may produce per step.
const MAX_TOKENS: u32 = 4096;
/// Low temperature: agents need reliable tool calls more than varied prose.
const TEMPERATURE: f64 = 0.2;
/// Sent once when the model answers before using any tool.
const NUDGE: &str = "You have not looked at the repository yet. Use the tools to check before you answer, then answer with path:line citations.";

/// [`NUDGE`] for an agent without repository tools.
const NUDGE_TOOLS: &str = "You have not used your tools yet. Use them to do the task, then answer.";

/// Run the tool loop until the model answers without tool calls or a budget runs out.
pub async fn run(
    inference: &dyn Inference,
    spec: &AgentSpec,
    task: &str,
    external: &[std::sync::Arc<dyn ExternalTool>],
) -> anyhow::Result<AgentOutcome> {
    let sandbox = tools::Sandbox::new(&spec.root)?
        .with_privacy(spec.privacy.clone())
        .with_remote_backend(spec.remote_backend.as_deref());

    let mut definitions: Vec<Value> = Vec::new();
    for name in tools::BUILTIN_TOOLS {
        if spec.tools.iter().any(|t| t == name)
            && let Some(def) = tools::definition(name)
        {
            definitions.push(def);
        }
    }
    let nudge = if definitions.is_empty() {
        NUDGE_TOOLS
    } else {
        NUDGE
    };
    let externals: Vec<&std::sync::Arc<dyn ExternalTool>> = external
        .iter()
        .filter(|t| spec.tools.iter().any(|n| n == t.name()))
        .collect();
    for t in &externals {
        definitions.push(json!({
            "name": t.name(),
            "description": t.description(),
            "input_schema": t.input_schema(),
        }));
    }

    let mut messages = vec![json!({"role": "user", "content": task})];
    let mut steps = 0u32;
    let mut tool_calls = 0u32;
    let mut trace_ids = Vec::new();
    let mut bad_streak = 0u32;
    let mut retried_max_tokens = false;
    let mut partial = String::new();
    let mut repaired = 0u32;
    let mut repair_ids = 0u32;
    let mut nudged = false;
    let mut prompt_cut = false;
    let overhead = spec.system.len() + Value::Array(definitions.clone()).to_string().len();

    loop {
        if steps >= spec.max_steps {
            return Ok(AgentOutcome {
                local_only: sandbox.local_only_read(),
                ..stopped(
                    partial,
                    format!(
                        "stopped: step budget of {} reached before a final answer",
                        spec.max_steps
                    ),
                    StopReason::StepBudget,
                    steps,
                    tool_calls,
                    trace_ids,
                    repaired,
                )
            });
        }
        fit_context(&mut messages, overhead, spec.context);
        let mut body = json!({
            "system": spec.system,
            "messages": messages,
            "max_tokens": MAX_TOKENS,
            "temperature": TEMPERATURE,
        });
        if !definitions.is_empty() {
            body["tools"] = Value::Array(definitions.clone());
        }
        let resp = inference
            .infer(InferRequest {
                backend: spec.backend.clone(),
                priority: Priority::Interactive,
                class: RequestClass::Mcp,
                session: spec.session.clone(),
                origin: Some(format!("local_{}", spec.name)),
                repo_dir: None,
                body,
            })
            .await?;
        steps += 1;
        trace_ids.push(resp.trace_id);
        prompt_cut |= resp.truncated;

        let content = resp.body["content"].as_array().cloned().unwrap_or_default();
        let text = content
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("");
        let mut uses: Vec<Value> = content
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .cloned()
            .collect();
        let mut assistant = content.clone();
        let mut malformed = Vec::new();
        let mut repaired_now = 0u32;
        let mut prose = text.clone();

        // Tool calls written as text instead of `tool_use` blocks are repaired into blocks.
        if uses.is_empty() {
            let offered: Vec<&str> = definitions
                .iter()
                .filter_map(|d| d["name"].as_str())
                .collect();
            let found = repair::extract(&text, &offered);
            if !found.is_empty() {
                let mut blocks = Vec::new();
                if !found.prose.is_empty() {
                    blocks.push(json!({"type": "text", "text": found.prose}));
                }
                for call in found.calls {
                    repair_ids += 1;
                    let block = json!({
                        "type": "tool_use",
                        "id": format!("toolu_repair_{repair_ids}"),
                        "name": call.name,
                        "input": call.input,
                    });
                    blocks.push(block.clone());
                    uses.push(block);
                    repaired_now += 1;
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                assistant = blocks;
                malformed = found.malformed;
                prose = found.prose;
            }
        }
        if !prose.trim().is_empty() {
            partial = prose;
        }

        if uses.is_empty() && malformed.is_empty() {
            let truncated = resp.body["stop_reason"] == "max_tokens";
            if truncated && text.trim().is_empty() && !retried_max_tokens {
                retried_max_tokens = true;
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
                messages.push(json!({"role": "user", "content": "continue"}));
                continue;
            }
            // Small models often answer from imagination without looking. When tools are
            // offered and none ran yet, ask once to look before answering.
            if tool_calls == 0 && !definitions.is_empty() && !nudged && steps < spec.max_steps {
                nudged = true;
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
                messages.push(json!({"role": "user", "content": nudge}));
                continue;
            }
            let mut text = text;
            if truncated && !text.trim().is_empty() {
                text.push_str("\n\n[answer cut: the model hit its token limit]");
            }
            if prompt_cut {
                text.push_str("\n\n");
                text.push_str(turbid_core::budget::TRUNCATED_NOTE);
            }
            return Ok(AgentOutcome {
                text,
                steps,
                tool_calls,
                trace_ids,
                stopped: StopReason::Done,
                repaired,
                local_only: sandbox.local_only_read(),
            });
        }

        if steps >= spec.max_steps {
            continue; // the budget check at the top of the loop stops here
        }

        repaired += repaired_now;
        // An embedded call that could not be parsed is a bad tool call.
        bad_streak += u32::try_from(malformed.len()).unwrap_or(u32::MAX);

        let mut results = Vec::new();
        for call in &uses {
            tool_calls += 1;
            let id = call["id"].as_str().unwrap_or_default().to_owned();
            let name = call["name"].as_str().unwrap_or_default();
            let input = call.get("input").cloned().unwrap_or(Value::Null);
            let result = if let Some(ext) = externals.iter().find(|t| t.name() == name) {
                ext.call(input).await.map_err(|e| format!("{e:#}"))
            } else if definitions.iter().any(|d| d["name"] == name)
                && tools::BUILTIN_TOOLS.contains(&name)
            {
                let sb = sandbox.clone();
                let name = name.to_owned();
                tokio::task::spawn_blocking(move || sb.call(&name, &input))
                    .await
                    .map_err(|e| format!("tool {e}"))
                    .and_then(|r| r.map_err(|e| e.0))
            } else {
                Err(format!(
                    "unknown tool {name:?}; available tools are {}",
                    definitions
                        .iter()
                        .filter_map(|d| d["name"].as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            };
            let (output, is_error) = match result {
                Ok(out) => {
                    bad_streak = 0;
                    (out, false)
                }
                Err(e) => {
                    bad_streak += 1;
                    (e, true)
                }
            };
            results.push(json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": output,
                "is_error": is_error,
            }));
        }
        for e in &malformed {
            results.push(json!({
                "type": "text",
                "text": format!(
                    "{e}. Call tools with tool_use blocks, or answer without a tool call."
                ),
            }));
        }
        messages.push(json!({"role": "assistant", "content": assistant}));
        messages.push(json!({"role": "user", "content": results}));

        if bad_streak >= spec.max_bad_tool_calls.max(1) {
            return Ok(AgentOutcome {
                local_only: sandbox.local_only_read(),
                ..stopped(
                    partial,
                    format!("stopped: {bad_streak} malformed or failing tool calls in a row"),
                    StopReason::BadToolCalls,
                    steps,
                    tool_calls,
                    trace_ids,
                    repaired,
                )
            });
        }
    }
}

/// Keep a request inside the backend's context: 75% of what the context leaves after the
/// answer's `MAX_TOKENS`, at about 4 characters a token. The oldest tool results are
/// elided first; the task (first message) and the latest results are kept, and the latest
/// are cut to their head and tail only when they alone are too big.
fn fit_context(messages: &mut [Value], overhead: usize, context: Option<u32>) {
    let Some(context) = context else { return };
    let limit = (context.saturating_sub(MAX_TOKENS) as usize) * 4 * 3 / 4;
    let size = |m: &[Value]| overhead + serde_json::to_string(m).map_or(0, |s| s.len());
    let last = messages.len().saturating_sub(1);
    for i in 1..last {
        if size(messages) <= limit {
            return;
        }
        let Some(blocks) = messages[i]["content"].as_array_mut() else {
            continue;
        };
        for b in blocks.iter_mut().filter(|b| b["type"] == "tool_result") {
            let n = b["content"].as_str().map_or(0, str::len);
            if n > 200 {
                b["content"] = Value::String(format!(
                    "[elided to fit the context: {n} bytes; call the tool again if you need it]"
                ));
            }
        }
    }
    for _ in 0..4 {
        let total = size(messages);
        if total <= limit || last == 0 {
            return;
        }
        let excess = total - limit;
        let Some(blocks) = messages[last]["content"].as_array_mut() else {
            return;
        };
        let Some(b) = blocks
            .iter_mut()
            .filter(|b| b["type"] == "tool_result")
            .max_by_key(|b| b["content"].as_str().map_or(0, str::len))
        else {
            return;
        };
        let text = b["content"].as_str().unwrap_or_default().to_owned();
        // JSON escapes make the serialized text longer than the string; cut a margin more.
        let target = text
            .len()
            .saturating_sub(excess + excess / 4 + 256)
            .max(1024);
        if target >= text.len() {
            return;
        }
        b["content"] = Value::String(turbid_core::budget::head_and_tail(&text, target).0);
    }
}

fn stopped(
    partial: String,
    note: String,
    reason: StopReason,
    steps: u32,
    tool_calls: u32,
    trace_ids: Vec<String>,
    repaired: u32,
) -> AgentOutcome {
    let text = if partial.trim().is_empty() {
        format!("[{note}]")
    } else {
        format!("{partial}\n\n[{note}]")
    };
    AgentOutcome {
        text,
        steps,
        tool_calls,
        trace_ids,
        stopped: reason,
        repaired,
        local_only: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use turbid_core::protocol::{InferRequest, InferResponse};
    use turbid_core::types::{Priority, RequestClass};

    /// Returns scripted Anthropic responses in order and records every request.
    struct Scripted {
        replies: Mutex<VecDeque<Value>>,
        seen: Mutex<Vec<InferRequest>>,
    }

    impl Scripted {
        fn new(replies: Vec<Value>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::new(Vec::new()),
            }
        }
        fn requests(&self) -> Vec<InferRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Inference for Scripted {
        async fn infer(&self, req: InferRequest) -> anyhow::Result<InferResponse> {
            let n = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(req);
                seen.len()
            };
            let mut body = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("script ran out"))?;
            // `"_truncated": true` in a scripted reply plays the daemon's truncation flag.
            let truncated = body
                .as_object_mut()
                .and_then(|o| o.remove("_truncated"))
                .is_some_and(|v| v == true);
            Ok(InferResponse {
                body,
                trace_id: format!("t{n}"),
                truncated,
            })
        }
    }

    fn tool_use(id: &str, name: &str, input: Value) -> Value {
        json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
            "stop_reason": "tool_use"
        })
    }

    fn text(t: &str) -> Value {
        json!({
            "role": "assistant",
            "content": [{"type": "text", "text": t}],
            "stop_reason": "end_turn"
        })
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        dir
    }

    fn spec(root: &std::path::Path) -> AgentSpec {
        let (system, tools) = builtin("explore").unwrap();
        AgentSpec {
            name: "explore".into(),
            backend: "qwen".into(),
            system: system.into(),
            tools,
            max_steps: 8,
            root: root.to_path_buf(),
            max_bad_tool_calls: 2,
            session: Some("s1".into()),
            privacy: None,
            remote_backend: None,
            context: None,
        }
    }

    fn last_message(req: &InferRequest) -> Value {
        req.body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone()
    }

    fn tool_names(req: &InferRequest) -> Vec<String> {
        req.body["tools"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| t["name"].as_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn builtins_offer_read_only_tools() {
        for name in ["explore", "review"] {
            let (system, tools) = builtin(name).unwrap();
            assert!(!system.is_empty());
            assert_eq!(tools, vec!["read", "grep", "glob", "list"]);
        }
        assert!(builtin("write").is_none());
        assert!(builtin("explore").unwrap().0.contains("path:line"));
    }

    #[tokio::test]
    async fn old_tool_results_are_elided_to_fit_the_context() {
        let dir = repo();
        let big: String = (1..=300)
            .map(|i| format!("line {i} {}\n", "z".repeat(150)))
            .collect();
        std::fs::write(dir.path().join("src/a.txt"), &big).unwrap();
        std::fs::write(dir.path().join("src/b.txt"), &big).unwrap();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "read", json!({"path": "src/a.txt"})),
            tool_use("tu_2", "read", json!({"path": "src/b.txt"})),
            text("done"),
        ]);
        let mut sp = spec(dir.path());
        // (16384 - 4096) tokens * 4 chars * 75% = 36,864 characters for the whole request.
        sp.context = Some(16_384);
        let out = run(&inf, &sp, "compare a and b", &[]).await.unwrap();
        assert_eq!(out.text, "done");
        let reqs = inf.requests();
        let last = &reqs[2].body;
        let size = last["messages"].to_string().len()
            + last["system"].as_str().unwrap().len()
            + last["tools"].to_string().len();
        assert!(size <= 36_864, "{size}");
        let first_result = &last["messages"][2]["content"][0]["content"];
        assert!(
            first_result
                .as_str()
                .unwrap()
                .starts_with("[elided to fit the context:"),
            "{first_result}"
        );
        // The latest result is kept.
        assert!(
            last_message(&reqs[2])["content"][0]["content"]
                .as_str()
                .unwrap()
                .contains("line 1 ")
        );
        assert_eq!(last["messages"][0]["content"], "compare a and b");
        // Without a context nothing is elided.
        let inf = Scripted::new(vec![
            tool_use("tu_1", "read", json!({"path": "src/a.txt"})),
            tool_use("tu_2", "read", json!({"path": "src/b.txt"})),
            text("done"),
        ]);
        run(&inf, &spec(dir.path()), "compare", &[]).await.unwrap();
        assert!(!inf.requests()[2].body.to_string().contains("[elided"));
    }

    #[tokio::test]
    async fn an_answer_cut_by_max_tokens_or_a_cut_prompt_says_so() {
        let dir = repo();
        let cut = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "the answer starts"}],
            "stop_reason": "max_tokens"
        });
        let inf = Scripted::new(vec![tool_use("tu_1", "list", json!({})), cut]);
        let out = run(&inf, &spec(dir.path()), "q", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(
            out.text,
            "the answer starts\n\n[answer cut: the model hit its token limit]"
        );

        let mut flagged = tool_use("tu_1", "list", json!({}));
        flagged["_truncated"] = json!(true);
        let inf = Scripted::new(vec![flagged, text("fine")]);
        let out = run(&inf, &spec(dir.path()), "q", &[]).await.unwrap();
        assert!(out.text.starts_with("fine"), "{}", out.text);
        assert!(
            out.text.ends_with(turbid_core::budget::TRUNCATED_NOTE),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn tool_results_go_back_with_matching_id() {
        let dir = repo();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "read", json!({"path": "src/main.rs"})),
            text("main is in src/main.rs:1"),
        ]);
        let out = run(&inf, &spec(dir.path()), "where is main?", &[])
            .await
            .unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.text, "main is in src/main.rs:1");
        assert_eq!(out.steps, 2);
        assert_eq!(out.tool_calls, 1);
        assert_eq!(out.trace_ids, vec!["t1", "t2"]);

        let reqs = inf.requests();
        let first = &reqs[0];
        assert_eq!(first.backend, "qwen");
        assert_eq!(first.priority, Priority::Interactive);
        assert_eq!(first.class, RequestClass::Mcp);
        assert_eq!(first.session.as_deref(), Some("s1"));
        assert_eq!(first.origin.as_deref(), Some("local_explore"));
        assert_eq!(first.body["max_tokens"], 4096);
        assert!(first.body["system"].as_str().unwrap().contains("path:line"));
        assert_eq!(first.body["messages"][0]["role"], "user");
        assert_eq!(first.body["messages"][0]["content"], "where is main?");
        assert_eq!(tool_names(first), vec!["read", "grep", "glob", "list"]);

        let msg = last_message(&reqs[1]);
        assert_eq!(msg["role"], "user");
        let result = &msg["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "tu_1");
        assert_eq!(result["is_error"], false);
        assert!(result["content"].as_str().unwrap().contains("fn main"));
        let assistant = &reqs[1].body["messages"][1];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["content"][0]["id"], "tu_1");
    }

    #[tokio::test]
    async fn step_budget_returns_partial_answer_with_note() {
        let dir = repo();
        let mut partial = tool_use("tu_1", "list", json!({}));
        partial["content"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"type": "text", "text": "partial finding"}));
        let inf = Scripted::new(vec![
            partial,
            tool_use("tu_2", "list", json!({})),
            text("never reached"),
        ]);
        let mut s = spec(dir.path());
        s.max_steps = 2;
        let out = run(&inf, &s, "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::StepBudget);
        assert_eq!(out.steps, 2);
        assert!(out.text.contains("partial finding"), "{}", out.text);
        assert!(out.text.contains("step budget"), "{}", out.text);
        assert_eq!(inf.requests().len(), 2);
    }

    #[tokio::test]
    async fn two_bad_calls_in_a_row_stop_the_agent() {
        let dir = repo();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "write", json!({"path": "x"})),
            tool_use("tu_2", "read", json!({"path": "../../etc/passwd"})),
            text("never reached"),
        ]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::BadToolCalls);
        assert_eq!(out.steps, 2);
        assert!(out.text.contains("tool calls"), "{}", out.text);
        let msg = last_message(&inf.requests()[1]);
        assert_eq!(msg["content"][0]["is_error"], true);
        assert_eq!(msg["content"][0]["tool_use_id"], "tu_1");
        assert!(
            msg["content"][0]["content"]
                .as_str()
                .unwrap()
                .contains("unknown tool")
        );
    }

    #[tokio::test]
    async fn bad_input_json_counts_as_a_bad_call() {
        let dir = repo();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "read", json!({"nope": 1})),
            tool_use("tu_2", "grep", json!("not an object")),
            text("never reached"),
        ]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::BadToolCalls);
    }

    #[tokio::test]
    async fn a_good_call_resets_the_bad_streak() {
        let dir = repo();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "write", json!({})),
            tool_use("tu_2", "list", json!({})),
            tool_use("tu_3", "write", json!({})),
            text("done"),
        ]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.tool_calls, 3);
        assert_eq!(out.steps, 4);
    }

    #[tokio::test]
    async fn max_tokens_without_text_is_retried_once_with_continue() {
        let dir = repo();
        let inf = Scripted::new(vec![
            json!({"role": "assistant", "content": [], "stop_reason": "max_tokens"}),
            text("finished"),
            text("finished"),
        ]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.text, "finished");
        // continue, then one look-before-answering nudge
        assert_eq!(out.steps, 3);
        assert_eq!(out.trace_ids, vec!["t1", "t2", "t3"]);
        let msg = last_message(&inf.requests()[1]);
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["content"], "continue");
    }

    #[tokio::test]
    async fn max_tokens_retry_happens_only_once() {
        let dir = repo();
        let empty = json!({"role": "assistant", "content": [], "stop_reason": "max_tokens"});
        let inf = Scripted::new(vec![empty.clone(), empty, text("after nudge")]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.steps, 3);
        // the second empty reply is not retried with "continue" again; the nudge follows
        let third = last_message(&inf.requests()[2]);
        assert_eq!(third["content"], NUDGE);
    }

    struct Echo(&'static str);

    #[async_trait::async_trait]
    impl ExternalTool for Echo {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "echoes its query"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object", "properties": {"query": {"type": "string"}}})
        }
        async fn call(&self, input: Value) -> anyhow::Result<String> {
            match input["query"].as_str() {
                Some(q) => Ok(format!("hit for {q}")),
                None => anyhow::bail!("query is required"),
            }
        }
    }

    #[tokio::test]
    async fn tools_are_filtered_by_spec_and_externals_are_called() {
        let dir = repo();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "vault_search", json!({"query": "adr"})),
            tool_use("tu_2", "grep", json!({"pattern": "main"})),
            text("done"),
        ]);
        let mut s = spec(dir.path());
        s.tools = vec!["read".into(), "vault_search".into()];
        let external: Vec<Arc<dyn ExternalTool>> =
            vec![Arc::new(Echo("vault_search")), Arc::new(Echo("other"))];
        let out = run(&inf, &s, "explore", &external).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        let reqs = inf.requests();
        assert_eq!(tool_names(&reqs[0]), vec!["read", "vault_search"]);
        let r1 = &last_message(&reqs[1])["content"][0];
        assert_eq!(r1["is_error"], false);
        assert_eq!(r1["content"], "hit for adr");
        let r2 = &last_message(&reqs[2])["content"][0];
        assert_eq!(r2["is_error"], true);
        assert_eq!(r2["tool_use_id"], "tu_2");
    }

    #[tokio::test]
    async fn external_tool_failure_is_an_error_result() {
        let dir = repo();
        let inf = Scripted::new(vec![
            tool_use("tu_1", "vault_search", json!({})),
            text("done"),
        ]);
        let mut s = spec(dir.path());
        s.tools.push("vault_search".into());
        let external: Vec<Arc<dyn ExternalTool>> = vec![Arc::new(Echo("vault_search"))];
        let out = run(&inf, &s, "explore", &external).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        let r = &last_message(&inf.requests()[1])["content"][0];
        assert_eq!(r["is_error"], true);
        assert!(r["content"].as_str().unwrap().contains("query is required"));
    }

    #[tokio::test]
    async fn text_embedded_tool_calls_are_repaired_and_executed() {
        let dir = repo();
        let inf = Scripted::new(vec![
            text(
                "I will read it.\n<tools>\n{\"name\": \"read\", \"arguments\": {\"path\": \"src/main.rs\"}}\n</tools>",
            ),
            text("main is in src/main.rs:1"),
        ]);
        let out = run(&inf, &spec(dir.path()), "where is main?", &[])
            .await
            .unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.text, "main is in src/main.rs:1");
        assert_eq!(out.steps, 2);
        assert_eq!(out.tool_calls, 1);
        assert_eq!(out.repaired, 1);

        let reqs = inf.requests();
        assert_eq!(reqs.len(), 2);
        let assistant = &reqs[1].body["messages"][1];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(
            assistant["content"],
            json!([
                {"type": "text", "text": "I will read it."},
                {"type": "tool_use", "id": "toolu_repair_1", "name": "read",
                 "input": {"path": "src/main.rs"}},
            ])
        );
        let msg = last_message(&reqs[1]);
        assert_eq!(msg["role"], "user");
        let result = &msg["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "toolu_repair_1");
        assert_eq!(result["is_error"], false);
        assert!(result["content"].as_str().unwrap().contains("fn main"));
    }

    #[tokio::test]
    async fn repaired_ids_keep_counting_across_steps() {
        let dir = repo();
        let inf = Scripted::new(vec![
            text("```json\n{\"name\": \"list\", \"input\": {}}\n```"),
            text(
                "<tool_call>{\"name\": \"glob\", \"arguments\": {\"pattern\": \"**/*.rs\"}}</tool_call>",
            ),
            text("done"),
        ]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.text, "done");
        assert_eq!(out.repaired, 2);
        assert_eq!(out.steps, 3);
        let reqs = inf.requests();
        assert_eq!(
            last_message(&reqs[1])["content"][0]["tool_use_id"],
            "toolu_repair_1"
        );
        let r2 = &last_message(&reqs[2])["content"][0];
        assert_eq!(r2["tool_use_id"], "toolu_repair_2");
        assert!(
            r2["content"].as_str().unwrap().contains("src/main.rs"),
            "{r2}"
        );
    }

    #[tokio::test]
    async fn malformed_embedded_calls_count_as_bad_calls() {
        let dir = repo();
        let inf = Scripted::new(vec![
            text("<tool_call>{\"name\": \"read\", \"arguments\": {"),
            text("<tools>not json</tools>"),
            text("never reached"),
        ]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::BadToolCalls);
        assert_eq!(out.steps, 2);
        assert_eq!(out.repaired, 0);
        assert_eq!(inf.requests().len(), 2);
        let msg = last_message(&inf.requests()[1]);
        assert_eq!(msg["role"], "user");
        assert!(
            msg["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("tool_use"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn embedded_calls_to_unknown_tools_are_a_plain_answer() {
        let dir = repo();
        let answer = "<tools>{\"name\": \"write\", \"arguments\": {}}</tools>";
        let inf = Scripted::new(vec![text(answer), text(answer)]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.text, answer);
        assert_eq!(out.repaired, 0);
        assert_eq!(out.steps, 2);
    }

    #[tokio::test]
    async fn an_answer_before_any_tool_gets_one_nudge_to_look() {
        let dir = repo();
        let inf = Scripted::new(vec![
            text("main is probably in lib.rs"),
            tool_use("tu_1", "read", json!({"path": "src/main.rs"})),
            text("main is in src/main.rs:1"),
        ]);
        let out = run(&inf, &spec(dir.path()), "where is main?", &[])
            .await
            .unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.tool_calls, 1);
        assert_eq!(out.steps, 3);
        assert_eq!(out.text, "main is in src/main.rs:1");
        assert_eq!(last_message(&inf.requests()[1])["content"], NUDGE);
        assert_eq!(inf.requests()[0].body["temperature"], TEMPERATURE);
    }

    #[tokio::test]
    async fn the_nudge_is_sent_only_once() {
        let dir = repo();
        let inf = Scripted::new(vec![text("guess"), text("still a guess")]);
        let out = run(&inf, &spec(dir.path()), "where is main?", &[])
            .await
            .unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(out.steps, 2);
        assert_eq!(out.text, "still a guess");
    }

    #[tokio::test]
    async fn real_tool_use_blocks_are_not_repaired() {
        let dir = repo();
        let mut both = tool_use("tu_1", "list", json!({}));
        both["content"].as_array_mut().unwrap().insert(
            0,
            json!({"type": "text", "text": "<tools>{\"name\": \"read\", \"arguments\": {\"path\": \"x\"}}</tools>"}),
        );
        let inf = Scripted::new(vec![both, text("done")]);
        let out = run(&inf, &spec(dir.path()), "explore", &[]).await.unwrap();
        assert_eq!(out.repaired, 0);
        assert_eq!(out.tool_calls, 1);
    }

    #[tokio::test]
    async fn agent_reads_of_local_only_files_record_fingerprints() {
        let dir = repo();
        let secret = "The production database password is rotated every Thursday by the \
            platform team and stored in the hardware module next to the signing keys.";
        std::fs::create_dir_all(dir.path().join("secrets")).unwrap();
        std::fs::write(dir.path().join("secrets/db.md"), secret).unwrap();
        let data = tempfile::tempdir().unwrap();
        let store =
            turbid_core::privacy::FingerprintStore::open(&data.path().join("fp.db")).unwrap();
        let guard = Arc::new(PrivacyGuard::new(vec!["secrets/**".into()], store));
        let inf = Scripted::new(vec![
            tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
            text("done"),
        ]);
        let mut s = spec(dir.path());
        s.privacy = Some(guard.clone());
        let out = run(&inf, &s, "explore", &[]).await.unwrap();
        assert_eq!(out.stopped, StopReason::Done);
        assert_eq!(
            guard.store().contains(secret).unwrap().as_deref(),
            Some("secrets/db.md")
        );
    }

    #[tokio::test]
    async fn inference_errors_propagate() {
        let dir = repo();
        let inf = Scripted::new(vec![]);
        let e = run(&inf, &spec(dir.path()), "explore", &[])
            .await
            .unwrap_err();
        assert!(e.to_string().contains("script ran out"));
    }
}
