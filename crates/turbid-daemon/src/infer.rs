//! One local inference: schedule, call the backend, trace (metadata only), report.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use turbid_backends::backend::BackendError;
use turbid_backends::scheduler::SchedError;
use turbid_core::incident::{IncidentKind, redact, safe_name};
use turbid_core::protocol::{
    Event, InferRequest, InferResponse, RpcError, RpcErrorCode, TraceRecord, Verdict,
};

use crate::state::{Shared, lock, now_ms, read, server_key};

/// What a request gets while `features.local_agents` is off.
const LOCAL_OFF: &str = "local models are paused (turned off with `p` or `turbid feature local_agents off`); do this step yourself";

/// Top-level fields of an Anthropic Messages response that the adapters understand.
const KNOWN_RESPONSE_FIELDS: &[&str] = &[
    "id",
    "type",
    "role",
    "model",
    "content",
    "stop_reason",
    "stop_sequence",
    "usage",
    "container",
];

/// How much of a backend error body goes into an incident fixture.
const ERROR_BODY_CHARS: usize = 500;

fn rpc_error(code: RpcErrorCode, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
    }
}

/// The prompt limit [`infer`] enforces for `name`: the smaller of its configured `context`
/// and, with `features.served_context`, the context its server serves (read now when no
/// fresh value is known; a miss is not cached). `None` for an unknown or disabled backend, or when neither is known.
pub(crate) async fn context_limit(
    shared: &Arc<Shared>,
    name: &str,
    repo_dir: Option<&str>,
) -> Option<u32> {
    let resolved = shared.config_for(repo_dir).ok()?;
    let config = &resolved.config;
    let cfg = config.backends.get(name).filter(|b| b.enabled);
    let backend = if shared.injected {
        read(&shared.backends).get(name).cloned()?
    } else {
        shared.instance(name, cfg?).ok()?
    };
    let served = if config.features.served_context {
        shared.served.peek(name, backend.as_ref()).await
    } else {
        None
    };
    crate::served_ctx::effective_limit(cfg.and_then(|b| b.context), served)
}

