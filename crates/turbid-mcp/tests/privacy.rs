//! Privacy routing in the MCP server (ADR-019): with `features.privacy_routing` on, tools do
//! not hand local-only files or vault notes back to Claude verbatim, and what the local agents
//! read from them is fingerprinted for the proxy.

// Test helpers outside `#[test]` fns panic on purpose when a fixture is broken.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::sync::{Arc, Mutex};
use turbid_agents::PrivacyGuard;
use turbid_core::config::{BackendConfig, BackendKind, Resolved};
use turbid_core::privacy::FingerprintStore;
use turbid_core::protocol::{InferRequest, InferResponse, Inference};
use turbid_mcp::server::TurbidMcp;
use turbid_mcp::vault::{DirectVault, Vault};

const SECRET: &str = "The production database password is rotated every Thursday by the \
    platform team and stored in the hardware module next to the signing keys for the \
    payments service, which only two people may open.";

const PLAN: &str = "Acquisition plan for the northern warehouse: we offer four million in \
    cash, close before the end of March and keep every current employee on the payroll.";

const TAGGED: &str = "---\ntitle: Salaries\ntags: [finance, secret]\n---\n\nEveryone on the \
    platform team gets the same raise this year and the numbers are in the attached sheet \
    that nobody outside payroll may read.\n";

const PUBLIC: &str = "# Tokio\n\nTokio is the async runtime we use for every service in this \
    repository, and the warehouse plan does not mention it at all.\n";

/// Returns scripted Anthropic responses in order and records requests.
#[derive(Default)]
struct Fake {
    replies: Mutex<VecDeque<Value>>,
    seen: Mutex<Vec<InferRequest>>,
}

impl Fake {
    fn new(replies: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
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
        let body = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("script ran out"))?;
        Ok(InferResponse {
            body,
            trace_id: format!("t{n}"),
            truncated: false,
        })
    }
}

fn text(t: &str) -> Value {
    json!({
        "role": "assistant",
        "content": [{"type": "text", "text": t}],
        "stop_reason": "end_turn"
    })
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({
        "role": "assistant",
        "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
        "stop_reason": "tool_use"
    })
}

const LABELS: &[&str] = &["secrets/**", "vault:private/**", "tag:secret"];

fn resolved(privacy_routing: bool, allow_summaries: bool) -> Resolved {
    let mut r = Resolved::default();
    r.config.backends.insert(
        "qwen".into(),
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
        },
    );
    r.config.features.privacy_routing = privacy_routing;
    r.config.privacy.local_only = LABELS.iter().map(|s| (*s).to_owned()).collect();
    r.config.privacy.allow_summaries = allow_summaries;
    r
}

struct Fixture {
    repo: tempfile::TempDir,
    vault: tempfile::TempDir,
    _data: tempfile::TempDir,
    guard: Arc<PrivacyGuard>,
}

