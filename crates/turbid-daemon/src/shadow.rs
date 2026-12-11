//! Shadow replay in the daemon (ADR-012): replay captured Claude-served requests against a
//! local target and score its answers against Claude's.
//!
//! A run takes the newest `n` captures of a class, sends each request body (non-streaming,
//! with the target's model) to the local target one at a time through its scheduler at
//! Background priority, guards the answer, scores it with [`turbid_core::shadow::agree`],
//! stores the [`ShadowRun`] in `<data_dir>/shadow_runs.json` and broadcasts
//! [`Event::ShadowFinished`]. A capture whose turn comes while the scheduler is paused is
//! skipped: it is not sent and not counted. Replays only go to the local target, never to
//! Anthropic.

use std::sync::Arc;

use serde_json::Value;
use turbid_backends::backend::BackendError;
use turbid_backends::scheduler::SchedError;
use turbid_core::config::BackendKind;
use turbid_core::guard::{self, GuardVerdict};
use turbid_core::protocol::{Event, RpcError, RpcErrorCode, ShadowRun, ShadowSample};
use turbid_core::shadow::{Capture, ShadowRunStore};
use turbid_core::types::{Priority, RequestClass, Target, TargetKind};

use crate::state::{InflightGuard, Shared, now_ms, read};

/// `<data_dir>/shadow_runs.json`.
pub(crate) fn store(shared: &Shared) -> ShadowRunStore {
    ShadowRunStore::new(shared.paths.data_dir.join("shadow_runs.json"))
}

fn rpc_error(code: RpcErrorCode, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
    }
}

fn class_name(class: RequestClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{class:?}").to_lowercase())
}

/// Every stored shadow run, newest first.
pub(crate) fn runs(shared: &Shared) -> Result<Vec<ShadowRun>, RpcError> {
    store(shared).all().map_err(|e| {
        rpc_error(
            RpcErrorCode::Internal,
            format!("could not read the shadow runs ({e:#}); check the data directory"),
        )
    })
}