pub(crate) async fn infer(
    shared: &Arc<Shared>,
    req: InferRequest,
    client: &str,
) -> Result<InferResponse, RpcError> {
    let started = Instant::now();
    let name = req.backend.clone();
    let resolved = shared
        .config_for(req.repo_dir.as_deref())
        .map_err(|e| {
            rpc_error(
                RpcErrorCode::BadRequest,
                format!(
                    "could not load the turbid config for this repo ({e:#}); run `turbid config check` there"
                ),
            )
        })?;
    let config = &resolved.config;
    if !config.features.local_agents {
        record_trace(
            shared,
            &req,
            client,
            started,
            None,
            Verdict::Paused,
            Some("features.local_agents is off".into()),
        );
        return Err(rpc_error(RpcErrorCode::Paused, LOCAL_OFF));
    }
    let backend_cfg = config.backends.get(&name);
    if backend_cfg.is_some_and(|b| !b.enabled) {
        return Err(rpc_error(
            RpcErrorCode::BackendUnavailable,
            format!("backend {name} is disabled; enable it in the turbid config"),
        ));
    }
    let unknown = || {
        rpc_error(
            RpcErrorCode::UnknownBackend,
            format!("no backend named {name}; check `backends` in the turbid config"),
        )
    };
    let backend = if shared.injected {
        read(&shared.backends)
            .get(&name)
            .cloned()
            .ok_or_else(unknown)?
    } else {
        let cfg = backend_cfg.ok_or_else(unknown)?;
        shared.instance(&name, cfg).map_err(|e| {
            rpc_error(
                RpcErrorCode::BackendUnavailable,
                format!("backend {name} could not be started: {e}"),
            )
        })?
    };
    // A prompt that cannot fit the backend's context fails up front, instead of being cut
    // by the server without a word.
    let configured = backend_cfg.and_then(|b| b.context);
    let served_on = config.features.served_context;
    let served = if served_on {
        shared.served.last_known(&name).0
    } else {
        None
    };
    let est = crate::proxy::estimate_tokens(&req.body);
    if let Some(limit) = crate::served_ctx::effective_limit(configured, served)
        && est > u64::from(limit)
    {
        record_trace(
            shared,
            &req,
            client,
            started,
            None,
            Verdict::Failed,
            Some(format!(
                "prompt of about {est} tokens over the {limit}-token context"
            )),
        );
        return Err(rpc_error(
            RpcErrorCode::BadRequest,
            format!(
                "the prompt is about {est} tokens, more than the {limit}-token context of {name}; send less"
            ),
        ));
    }
    let key = server_key(shared.injected, &name, backend_cfg);
    let slots = backend_cfg.map_or_else(|| backend.capabilities().slots, |b| b.slots);

    let on_machine = backend_cfg.is_none_or(turbid_core::config::BackendConfig::on_this_machine);
    let scheduler = shared.scheduler(&key, slots, on_machine);
    let permit = match scheduler
        .acquire(req.priority, req.session.as_deref())
        .await
    {
        Ok(p) => p,
        Err(SchedError::Paused(reason)) => {
            let message = format!("local work is paused: {reason}");
            record_trace(
                shared,
                &req,
                client,
                started,
                None,
                Verdict::Paused,
                Some(reason),
            );
            return Err(rpc_error(RpcErrorCode::Paused, message));
        }
    };

    let request_body = req.body.clone();
    let result = backend.messages(req.body.clone()).await;
    drop(permit);

    match result {
        Ok(body) => {
            check_unknown_fields(shared, &body);
            let usage = usage(&body);
            let id = record_trace(
                shared,
                &req,
                client,
                started,
                Some(usage),
                Verdict::Ok,
                None,
            );
            let prompt_tokens = usage.0;
            let truncated = prompt_tokens > 0
                && crate::served_ctx::truncation_suspected(prompt_tokens, served, est);
            if truncated {
                shared.served.invalidate(&name);
                shared.record_incident_traced(
                    IncidentKind::ContextTruncated,
                    &format!("{name} context_truncated"),
                    &format!(
                        "local model {name}: a local server cut a prompt to its served context"
                    ),
                    || {
                        Some(json!({
                            "estimate": est,
                            "input_tokens": prompt_tokens,
                            "served": served,
                            "configured": configured,
                        }))
                    },
                    Some(&id),
                );
            }
            Ok(InferResponse {
                body,
                trace_id: id,
                truncated,
            })
        }
        Err(err) => {
            let (code, detail) = match &err {
                BackendError::ContextExceeded { .. } => (RpcErrorCode::BadRequest, err.to_string()),
                BackendError::Status { status, .. } => (
                    RpcErrorCode::BackendUnavailable,
                    format!("backend returned {status}"),
                ),
                BackendError::Unreachable(_) => (
                    RpcErrorCode::BackendUnavailable,
                    "backend unreachable".into(),
                ),
                BackendError::Invalid(_) => {
                    (RpcErrorCode::BackendUnavailable, "invalid response".into())
                }
            };
            if !matches!(err, BackendError::ContextExceeded { .. }) {
                record_backend_incident(shared, &name, &err, &request_body);
            }
            record_trace(
                shared,
                &req,
                client,
                started,
                None,
                Verdict::Failed,
                Some(detail),
            );
            Err(rpc_error(code, err.to_string()))
        }
    }
}