fn fixture() -> Fixture {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("secrets")).unwrap();
    fs::create_dir_all(repo.path().join("src")).unwrap();
    fs::write(repo.path().join("secrets/db.md"), format!("{SECRET}\n")).unwrap();
    fs::write(
        repo.path().join("src/main.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .unwrap();
    let vault = tempfile::tempdir().unwrap();
    fs::create_dir_all(vault.path().join("private")).unwrap();
    fs::write(vault.path().join("private/plan.md"), format!("{PLAN}\n")).unwrap();
    fs::write(vault.path().join("salaries.md"), TAGGED).unwrap();
    fs::write(vault.path().join("public.md"), PUBLIC).unwrap();
    let data = tempfile::tempdir().unwrap();
    let store = FingerprintStore::open(&data.path().join("fingerprints.db")).unwrap();
    let labels = LABELS.iter().map(|s| (*s).to_owned()).collect();
    let guard = Arc::new(PrivacyGuard::new(labels, store));
    Fixture {
        repo,
        vault,
        _data: data,
        guard,
    }
}

fn server(f: &Fixture, inference: Arc<Fake>, resolved: Resolved) -> TurbidMcp {
    TurbidMcp::new(
        inference,
        resolved,
        Some(Arc::new(Vault::Direct(DirectVault::new(f.vault.path())))),
        f.repo.path().to_path_buf(),
        None,
    )
    .with_privacy(Some(f.guard.clone()))
}

async fn connect(server: TurbidMcp) -> RunningService<RoleClient, ()> {
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    ().serve(client_io).await.unwrap()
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

fn assert_withheld(out: &str, source: &str) {
    assert!(
        out.starts_with(&format!(
            "this answer used local-only files ({source}) and stays on this machine; ask the user to read it locally"
        )),
        "{out}"
    );
}

#[tokio::test]
async fn an_agent_answer_quoting_a_local_only_file_is_withheld() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
        text(&format!("The file says: {SECRET}")),
    ]);
    let client = connect(server(&f, fake.clone(), resolved(true, false))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "db password?"}),
    )
    .await;
    let out = result_text(&r);
    assert_eq!(r.is_error, Some(false), "{out}");
    assert_withheld(&out, "secrets/db.md");
    assert!(!out.contains("Thursday"), "{out}");
    // The agent's read recorded the file, so the proxy can recognise it later.
    assert_eq!(
        f.guard.store().contains(SECRET).unwrap().as_deref(),
        Some("secrets/db.md")
    );
}

#[tokio::test]
async fn an_agent_answer_after_reading_a_local_only_file_is_withheld_without_quoting() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
        text("the password rotates weekly; see secrets/db.md:1"),
    ]);
    let client = connect(server(&f, fake, resolved(true, false))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "db password?"}),
    )
    .await;
    let out = result_text(&r);
    assert_eq!(r.is_error, Some(false), "{out}");
    assert_withheld(&out, "secrets/db.md");
    assert!(!out.contains("rotates weekly"), "{out}");
}

#[tokio::test]
async fn with_allow_summaries_an_agent_answer_that_does_not_quote_passes_through() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
        text("the password rotates weekly; see secrets/db.md:1"),
    ]);
    let client = connect(server(&f, fake, resolved(true, true))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "db password?"}),
    )
    .await;
    let out = result_text(&r);
    assert!(
        out.starts_with("the password rotates weekly; see secrets/db.md:1"),
        "{out}"
    );
}

#[tokio::test]
async fn a_short_local_only_secret_echoed_by_an_agent_is_withheld() {
    let f = fixture();
    fs::write(
        f.repo.path().join("secrets/prod.env"),
        "DB_PASSWORD=hunter2-prod-Xk29 owner=payments team\n",
    )
    .unwrap();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/prod.env"})),
        text("it is DB_PASSWORD=hunter2-prod-Xk29"),
    ]);
    // allow_summaries on: only the quote itself keeps the answer back.
    let client = connect(server(&f, fake, resolved(true, true))).await;
    let r = call(&client, "local_explore", json!({"question": "db?"})).await;
    let out = result_text(&r);
    assert_withheld(&out, "secrets/prod.env");
    assert!(!out.contains("hunter2"), "{out}");
}

#[tokio::test]
async fn with_privacy_routing_off_nothing_is_withheld_or_recorded() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
        text(&format!("The file says: {SECRET}")),
    ]);
    let client = connect(server(&f, fake, resolved(false, false))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "db password?"}),
    )
    .await;
    let out = result_text(&r);
    assert!(out.contains("Thursday"), "{out}");
    assert_eq!(f.guard.store().contains(SECRET).unwrap(), None);

    let r = call(
        &client,
        "vault_get_note",
        json!({"path": "private/plan.md"}),
    )
    .await;
    assert!(result_text(&r).contains("four million"));
}

