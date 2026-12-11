//! Whether a `num_ctx` passed when Ollama loads a model survives a following `/v1/messages`
//! request: prints the served context after `load` and after one Messages request. Needs a
//! real Ollama, so it is ignored by default; run it with
//! `cargo test -p turbid-backends --test ollama_served_context -- --ignored --nocapture`.

use serde_json::json;
use turbid_backends::backend::Backend as _;
use turbid_backends::ollama::OllamaBackend;

#[tokio::test]
#[ignore = "needs a real Ollama; run in CI e2e-ollama"]
async fn num_ctx_at_load_versus_after_v1_messages() {
    let url = std::env::var("TURBID_E2E_OLLAMA_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned());
    let model = std::env::var("TURBID_E2E_MODEL").unwrap_or_else(|_| "qwen3:0.6b".to_owned());
    let b = OllamaBackend::new("e2e", &url, Some(model), Some(8192), 1).unwrap();
    b.load(None).await.unwrap();
    let a = b.served_context().await.unwrap();
    assert!(a.is_some(), "Ollama reported no served context after load");
    b.messages(json!({
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "ok"}]
    }))
    .await
    .unwrap();
    let after = b.served_context().await.unwrap();
    println!("num_ctx at load: {a:?}; after /v1/messages: {after:?}");
}
