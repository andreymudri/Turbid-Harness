//! The MCP server driven by rmcp's in-process client over a `tokio::io::duplex` transport,
//! with a scripted fake `Inference` in place of the daemon.

// Test helpers outside `#[test]` fns panic on purpose when a fixture is broken.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use turbid_core::client::RpcFailure;
use turbid_core::config::{self, AgentConfig, BackendConfig, BackendKind, Resolved, Sources};
use turbid_core::incident::{IncidentKind, IncidentLog};
use turbid_core::protocol::{InferRequest, InferResponse, Inference, RpcErrorCode};
use turbid_core::types::{Priority, RequestClass};
use turbid_mcp::manifest::Manifest;
use turbid_mcp::server::{TurbidMcp, manifests_for};
use turbid_mcp::vault::{DirectVault, Vault};

/// Returns scripted Anthropic responses in order (or a scripted error) and records requests.
#[derive(Default)]
struct Fake {
    replies: Mutex<VecDeque<anyhow::Result<Value>>>,
    seen: Mutex<Vec<InferRequest>>,
    /// What `context_limit` answers: the daemon's limit, e.g. the served window.
    limit: Option<u32>,
}

impl Fake {
    fn new(replies: Vec<anyhow::Result<Value>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            limit: None,
        })
    }
    fn with_limit(replies: Vec<anyhow::Result<Value>>, limit: u32) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            limit: Some(limit),
        })
    }
    fn requests(&self) -> Vec<InferRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Inference for Fake {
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
            .unwrap_or_else(|| Err(anyhow::anyhow!("script ran out")))?;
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

    async fn context_limit(&self, _backend: &str, _repo_dir: Option<String>) -> Option<u32> {
        self.limit
    }
}

fn text(t: &str) -> anyhow::Result<Value> {
    Ok(json!({
        "role": "assistant",
        "content": [{"type": "text", "text": t}],
        "stop_reason": "end_turn"
    }))
}

fn tool_use(id: &str, name: &str, input: Value) -> anyhow::Result<Value> {
    Ok(json!({
        "role": "assistant",
        "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
        "stop_reason": "tool_use"
    }))
}

fn backend() -> BackendConfig {
    BackendConfig {
        kind: BackendKind::Ollama,
        url: "http://127.0.0.1:11434".into(),
        model: Some("qwen".into()),
        context: None,
        slots: 1,
        enabled: true,
        api_key_env: None,
        trusted_remote: false,
        ssh: None,
    }
}

/// Two backends: `a_off` (disabled, first in order) and `qwen`.
fn resolved() -> Resolved {
    let mut r = Resolved::default();
    let mut off = backend();
    off.enabled = false;
    r.config.backends.insert("a_off".into(), off);
    r.config.backends.insert("qwen".into(), backend());
    r
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/main.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .unwrap();
    dir
}

fn notes() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("tokio.md"),
        "# Tokio\n\nTokio is the async runtime we use.\n",
    )
    .unwrap();
    dir
}

fn manifest(dir: &Path, name: &str, body: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(format!("{name}.toml")), body).unwrap();
}

const COMMIT_MSG: &str = r#"
name = "commit_msg"
description = "Write a commit message for a diff."
system = "You write Conventional Commits."
prompt = "Write a commit message for:\n{{diff}}"
params = [{ name = "diff", description = "The diff" }]
"#;

async fn connect(server: TurbidMcp) -> RunningService<RoleClient, ()> {
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    ().serve(client_io).await.unwrap()
}

async fn names(client: &RunningService<RoleClient, ()>) -> Vec<String> {
    let mut names: Vec<String> = client
        .peer()
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    names.sort();
    names
}

async fn call(client: &RunningService<RoleClient, ()>, name: &str, args: Value) -> CallToolResult {
    let mut params = CallToolRequestParams::new(name.to_owned());
    if let Value::Object(map) = args {
        params = params.with_arguments(map);
    }
    client.call_tool(params).await.unwrap()
}