#[tokio::test]
async fn summarizing_a_local_only_file_withholds_the_summary_by_default() {
    let f = fixture();
    let fake = Fake::new(vec![text("rotated weekly by the platform team")]);
    let client = connect(server(&f, fake.clone(), resolved(true, false))).await;
    let r = call(&client, "local_summarize", json!({"path": "secrets/db.md"})).await;
    let out = result_text(&r);
    assert_eq!(r.is_error, Some(false), "{out}");
    assert_withheld(&out, "secrets/db.md");
    assert!(!out.contains("rotated weekly"), "{out}");
    assert!(
        fake.requests().is_empty(),
        "no summary is computed to be thrown away"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn summarizing_a_local_only_file_by_another_path_is_withheld_too() {
    let f = fixture();
    std::os::unix::fs::symlink(
        f.repo.path().join("secrets/db.md"),
        f.repo.path().join("src/notes.md"),
    )
    .unwrap();
    let absolute = f.repo.path().join("secrets/db.md").display().to_string();
    for path in [
        "src/../secrets/db.md",
        "./secrets/db.md",
        &absolute,
        "src/notes.md",
    ] {
        let fake = Fake::new(vec![text("rotated weekly by the platform team")]);
        let client = connect(server(&f, fake.clone(), resolved(true, false))).await;
        let r = call(&client, "local_summarize", json!({"path": path})).await;
        let out = result_text(&r);
        assert_eq!(r.is_error, Some(false), "{path}: {out}");
        assert_withheld(&out, "secrets/db.md");
        assert!(!out.contains("rotated weekly"), "{path}: {out}");
        assert!(fake.requests().is_empty(), "{path}");
    }
}

#[tokio::test]
async fn allow_summaries_returns_the_summary_with_the_notice() {
    let f = fixture();
    let fake = Fake::new(vec![text("rotated weekly by the platform team")]);
    let client = connect(server(&f, fake.clone(), resolved(true, true))).await;
    let r = call(&client, "local_summarize", json!({"path": "secrets/db.md"})).await;
    let out = result_text(&r);
    assert_withheld(&out, "secrets/db.md");
    assert!(
        out.ends_with("rotated weekly by the platform team"),
        "{out}"
    );
    assert_eq!(fake.requests().len(), 1);
    assert_eq!(
        f.guard.store().contains(SECRET).unwrap().as_deref(),
        Some("secrets/db.md")
    );
}

#[tokio::test]
async fn an_allowed_summary_that_quotes_the_file_is_still_withheld() {
    let f = fixture();
    let fake = Fake::new(vec![text(SECRET)]);
    let client = connect(server(&f, fake, resolved(true, true))).await;
    let r = call(&client, "local_summarize", json!({"path": "secrets/db.md"})).await;
    let out = result_text(&r);
    assert_withheld(&out, "secrets/db.md");
    assert!(!out.contains("Thursday"), "{out}");
}

#[tokio::test]
async fn summarizing_fingerprinted_text_is_treated_like_the_file() {
    let f = fixture();
    f.guard.store().record("secrets/db.md", SECRET).unwrap();
    let fake = Fake::new(vec![text("rotated weekly")]);
    let client = connect(server(&f, fake.clone(), resolved(true, false))).await;
    let r = call(
        &client,
        "local_summarize",
        json!({"text": format!("summarise: {SECRET}")}),
    )
    .await;
    assert_withheld(&result_text(&r), "secrets/db.md");
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn summarizing_other_files_is_unchanged() {
    let f = fixture();
    let fake = Fake::new(vec![text("prints hi")]);
    let client = connect(server(&f, fake, resolved(true, false))).await;
    let r = call(&client, "local_summarize", json!({"path": "src/main.rs"})).await;
    assert_eq!(result_text(&r), "prints hi");
}

#[tokio::test]
async fn local_ask_answers_echoing_fingerprinted_content_are_withheld() {
    let f = fixture();
    f.guard.store().record("secrets/db.md", SECRET).unwrap();
    let fake = Fake::new(vec![text(SECRET), text("an unrelated answer")]);
    let client = connect(server(&f, fake, resolved(true, false))).await;
    let r = call(
        &client,
        "local_ask",
        json!({"prompt": "what rotates on Thursday?"}),
    )
    .await;
    assert_withheld(&result_text(&r), "secrets/db.md");
    let r = call(&client, "local_ask", json!({"prompt": "anything else?"})).await;
    assert_eq!(result_text(&r), "an unrelated answer");
}

#[tokio::test]
async fn vault_notes_matching_a_label_are_withheld_and_recorded() {
    let f = fixture();
    let client = connect(server(&f, Fake::new(vec![]), resolved(true, false))).await;

    let r = call(
        &client,
        "vault_get_note",
        json!({"path": "private/plan.md"}),
    )
    .await;
    let out = result_text(&r);
    assert_eq!(r.is_error, Some(false), "{out}");
    assert_withheld(&out, "vault:private/plan.md");
    assert!(!out.contains("four million"), "{out}");
    assert_eq!(
        f.guard.store().contains(PLAN).unwrap().as_deref(),
        Some("vault:private/plan.md")
    );

    let r = call(&client, "vault_get_note", json!({"path": "salaries.md"})).await;
    let out = result_text(&r);
    assert_withheld(&out, "vault:salaries.md");
    assert!(!out.contains("raise"), "{out}");

    let r = call(&client, "vault_get_note", json!({"path": "public.md"})).await;
    assert_eq!(result_text(&r), PUBLIC);
}

#[tokio::test]
async fn vault_search_lists_local_only_hits_by_path_only() {
    let f = fixture();
    let client = connect(server(&f, Fake::new(vec![]), resolved(true, false))).await;
    let r = call(
        &client,
        "vault_search",
        json!({"query": "warehouse platform team"}),
    )
    .await;
    let out = result_text(&r);
    assert_eq!(r.is_error, Some(false), "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines.contains(&"private/plan.md: local-only"), "{out}");
    assert!(lines.contains(&"salaries.md: local-only"), "{out}");
    assert!(
        lines.iter().any(|l| l.starts_with("public.md:3: ")),
        "{out}"
    );
    assert!(!out.contains("four million"), "{out}");
    assert!(!out.contains("raise"), "{out}");
    assert!(!out.contains("payroll"), "{out}");
}

#[tokio::test]
async fn the_agents_vault_search_records_local_only_notes() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "vault_search", json!({"query": "warehouse"})),
        text("nothing to report"),
    ]);
    let client = connect(server(&f, fake.clone(), resolved(true, false))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "warehouse plan?"}),
    )
    .await;
    // The run saw a local-only note, so its answer stays here (allow_summaries is off).
    assert_withheld(&result_text(&r), "vault:private/plan.md");
    // The local model saw the hit (it stays on this machine) ...
    let reqs = fake.requests();
    let result = &reqs[1].body["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("private/plan.md"),
        "{result}"
    );
    // ... and the note is fingerprinted for the proxy.
    assert_eq!(
        f.guard.store().contains(PLAN).unwrap().as_deref(),
        Some("vault:private/plan.md")
    );
}

