//! The window Ollama serves stays put across a load by Turbid and a following
//! `/v1/messages` request: Turbid's load sends no `num_ctx`, so the model is loaded at the
//! server's own window (the Modelfile's `PARAMETER num_ctx`, else `OLLAMA_CONTEXT_LENGTH`,
//! else Ollama's default) and the Messages request does not reload it smaller. With
//! `TURBID_E2E_EXPECT_CONTEXT` set, the served window must also equal it, which is how CI
//! checks both the `OLLAMA_CONTEXT_LENGTH` and the Modelfile setups. Needs a real Ollama, so
//! it is ignored by default; run it with
//! `cargo test -p turbid-backends --test ollama_served_context -- --ignored --nocapture`.

use serde_json::json;
use turbid_backends::backend::Backend as _;
use turbid_backends::ollama::OllamaBackend;

#[tokio::test]
#[ignore = "needs a real Ollama; run in CI e2e-ollama"]
async fn the_served_window_survives_a_load_and_a_v1_messages_request() {
    let url = std::env::var("TURBID_E2E_OLLAMA_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned());
    let model = std::env::var("TURBID_E2E_MODEL").unwrap_or_else(|_| "qwen3:0.6b".to_owned());
    let expect: Option<u32> = std::env::var("TURBID_E2E_EXPECT_CONTEXT")
        .ok()
        .map(|v| v.parse().expect("TURBID_E2E_EXPECT_CONTEXT is a number"));
    // A configured context of 8192 must not leak into the load as num_ctx.
    let b = OllamaBackend::new("e2e", &url, Some(model), Some(8192), 1).unwrap();
    b.unload().await.ok();
    b.load(None).await.unwrap();
    let at_load = b.served_context().await.unwrap();
    assert!(
        at_load.is_some(),
        "Ollama reported no served context after load"
    );
    b.messages(json!({
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "ok"}]
    }))
    .await
    .unwrap();
    let after = b.served_context().await.unwrap();
    println!("served at load: {at_load:?}; after /v1/messages: {after:?}; expected: {expect:?}");
    assert_eq!(
        at_load, after,
        "the served window changed after a /v1/messages request"
    );
    if let Some(expect) = expect {
        assert_eq!(
            after,
            Some(expect),
            "the served window is not the one configured on the server"
        );
    }
}
