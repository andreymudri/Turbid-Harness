//! The `qe` adapter against a real qe server (`qe --listen`): one plain answer and one
//! forced tool call, both through the OpenAI translation. Needs qe and its GPU, so it is
//! ignored by default; run it with
//! `QE_URL=http://127.0.0.1:8090 cargo test -p turbid-backends --test qe_real -- --ignored --nocapture`.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use turbid_backends::backend::Backend as _;
use turbid_backends::openai::{Flavor, OpenAiBackend};

fn backend() -> Option<OpenAiBackend> {
    let url = std::env::var("QE_URL").ok()?;
    Some(OpenAiBackend::new("qe", Flavor::Qe, &url, None, None, 1, None).unwrap())
}

#[tokio::test]
#[ignore = "needs a running qe; set QE_URL"]
async fn qe_answers_plain_text() {
    let Some(b) = backend() else {
        eprintln!("QE_URL is not set; skipping");
        return;
    };
    assert!(b.health().await.unwrap().ok, "qe is not healthy");
    let m = b
        .messages(json!({
            "max_tokens": 32,
            "temperature": 0,
            "messages": [{"role": "user", "content": "Say the word ready and nothing else."}]
        }))
        .await
        .unwrap();
    let text = m["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.to_lowercase().contains("ready"), "{m}");
    assert!(m["usage"]["output_tokens"].as_u64().unwrap_or(0) > 0, "{m}");
}

#[tokio::test]
#[ignore = "needs a running qe; set QE_URL"]
async fn qe_makes_a_forced_tool_call() {
    let Some(b) = backend() else {
        eprintln!("QE_URL is not set; skipping");
        return;
    };
    let m = b
        .messages(json!({
            "max_tokens": 128,
            "temperature": 0,
            "tools": [{
                "name": "read_file",
                "description": "Read a file from the repository",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
            }],
            "tool_choice": {"type": "tool", "name": "read_file"},
            "messages": [{"role": "user", "content": "Read README.md"}]
        }))
        .await
        .unwrap();
    assert_eq!(m["stop_reason"], "tool_use", "{m}");
    let call = m["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "tool_use")
        .unwrap_or_else(|| panic!("no tool_use block: {m}"));
    assert_eq!(call["name"], "read_file");
    assert!(call["input"]["path"].is_string(), "{call}");
    let _: &Value = &call["id"];
}