#[tokio::test]
async fn a_layer_that_turned_privacy_on_keeps_screening_after_a_later_layer_turns_it_off() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
        text(&format!("The file says: {SECRET}")),
    ]);
    // The user file turned privacy routing on and a repo file turned it off again.
    let mut r = resolved(false, false);
    r.privacy_routing_any = true;
    let client = connect(server(&f, fake, r)).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "db password?"}),
    )
    .await;
    let out = result_text(&r);
    assert_withheld(&out, "secrets/db.md");
    assert!(!out.contains("Thursday"), "{out}");
}

#[tokio::test]
async fn local_ask_is_not_grounded_on_local_only_notes() {
    let f = fixture();
    let fake = Fake::new(vec![text("no idea")]);
    let client = connect(server(&f, fake.clone(), resolved(true, false))).await;
    let r = call(
        &client,
        "local_ask",
        json!({"prompt": "what is the warehouse acquisition plan?"}),
    )
    .await;
    assert_eq!(result_text(&r), "no idea");
    let sent = fake.requests()[0].body.to_string();
    assert!(!sent.contains("four million"), "{sent}");
    assert!(!sent.contains("private/plan.md"), "{sent}");
    assert!(sent.contains("public.md"), "{sent}");
}

#[tokio::test]
async fn local_ask_is_grounded_on_local_only_notes_with_allow_summaries() {
    let f = fixture();
    let fake = Fake::new(vec![text("there is a plan for the warehouse")]);
    let client = connect(server(&f, fake.clone(), resolved(true, true))).await;
    let r = call(
        &client,
        "local_ask",
        json!({"prompt": "what is the warehouse acquisition plan?"}),
    )
    .await;
    assert_eq!(result_text(&r), "there is a plan for the warehouse");
    assert!(
        fake.requests()[0]
            .body
            .to_string()
            .contains("private/plan.md")
    );
}