/// Checks that `target` can be replayed against and that `class` has captures, then starts
/// a run of the newest `n` captures (default `shadow.min_samples`) in the background and
/// returns its id.
pub(crate) fn start(
    shared: &Arc<Shared>,
    target: Target,
    class: RequestClass,
    n: Option<u32>,
) -> Result<String, RpcError> {
    let captures = select(shared, &target, class, n)?;
    let id = format!("s-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let task_shared = shared.clone();
    let run_id = id.clone();
    crate::spawn_task(shared, async move {
        let _inflight = InflightGuard::new(&task_shared);
        match run(&task_shared, run_id, target, class, captures).await {
            Ok(run) => tracing::info!(
                id = %run.id,
                target = %run.target,
                samples = run.samples,
                agreed = run.agreed,
                "shadow run finished"
            ),
            Err(e) => tracing::warn!(error = %e.message, "the shadow run failed"),
        }
    });
    Ok(id)
}

/// The captures a run replays, after checking the target.
fn select(
    shared: &Shared,
    target: &Target,
    class: RequestClass,
    n: Option<u32>,
) -> Result<Vec<Capture>, RpcError> {
    if target.kind == TargetKind::Claude {
        return Err(rpc_error(
            RpcErrorCode::BadRequest,
            format!("{target} is a Claude target; shadow replay runs against local targets"),
        ));
    }
    let cfg = shared.config();
    let bcfg = cfg.backends.get(&target.name);
    let known =
        bcfg.is_some() || (shared.injected && read(&shared.backends).contains_key(&target.name));
    if !known {
        return Err(rpc_error(
            RpcErrorCode::UnknownBackend,
            format!(
                "no backend named {}; check `backends` in the turbid config",
                target.name
            ),
        ));
    }
    if bcfg.is_some_and(|b| b.kind == BackendKind::Anthropic) {
        return Err(rpc_error(
            RpcErrorCode::BadRequest,
            format!(
                "{target} is an Anthropic backend; shadow replay runs against local models only"
            ),
        ));
    }
    let n = n.unwrap_or(cfg.shadow.min_samples).max(1) as usize;
    let mut captures = shared.capture_store().list(class).map_err(|e| {
        rpc_error(
            RpcErrorCode::Internal,
            format!("could not read the captures ({e:#}); check the data directory"),
        )
    })?;
    if captures.is_empty() {
        return Err(rpc_error(
            RpcErrorCode::BadRequest,
            format!(
                "there are no captured {} requests to replay; turn on capture.enabled and let Claude serve some first",
                class_name(class)
            ),
        ));
    }
    captures.truncate(n);
    Ok(captures)
}

/// Replays `captures` of `class` against `target` as run `id`; stores and broadcasts the
/// finished run.
pub(crate) async fn run(
    shared: &Arc<Shared>,
    id: String,
    target: Target,
    class: RequestClass,
    captures: Vec<Capture>,
) -> Result<ShadowRun, RpcError> {
    let cfg = shared.config();
    let (backend, scheduler) = crate::routing::local_backend(shared, &cfg, &target.name)
        .map_err(|m| rpc_error(RpcErrorCode::BackendUnavailable, m))?;
    let model = cfg.backends.get(&target.name).and_then(|b| b.model.clone());

    let mut details = Vec::new();
    for capture in &captures {
        let permit = match scheduler.acquire(Priority::Background, None).await {
            Ok(p) => p,
            Err(SchedError::Paused(reason)) => {
                tracing::info!(capture = %capture.id, reason = %reason, "local work is paused; shadow sample skipped");
                continue;
            }
        };
        let body = replay_body(&capture.request, model.as_deref());
        let answer = backend.messages(body).await;
        drop(permit);
        let tools: Vec<Value> = capture.request["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let (agreed, reason) = match answer {
            Err(e) => (
                false,
                format!("the local backend failed: {}", failure_kind(&e)),
            ),
            Ok(mut answer) => match guard::check_message(&tools, &answer) {
                GuardVerdict::Failed(f) => (false, format!("guard failure: {f}")),
                GuardVerdict::Repaired(_) => {
                    guard::repair_message(&tools, &mut answer);
                    turbid_core::shadow::agree(class, &capture.answer, &answer, &tools)
                }
                GuardVerdict::Ok => {
                    turbid_core::shadow::agree(class, &capture.answer, &answer, &tools)
                }
            },
        };
        details.push(ShadowSample {
            capture_id: capture.id.clone(),
            agreed,
            reason,
        });
    }

    let samples = u32::try_from(details.len()).unwrap_or(u32::MAX);
    let agreed = u32::try_from(details.iter().filter(|s| s.agreed).count()).unwrap_or(u32::MAX);
    let run = ShadowRun {
        id,
        target,
        class,
        ts_ms: now_ms(),
        samples,
        agreed,
        agreement: if samples == 0 {
            0.0
        } else {
            f64::from(agreed) / f64::from(samples)
        },
        details,
    };
    store(shared).save(&run).map_err(|e| {
        rpc_error(
            RpcErrorCode::Internal,
            format!("could not store the shadow run ({e:#}); check the data directory"),
        )
    })?;
    shared.broadcast(Event::ShadowFinished(run.clone()));
    Ok(run)
}

/// What kind of failure `e` is, by status or kind only: error bodies and messages may quote
/// the replayed prompt, so none of their text goes into a sample.
fn failure_kind(e: &BackendError) -> String {
    match e {
        BackendError::Status { status, .. } => format!("backend returned {status}"),
        BackendError::ContextExceeded { .. } => "the prompt is too long for it".to_owned(),
        BackendError::Unreachable(_) => "backend unreachable".to_owned(),
        BackendError::Invalid(_) => "invalid response".to_owned(),
    }
}

/// The captured request as sent to the local target: non-streaming, with the target's
/// model (or none, so the backend fills its configured one).
fn replay_body(request: &Value, model: Option<&str>) -> Value {
    let mut body = request.clone();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("stream".into(), Value::Bool(false));
        match model {
            Some(m) => {
                obj.insert("model".into(), Value::String(m.to_owned()));
            }
            None => {
                obj.remove("model");
            }
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_bodies_are_non_streaming_with_the_target_model() {
        let req = json!({"model": "claude-haiku-4-5", "stream": true, "messages": []});
        let b = replay_body(&req, Some("qwen3:8b"));
        assert_eq!(b["model"], "qwen3:8b");
        assert_eq!(b["stream"], false);
        let b = replay_body(&req, None);
        assert!(b.get("model").is_none(), "{b}");
        assert_eq!(b["messages"], json!([]));
    }
}