/// `(input_tokens, output_tokens)` from the response's `usage`.
fn usage(body: &Value) -> (u32, u32) {
    let get = |k: &str| {
        body.get("usage")
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    (get("input_tokens"), get("output_tokens"))
}

/// Writes the trace row and broadcasts it; returns its id. Never includes body text.
fn record_trace(
    shared: &Arc<Shared>,
    req: &InferRequest,
    client: &str,
    started: Instant,
    usage: Option<(u32, u32)>,
    verdict: Verdict,
    detail: Option<String>,
) -> String {
    let (tokens_in, tokens_out) = usage.unwrap_or((0, 0));
    let pricing = read(&shared.resolved).config.pricing.clone();
    let cost_avoided_usd = f64::from(tokens_in) * pricing.reference_input_per_mtok / 1e6
        + f64::from(tokens_out) * pricing.reference_output_per_mtok / 1e6;
    let requester = req.origin.as_deref().unwrap_or(client);
    let record = TraceRecord {
        id: uuid::Uuid::new_v4().simple().to_string(),
        ts_ms: now_ms(),
        session: req.session.clone(),
        class: req.class,
        agent_type: None,
        origin: req.origin.clone(),
        target: format!("local:{}", req.backend),
        rule: None,
        reason: format!("requested by {requester}"),
        tokens_in,
        tokens_out,
        ttft_ms: None,
        duration_ms: u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX),
        verdict,
        detail,
        escalated_to: None,
        cost_avoided_usd,
        guard: None,
        signals: Default::default(),
    };
    if let Err(e) = lock(&shared.traces).insert(&record) {
        tracing::warn!(error = %e, "could not write a trace");
    }
    let id = record.id.clone();
    shared.broadcast(Event::Trace(record));
    id
}

/// An error body for an incident: it may quote the prompt, so only its redacted JSON shape
/// is kept, or its length when it is not JSON.
pub(crate) fn redacted_error(body: &str) -> Value {
    serde_json::from_str::<Value>(body).map_or_else(
        |_| json!(format!("<{} bytes, not JSON>", body.len())),
        |v| redact(&v),
    )
}

fn record_backend_incident(shared: &Shared, name: &str, err: &BackendError, request: &Value) {
    let (status, signature, error) = match err {
        // The server's body: it may echo the prompt.
        BackendError::Status { status, body } => (
            json!(status),
            format!("{name} {status}"),
            redacted_error(body),
        ),
        // Turbid's own messages.
        BackendError::Unreachable(m) => (
            Value::Null,
            format!("{name} unreachable"),
            json!(m.chars().take(ERROR_BODY_CHARS).collect::<String>()),
        ),
        BackendError::Invalid(m) => (
            Value::Null,
            format!("{name} invalid"),
            json!(m.chars().take(ERROR_BODY_CHARS).collect::<String>()),
        ),
        BackendError::ContextExceeded { .. } => (
            Value::Null,
            format!("{name} context"),
            json!(err.to_string()),
        ),
    };
    shared.record_incident_traced(
        IncidentKind::BackendError,
        &signature,
        &format!("backend {name} failed: {signature}"),
        || {
            Some(json!({
                "request": redact(request),
                "status": status,
                "error": error,
            }))
        },
        None,
    );
}

/// Records each unrecognized top-level response field once per daemon run.
fn check_unknown_fields(shared: &Shared, body: &Value) {
    let Some(obj) = body.as_object() else { return };
    for key in obj.keys() {
        if KNOWN_RESPONSE_FIELDS.contains(&key.as_str()) {
            continue;
        }
        if !lock(&shared.seen_unknown_fields).insert(key.clone()) {
            continue;
        }
        // The backend named this field: only a short plain name is shown.
        let shown = safe_name(key, "field");
        shared.record_incident(
            IncidentKind::UnknownField,
            &shown,
            &format!("backend response has an unknown field {shown}"),
            Some(redact(body)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_body_quoting_the_prompt_keeps_only_its_shape() {
        let secret = "the launch code is 7741 and it rotates on Thursdays";
        let shaped = redacted_error(&format!(
            r#"{{"error":{{"message":"bad prompt: {secret}","code":400}}}}"#
        ));
        let text = shaped.to_string();
        assert!(!text.contains("7741"), "{text}");
        assert!(text.contains("error"), "{text}");
        let plain = redacted_error(&format!("500 Internal: {secret}"));
        assert!(!plain.to_string().contains("7741"), "{plain}");
        assert!(plain.to_string().contains("bytes, not JSON"), "{plain}");
    }
}