fn result_text(r: &CallToolResult) -> String {
    r.content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("")
}

fn user_content(req: &InferRequest) -> String {
    req.body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn lists_builtins_manifests_and_vault_tools() {
    let root = repo();
    let tools_dir = root.path().join("tools");
    manifest(&tools_dir, "commit_msg", COMMIT_MSG);
    let (manifests, errors) = turbid_mcp::manifest::load_all(&[tools_dir]);
    assert!(errors.is_empty(), "{errors:?}");
    let vault_dir = notes();
    let server = TurbidMcp::new(
        Fake::new(vec![]),
        resolved(),
        Some(Arc::new(Vault::Direct(DirectVault::new(vault_dir.path())))),
        root.path().to_path_buf(),
        None,
    )
    .with_manifests(manifests);
    let client = connect(server).await;
    assert_eq!(
        names(&client).await,
        vec![
            "commit_msg",
            "local_ask",
            "local_explore",
            "local_review",
            "local_summarize",
            "vault_get_note",
            "vault_search",
        ]
    );
    let info = client.peer_info().unwrap();
    let instructions = info.instructions.clone().unwrap();
    assert!(instructions.contains("local_explore"), "{instructions}");
    assert!(instructions.contains("cheaper"), "{instructions}");
}

#[tokio::test]
async fn without_vault_feature_lists_only_the_four_builtins() {
    let root = repo();
    let mut r = resolved();
    r.config.features.vault = false;
    let vault_dir = notes();
    let server = TurbidMcp::new(
        Fake::new(vec![]),
        r,
        Some(Arc::new(Vault::Direct(DirectVault::new(vault_dir.path())))),
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    assert_eq!(
        names(&client).await,
        vec![
            "local_ask",
            "local_explore",
            "local_review",
            "local_summarize"
        ]
    );
}

#[tokio::test]
async fn local_agents_off_leaves_only_ask_and_summarize() {
    let root = repo();
    let tools_dir = root.path().join("tools");
    manifest(&tools_dir, "commit_msg", COMMIT_MSG);
    let (manifests, _) = turbid_mcp::manifest::load_all(&[tools_dir]);
    let mut r = resolved();
    r.config.features.local_agents = false;
    let vault_dir = notes();
    let server = TurbidMcp::new(
        Fake::new(vec![]),
        r,
        Some(Arc::new(Vault::Direct(DirectVault::new(vault_dir.path())))),
        root.path().to_path_buf(),
        None,
    )
    .with_manifests(manifests);
    let client = connect(server).await;
    assert_eq!(names(&client).await, vec!["local_ask", "local_summarize"]);
    let r = call(&client, "local_explore", json!({"question": "x"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(
        result_text(&r).contains("local_agents"),
        "{}",
        result_text(&r)
    );
}

#[tokio::test]
async fn local_ask_sends_the_prompt_and_returns_the_text() {
    let root = repo();
    let fake = Fake::new(vec![text("42")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        Some("s1".into()),
    );
    let client = connect(server).await;
    let r = call(&client, "local_ask", json!({"prompt": "what is 6*7?"})).await;
    assert_eq!(r.is_error, Some(false));
    assert_eq!(result_text(&r), "42");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    // `a_off` sorts first but is disabled, so the first enabled backend is used.
    assert_eq!(req.backend, "qwen");
    assert_eq!(req.priority, Priority::Interactive);
    assert_eq!(req.class, RequestClass::Mcp);
    assert_eq!(req.session.as_deref(), Some("s1"));
    assert_eq!(req.origin.as_deref(), Some("local_ask"));
    assert_eq!(user_content(req), "what is 6*7?");
    assert_eq!(req.body["messages"][0]["role"], "user");
}

#[tokio::test]
async fn local_ask_honours_explicit_and_agent_backends() {
    let root = repo();
    let mut r = resolved();
    r.config.backends.insert("big".into(), backend());
    r.config.backends.insert("small".into(), backend());
    r.config.agents.insert(
        "ask".into(),
        AgentConfig {
            backend: "small".into(),
            tools: vec![],
            max_steps: 12,
        },
    );
    let fake = Fake::new(vec![text("a"), text("b")]);
    let server = TurbidMcp::new(fake.clone(), r, None, root.path().to_path_buf(), None);
    let client = connect(server).await;
    call(&client, "local_ask", json!({"prompt": "p"})).await;
    call(
        &client,
        "local_ask",
        json!({"prompt": "p", "backend": "big"}),
    )
    .await;
    let reqs = fake.requests();
    assert_eq!(reqs[0].backend, "small");
    assert_eq!(reqs[1].backend, "big");
}

#[tokio::test]
async fn local_ask_with_vault_prepends_cited_snippets() {
    let root = repo();
    let vault_dir = notes();
    let fake = Fake::new(vec![text("Tokio.")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        Some(Arc::new(Vault::Direct(DirectVault::new(vault_dir.path())))),
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(
        &client,
        "local_ask",
        json!({"prompt": "which async runtime do we use?"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false));
    assert_eq!(result_text(&r), "Tokio.");
    let content = user_content(&fake.requests()[0]);
    let cite = content.find("tokio.md:3").expect(&content);
    let question = content
        .find("which async runtime do we use?")
        .expect(&content);
    assert!(cite < question, "{content}");
    assert!(content.contains("Tokio is the async runtime we use."));
}

#[tokio::test]
async fn local_explore_runs_the_agent_and_adds_a_footer() {
    let root = repo();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "src/main.rs"})),
        text("main is at src/main.rs:1"),
    ]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        Some("s9".into()),
    );
    let client = connect(server).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "where is main?"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", result_text(&r));
    let out = result_text(&r);
    assert!(out.starts_with("main is at src/main.rs:1"), "{out}");
    let footer = out.lines().last().unwrap();
    assert!(footer.starts_with("— local:qwen, 2 steps, "), "{footer}");
    assert!(!footer.contains("repaired"), "{footer}");
    assert!(footer.ends_with(" ms"), "{footer}");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].origin.as_deref(), Some("local_explore"));
    assert_eq!(reqs[0].session.as_deref(), Some("s9"));
    assert!(user_content(&reqs[0]).contains("where is main?"));
    let tools: Vec<&str> = reqs[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, vec!["read", "grep", "glob", "list"]);
}

#[tokio::test]
async fn local_explore_footer_counts_repaired_tool_calls() {
    let root = repo();
    let fake = Fake::new(vec![
        text("<tools>\n{\"name\": \"read\", \"arguments\": {\"path\": \"src/main.rs\"}}\n</tools>"),
        text("main is at src/main.rs:1"),
    ]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "where is main?"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", result_text(&r));
    let out = result_text(&r);
    assert!(out.starts_with("main is at src/main.rs:1"), "{out}");
    assert!(!out.contains("<tools>"), "{out}");
    let footer = out.lines().last().unwrap();
    assert!(
        footer.starts_with("— local:qwen, 2 steps, 1 repaired, "),
        "{footer}"
    );
    assert!(footer.ends_with(" ms"), "{footer}");
}

#[tokio::test]
async fn agent_config_sets_steps_tools_and_backend() {
    let root = repo();
    let mut r = resolved();
    r.config.backends.insert("big".into(), backend());
    r.config.agents.insert(
        "review".into(),
        AgentConfig {
            backend: "big".into(),
            tools: vec!["read".into()],
            max_steps: 1,
        },
    );
    let fake = Fake::new(vec![tool_use(
        "tu_1",
        "read",
        json!({"path": "src/main.rs"}),
    )]);
    let server = TurbidMcp::new(fake.clone(), r, None, root.path().to_path_buf(), None);
    let client = connect(server).await;
    let r = call(
        &client,
        "local_review",
        json!({"diff": "+fn x() {}", "checklist": "naming"}),
    )
    .await;
    let out = result_text(&r);
    assert!(out.contains("step budget of 1"), "{out}");
    assert!(out.contains("— local:big, 1 steps, "), "{out}");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].backend, "big");
    assert_eq!(reqs[0].origin.as_deref(), Some("local_review"));
    let task = user_content(&reqs[0]);
    assert!(task.contains("+fn x() {}"), "{task}");
    assert!(task.contains("naming"), "{task}");
    assert_eq!(reqs[0].body["tools"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn local_review_needs_a_diff_or_paths() {
    let root = repo();
    let server = TurbidMcp::new(
        Fake::new(vec![]),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(&client, "local_review", json!({})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(result_text(&r).contains("diff"), "{}", result_text(&r));
}

#[tokio::test]
async fn local_summarize_reads_paths_through_the_sandbox() {
    let root = repo();
    fs::write(root.path().join(".env"), "SECRET=1\n").unwrap();
    let fake = Fake::new(vec![text("prints hi")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(
        &client,
        "local_summarize",
        json!({"path": "src/main.rs", "focus": "output"}),
    )
    .await;
    assert_eq!(result_text(&r), "prints hi");
    let req = &fake.requests()[0];
    assert_eq!(req.origin.as_deref(), Some("local_summarize"));
    let content = user_content(req);
    assert!(content.contains("println!"), "{content}");
    assert!(content.contains("output"), "{content}");

    for path in [".env", "../outside.txt"] {
        let r = call(&client, "local_summarize", json!({"path": path})).await;
        assert_eq!(r.is_error, Some(true), "{path}");
    }
    let r = call(&client, "local_summarize", json!({})).await;
    assert_eq!(r.is_error, Some(true));
    assert_eq!(fake.requests().len(), 1);
}

fn resolved_with_context(context: u32) -> Resolved {
    let mut r = resolved();
    if let Some(b) = r.config.backends.get_mut("qwen") {
        b.context = Some(context);
    }
    r
}

#[tokio::test]
async fn local_summarize_reads_the_whole_file_not_its_first_page() {
    let root = repo();
    let log: String = (1..=2000).map(|i| format!("line {i}\n")).collect();
    fs::write(root.path().join("app.log"), &log).unwrap();
    let fake = Fake::new(vec![text("ok"), text("ok")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    call(&client, "local_summarize", json!({"path": "app.log"})).await;
    let content = user_content(&fake.requests()[0]);
    assert!(content.contains("line 2000"), "the end of the log is read");
    assert!(
        !content.contains("truncated: showed lines"),
        "no paging note"
    );

    // A small context: the head and the tail, with the middle left out and said so.
    let fake = Fake::new(vec![text("ok")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved_with_context(4096),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    call(&client, "local_summarize", json!({"path": "app.log"})).await;
    let content = user_content(&fake.requests()[0]);
    assert!(content.contains("line 1\n"), "{content}");
    assert!(content.contains("line 2000"), "{content}");
    assert!(content.contains("bytes omitted"), "{content}");
    assert!(content.len() < 3686 + 200, "{}", content.len());
}

#[tokio::test]
async fn local_summarize_text_and_local_review_diffs_fit_the_context() {
    let root = repo();
    let fake = Fake::new(vec![text("ok"), text("no findings")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved_with_context(4096),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let big = format!("BEGIN {} END", "x".repeat(20_000));
    call(&client, "local_summarize", json!({"text": big})).await;
    let content = user_content(&fake.requests()[0]);
    assert!(
        content.contains("BEGIN") && content.contains("END"),
        "{content}"
    );
    assert!(content.len() < 3686 + 200, "{}", content.len());

    let diff = format!("+{}\n", "y".repeat(20_000));
    call(&client, "local_review", json!({"diff": diff})).await;
    let content = user_content(&fake.requests()[1]);
    assert!(content.len() < 3686 + 400, "{}", content.len());
    assert!(content.contains("The diff was cut"), "{content}");
}

/// With no `context` in the config (as `turbid init` leaves Ollama), the limit the daemon
/// enforces (the served window) sizes summaries, reviews and the agent's requests.
#[tokio::test]
async fn the_daemons_limit_sizes_prompts_when_the_config_has_no_context() {
    let root = repo();
    let fake = Fake::with_limit(vec![text("ok"), text("no findings")], 4096);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let big = format!("BEGIN {} END", "x".repeat(20_000));
    call(&client, "local_summarize", json!({"text": big})).await;
    let content = user_content(&fake.requests()[0]);
    assert!(content.len() < 3686 + 200, "{}", content.len());
    let diff = format!("+{}\n", "y".repeat(20_000));
    call(&client, "local_review", json!({"diff": diff})).await;
    let content = user_content(&fake.requests()[1]);
    assert!(content.contains("The diff was cut"), "{content}");

    let page: String = (1..=300)
        .map(|i| format!("line {i} {}\n", "z".repeat(150)))
        .collect();
    fs::write(root.path().join("a.txt"), &page).unwrap();
    fs::write(root.path().join("b.txt"), &page).unwrap();
    let fake = Fake::with_limit(
        vec![
            tool_use("tu_1", "read", json!({"path": "a.txt"})),
            tool_use("tu_2", "read", json!({"path": "b.txt"})),
            text("a.txt:1 and b.txt:1"),
        ],
        16_384,
    );
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    call(
        &client,
        "local_explore",
        json!({"question": "compare a and b"}),
    )
    .await;
    let last = fake.requests().pop().unwrap();
    assert!(
        last.body["messages"]
            .to_string()
            .contains("[elided to fit the context"),
        "the agent did not fit the daemon's limit"
    );
}

#[tokio::test]
async fn an_answer_to_a_cut_prompt_says_so() {
    let root = repo();
    let mut reply = text("short summary").unwrap();
    reply["_truncated"] = json!(true);
    let fake = Fake::new(vec![Ok(reply)]);
    let server = TurbidMcp::new(fake, resolved(), None, root.path().to_path_buf(), None);
    let client = connect(server).await;
    let r = call(&client, "local_summarize", json!({"text": "hello"})).await;
    let out = result_text(&r);
    assert!(out.starts_with("short summary"), "{out}");
    assert!(out.contains("may have cut this prompt"), "{out}");
}

#[tokio::test]
async fn paused_backend_tells_claude_to_do_the_step() {
    let root = repo();
    let paused = Err(anyhow::Error::new(RpcFailure {
        code: RpcErrorCode::Paused,
        message: "game.exe holds the GPU".into(),
    }));
    let server = TurbidMcp::new(
        Fake::new(vec![paused]),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(&client, "local_explore", json!({"question": "q"})).await;
    assert_eq!(r.is_error, Some(true));
    assert_eq!(
        result_text(&r),
        "local model is paused (game.exe holds the GPU); do this step yourself"
    );
}

#[tokio::test]
async fn other_inference_errors_are_error_results() {
    let root = repo();
    let server = TurbidMcp::new(
        Fake::new(vec![Err(anyhow::anyhow!(
            "turbid daemon is not running; start it with `turbid run`"
        ))]),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(&client, "local_ask", json!({"prompt": "p"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(
        result_text(&r).contains("turbid daemon is not running"),
        "{}",
        result_text(&r)
    );
}

#[tokio::test]
async fn no_enabled_backend_is_an_error_result() {
    let root = repo();
    let fake = Fake::new(vec![]);
    let server = TurbidMcp::new(
        fake.clone(),
        Resolved::default(),
        None,
        root.path().to_path_buf(),
        None,
    );
    let client = connect(server).await;
    let r = call(&client, "local_ask", json!({"prompt": "p"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(result_text(&r).contains("backend"), "{}", result_text(&r));
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn manifest_tool_renders_its_prompt() {
    let root = repo();
    let tools_dir = root.path().join("tools");
    manifest(&tools_dir, "commit_msg", COMMIT_MSG);
    let (manifests, _) = turbid_mcp::manifest::load_all(&[tools_dir]);
    let fake = Fake::new(vec![text("feat: add x")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        root.path().to_path_buf(),
        None,
    )
    .with_manifests(manifests);
    let client = connect(server).await;
    let listed = client.peer().list_all_tools().await.unwrap();
    let tool = listed.iter().find(|t| t.name == "commit_msg").unwrap();
    assert_eq!(tool.input_schema["required"], json!(["diff"]));
    let r = call(&client, "commit_msg", json!({"diff": "+x"})).await;
    assert_eq!(result_text(&r), "feat: add x");
    let req = &fake.requests()[0];
    assert_eq!(req.origin.as_deref(), Some("commit_msg"));
    assert_eq!(req.body["system"], "You write Conventional Commits.");
    assert_eq!(user_content(req), "Write a commit message for:\n+x");

    let r = call(&client, "commit_msg", json!({})).await;
    assert_eq!(r.is_error, Some(true));
}

#[tokio::test]
async fn vault_tools_are_re_exposed_and_failures_become_incidents() {
    let root = repo();
    let vault_dir = notes();
    let incidents = tempfile::tempdir().unwrap();
    let server = TurbidMcp::new(
        Fake::new(vec![]),
        resolved(),
        Some(Arc::new(Vault::Direct(DirectVault::new(vault_dir.path())))),
        root.path().to_path_buf(),
        None,
    )
    .with_incidents(IncidentLog::new(incidents.path()));
    let client = connect(server).await;
    let r = call(&client, "vault_search", json!({"query": "runtime"})).await;
    assert_eq!(r.is_error, Some(false));
    assert!(
        result_text(&r).contains("tokio.md:3"),
        "{}",
        result_text(&r)
    );

    let r = call(
        &client,
        "vault_get_note",
        json!({"path": "secret-missing-note.md"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    let list = IncidentLog::new(incidents.path()).list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].kind, IncidentKind::VaultError);
    assert!(list[0].signature.starts_with("vault_get_note"), "{list:?}");
    let fixture = list[0].fixture.clone().unwrap().to_string();
    assert!(!fixture.contains("secret-missing-note"), "{fixture}");

    let r = call(&client, "vault_write_note", json!({"path": "x.md"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(!vault_dir.path().join("x.md").exists());
}

#[tokio::test]
async fn manifests_from_an_untrusted_repo_are_absent() {
    let home = tempfile::tempdir().unwrap();
    let root = repo();
    let tools_dir = root.path().join(".turbid/tools");
    manifest(&tools_dir, "commit_msg", COMMIT_MSG);
    fs::write(
        root.path().join(".turbid.toml"),
        "tools = [\".turbid/tools\"]\n",
    )
    .unwrap();
    let config_dir = home.path().join("config");

    let sources = |trusted| Sources {
        user_file: None,
        start_dir: Some(root.path().to_path_buf()),
        live: Default::default(),
        repo_trusted: trusted,
    };
    let untrusted = config::load(&sources(false)).unwrap();
    assert_eq!(untrusted.untrusted_ignored, vec!["tools"]);
    let (manifests, errors) = manifests_for(&untrusted, &config_dir);
    assert!(manifests.is_empty() && errors.is_empty(), "{errors:?}");
    let mut r = resolved();
    r.config.tools = untrusted.config.tools.clone();
    let server = TurbidMcp::new(Fake::new(vec![]), r, None, root.path().to_path_buf(), None)
        .with_manifests(manifests);
    let client = connect(server).await;
    assert!(!names(&client).await.contains(&"commit_msg".to_owned()));

    // Trusted, the relative path resolves against the repo file's directory.
    let trusted = config::load(&sources(true)).unwrap();
    let (manifests, errors) = manifests_for(&trusted, &config_dir);
    assert!(errors.is_empty(), "{errors:?}");
    let names: Vec<&str> = manifests.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, vec!["commit_msg"]);
}

#[tokio::test]
async fn user_tools_dir_is_loaded_without_a_repo() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join("config");
    manifest(&config_dir.join("tools"), "commit_msg", COMMIT_MSG);
    let (manifests, errors) = manifests_for(&Resolved::default(), &config_dir);
    assert!(errors.is_empty(), "{errors:?}");
    let got: Vec<Manifest> = manifests;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "commit_msg");
}

#[tokio::test]
async fn requests_carry_the_repo_dir_including_agent_steps() {
    let dir = repo();
    let fake = Fake::new(vec![text("an answer"), text("explored"), text("explored")]);
    let server = TurbidMcp::new(
        fake.clone(),
        resolved(),
        None,
        dir.path().to_path_buf(),
        None,
    )
    .with_repo_dir(dir.path());
    let client = connect(server).await;
    let r = call(&client, "local_ask", json!({"prompt": "why?"})).await;
    assert_ne!(r.is_error, Some(true), "{}", result_text(&r));
    let r = call(&client, "local_explore", json!({"question": "where?"})).await;
    assert_ne!(r.is_error, Some(true), "{}", result_text(&r));
    let want = dir.path().display().to_string();
    let reqs = fake.requests();
    // ask, then explore: an answer and the one look-before-answering retry
    assert_eq!(reqs.len(), 3);
    for req in reqs {
        assert_eq!(req.repo_dir.as_deref(), Some(want.as_str()));
    }
}

#[tokio::test]
async fn file_tools_are_refused_outside_a_project() {
    let fake = Fake::new(vec![text("never")]);
    let server =
        TurbidMcp::new(fake.clone(), resolved(), None, "/".into(), None).without_file_tools();
    let client = connect(server).await;
    for (tool, args) in [
        ("local_summarize", json!({"path": "etc/passwd"})),
        ("local_explore", json!({"question": "what is here?"})),
        ("local_review", json!({"paths": ["etc/passwd"]})),
    ] {
        let r = call(&client, tool, args).await;
        assert_eq!(r.is_error, Some(true), "{tool}");
        let t = result_text(&r);
        assert!(
            t.contains("start Claude Code inside a project"),
            "{tool}: {t}"
        );
    }
    // Tools that read no files still work.
    let fake2 = Fake::new(vec![text("fine")]);
    let server = TurbidMcp::new(fake2, resolved(), None, "/".into(), None).without_file_tools();
    let client = connect(server).await;
    let r = call(&client, "local_ask", json!({"prompt": "hi"})).await;
    assert_ne!(r.is_error, Some(true), "{}", result_text(&r));
    assert!(fake.requests().is_empty());
}

#[test]
fn sandbox_root_is_the_repo_root_found_upwards() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let sub = repo.join("src/deep");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    assert_eq!(turbid_mcp::sandbox_root(&sub, None), (repo.clone(), true));
    assert_eq!(turbid_mcp::sandbox_root(&repo, None), (repo.clone(), true));

    // A .turbid.toml marks a root too, and the nearest marker wins.
    let inner = repo.join("pkg");
    fs::create_dir_all(inner.join("x")).unwrap();
    fs::write(inner.join(".turbid.toml"), "").unwrap();
    assert_eq!(
        turbid_mcp::sandbox_root(&inner.join("x"), None),
        (inner.clone(), true)
    );

    // No marker: the cwd, with files allowed unless it is $HOME or /.
    let loose = dir.path().join("loose");
    fs::create_dir_all(&loose).unwrap();
    assert_eq!(
        turbid_mcp::sandbox_root(&loose, Some(dir.path())),
        (loose.clone(), true)
    );
    assert_eq!(
        turbid_mcp::sandbox_root(&loose, Some(&loose)),
        (loose.clone(), false)
    );
    assert_eq!(
        turbid_mcp::sandbox_root(Path::new("/"), None),
        (Path::new("/").to_path_buf(), false)
    );
}

/// Records requests and answers each with one screenshot.
#[derive(Default)]
struct FakeBrowser(Mutex<Vec<turbid_core::protocol::BrowseRequest>>);

#[async_trait::async_trait]
impl turbid_mcp::browse::Browser for FakeBrowser {
    async fn browse(
        &self,
        req: turbid_core::protocol::BrowseRequest,
    ) -> anyhow::Result<turbid_core::protocol::BrowseReply> {
        self.0.lock().unwrap().push(req);
        Ok(turbid_core::protocol::BrowseReply {
            text: "done".into(),
            url: Some("https://a.test/".into()),
            images: vec!["AAAA".into()],
        })
    }
}

#[tokio::test]
async fn browse_is_offered_only_with_navigate_on() {
    for on in [false, true] {
        let dir = repo();
        let mut r = resolved();
        r.config.features.navigate = on;
        let browser = Arc::new(FakeBrowser::default());
        let server = TurbidMcp::new(Fake::new(vec![]), r, None, dir.path().to_path_buf(), None)
            .with_browser(browser.clone());
        let (a, b) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move { server.serve(a).await.unwrap().waiting().await });
        let client = ().serve(b).await.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.iter().any(|t| t.name == "browse"), on);
        let Value::Object(args) = json!({"steps": ["open a.test", "shot"], "tab": 3}) else {
            unreachable!()
        };
        let out = client
            .call_tool(CallToolRequestParams::new("browse").with_arguments(args))
            .await
            .unwrap();
        assert_eq!(out.is_error, Some(!on));
        let seen = browser.0.lock().unwrap().clone();
        assert_eq!(seen.len(), usize::from(on));
        if on {
            assert_eq!(out.content.len(), 2, "{out:?}");
            assert_eq!(seen[0].tab, Some(3));
            assert_eq!(seen[0].steps, ["open a.test", "shot"]);
        }
    }
}

#[tokio::test]
async fn local_browse_returns_the_answer_and_its_pages_and_stays_on_this_machine() {
    // (backend url, allow_remote_backend, whether it runs)
    for (url, allow, runs) in [
        ("http://127.0.0.1:11434", false, true),
        ("http://10.0.0.9:11434", false, false),
        ("http://10.0.0.9:11434", true, true),
    ] {
        let dir = repo();
        let mut r = resolved();
        r.config.features.navigate = true;
        r.config.navigate.allow_remote_backend = allow;
        r.config.backends.get_mut("qwen").unwrap().url = url.into();
        let fake = Fake::new(vec![
            tool_use("1", "browse", json!({"steps": ["open a.test"]})),
            text("It costs $19."),
        ]);
        let browser = Arc::new(FakeBrowser::default());
        let server = TurbidMcp::new(fake.clone(), r, None, dir.path().to_path_buf(), None)
            .with_browser(browser.clone());
        let (a, b) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move { server.serve(a).await.unwrap().waiting().await });
        let client = ().serve(b).await.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.iter().any(|t| t.name == "local_browse"), runs);
        let Value::Object(args) = json!({"task": "find the price"}) else {
            unreachable!()
        };
        let out = client
            .call_tool(CallToolRequestParams::new("local_browse").with_arguments(args))
            .await
            .unwrap();
        let shown = format!("{:?}", out.content);
        assert_eq!(out.is_error, Some(!runs), "{url} {allow}: {shown}");
        assert_eq!(browser.0.lock().unwrap().len(), usize::from(runs));
        if runs {
            assert!(
                shown.contains("It costs $19.") && shown.contains("pages: https://a.test/"),
                "{shown}"
            );
            // It gets the browser and nothing that reads this machine.
            let tools = fake.requests()[0].body["tools"].as_array().unwrap().len();
            assert_eq!(tools, 1);
        } else {
            assert!(shown.contains("allow_remote_backend"), "{shown}");
        }
    }
}