/// `resolved`, with the backend running on Ollama's cloud.
fn resolved_cloud(allow_summaries: bool) -> Resolved {
    let mut r = resolved(true, allow_summaries);
    if let Some(b) = r.config.backends.get_mut("qwen") {
        b.model = Some("gpt-oss:cloud".into());
    }
    r
}

#[tokio::test]
async fn an_agent_on_a_cloud_model_never_reads_local_only_files() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use("tu_1", "read", json!({"path": "secrets/db.md"})),
        text("could not read it"),
    ]);
    let client = connect(server(&f, fake.clone(), resolved_cloud(true))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "db password?"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", result_text(&r));
    let sent: String = fake.requests().iter().map(|q| q.body.to_string()).collect();
    assert!(!sent.contains("Thursday"), "{sent}");
    assert!(
        sent.contains("local-only and the model runs on an Ollama cloud model"),
        "{sent}"
    );
}

#[tokio::test]
async fn an_agents_vault_search_on_a_cloud_model_leaves_local_only_notes_out() {
    let f = fixture();
    let fake = Fake::new(vec![
        tool_use(
            "tu_1",
            "vault_search",
            json!({"query": "warehouse platform team"}),
        ),
        text("nothing to report"),
    ]);
    let client = connect(server(&f, fake.clone(), resolved_cloud(false))).await;
    let r = call(
        &client,
        "local_explore",
        json!({"question": "warehouse plan?"}),
    )
    .await;
    let out = result_text(&r);
    assert!(out.starts_with("nothing to report"), "{out}");
    let reqs = fake.requests();
    let result =
        reqs[1].body["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
    assert!(!result.contains("private/plan.md"), "{result}");
    assert!(!result.contains("four million"), "{result}");
    assert!(result.contains("public.md"), "{result}");
    assert!(
        result.contains("local-only notes left out: the model runs on an Ollama cloud model"),
        "{result}"
    );
}

#[tokio::test]
async fn summaries_of_local_only_files_never_go_to_a_cloud_model() {
    let f = fixture();
    let fake = Fake::new(vec![]);
    // Even with allow_summaries on: the file itself would leave the machine.
    let client = connect(server(&f, fake.clone(), resolved_cloud(true))).await;
    let r = call(&client, "local_summarize", json!({"path": "secrets/db.md"})).await;
    assert_withheld(&result_text(&r), "secrets/db.md");
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn local_ask_on_a_cloud_model_is_never_grounded_on_local_only_notes() {
    let f = fixture();
    let fake = Fake::new(vec![text("no idea")]);
    let client = connect(server(&f, fake.clone(), resolved_cloud(true))).await;
    let r = call(
        &client,
        "local_ask",
        json!({"prompt": "what is the warehouse acquisition plan?"}),
    )
    .await;
    assert_eq!(result_text(&r), "no idea");
    let sent = fake.requests()[0].body.to_string();
    assert!(!sent.contains("private/plan.md"), "{sent}");
}
