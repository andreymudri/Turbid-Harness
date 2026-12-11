//! Admission probes: run `probe::suite()` against a local target, store the scorecard and
//! tell subscribers; and re-probe, in the background, local targets the routes use whose
//! scorecard is missing or stale.

use std::sync::Arc;
use std::time::{Duration, Instant};

use turbid_backends::scheduler::SchedError;
use turbid_core::config::{BackendKind, Config};
use turbid_core::probe::{ProbeResult, Scorecard, ScorecardStore};
use turbid_core::protocol::{Event, RpcError, RpcErrorCode};
use turbid_core::types::{Priority, Target, TargetKind};

use crate::state::{Shared, now_ms, read};

/// Wait after start before the first background re-probe.
const FIRST_REPROBE: Duration = Duration::from_secs(60);
/// How often the background re-prober looks for missing or stale scorecards.
const REPROBE_EVERY: Duration = Duration::from_secs(10 * 60);
/// Most characters of a failure kept in a probe result.
const DETAIL_CHARS: usize = 200;

/// `<data_dir>/scorecards.json`.
pub(crate) fn store(shared: &Shared) -> ScorecardStore {
    ScorecardStore::new(shared.paths.data_dir.join("scorecards.json"))
}

fn rpc_error(code: RpcErrorCode, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
    }
}

/// Runs the admission suite against `target` with non-streaming `messages`, one case at a
/// time through the backend's scheduler at `priority`; stores and broadcasts the scorecard.
/// Probes run one at a time.
pub(crate) async fn probe(
    shared: &Arc<Shared>,
    target: &Target,
    priority: Priority,
) -> Result<Scorecard, RpcError> {
    if target.kind == TargetKind::Claude {
        return Err(rpc_error(
            RpcErrorCode::BadRequest,
            format!("{target} is a Claude target; only local targets are probed"),
        ));
    }
    let cfg = shared.config();
    let known = cfg.backends.contains_key(&target.name)
        || (shared.injected && read(&shared.backends).contains_key(&target.name));
    if !known {
        return Err(rpc_error(
            RpcErrorCode::UnknownBackend,
            format!(
                "no backend named {}; check `backends` in the turbid config",
                target.name
            ),
        ));
    }
    let (backend, scheduler) = crate::routing::local_backend(shared, &cfg, &target.name)
        .map_err(|m| rpc_error(RpcErrorCode::BackendUnavailable, m))?;

    let _one_at_a_time = shared.probe_lock.lock().await;
    let mut results = Vec::new();
    for case in turbid_core::probe::suite() {
        let started = Instant::now();
        let outcome = match scheduler.acquire(priority, None).await {
            Err(SchedError::Paused(reason)) => Err(format!("local work is paused: {reason}")),
            Ok(permit) => {
                let r = backend.messages(case.body.clone()).await;
                drop(permit);
                match r {
                    Ok(resp) => (case.check)(&resp),
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        let ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
        let (passed, detail) = match outcome {
            Ok(()) => (true, "passed".to_owned()),
            Err(d) => (false, d.chars().take(DETAIL_CHARS).collect()),
        };
        results.push(ProbeResult {
            name: case.name,
            class: case.class,
            passed,
            detail,
            ms,
        });
    }
    let card = Scorecard {
        target: target.clone(),
        model: cfg.backends.get(&target.name).and_then(|b| b.model.clone()),
        ts_ms: now_ms(),
        passed_classes: turbid_core::probe::score(&results),
        results,
    };
    store(shared).save(&card).map_err(|e| {
        rpc_error(
            RpcErrorCode::Internal,
            format!("could not store the scorecard ({e:#}); check the data directory"),
        )
    })?;
    shared.broadcast(Event::ProbeFinished(card.clone()));
    Ok(card)
}

/// Local targets named in `routes` or `pin`, enabled, not an Anthropic backend.
fn routed_local_targets(cfg: &Config) -> Vec<Target> {
    let mut out: Vec<Target> = Vec::new();
    let named = cfg
        .routes
        .iter()
        .flat_map(|r| r.to.iter())
        .chain(cfg.pin.iter());
    for t in named {
        let usable = t.kind == TargetKind::Local
            && cfg
                .backends
                .get(&t.name)
                .is_some_and(|b| b.enabled && b.kind != BackendKind::Anthropic);
        if usable && !out.contains(t) {
            out.push(t.clone());
        }
    }
    out
}

/// Every 10 minutes (first after a minute), while `probes.required`, probes each routed
/// local target whose scorecard is missing or older than `probes.max_age_days`, one at a
/// time at Background priority.
pub(crate) async fn reprober(shared: Arc<Shared>) {
    tokio::time::sleep(FIRST_REPROBE).await;
    let mut tick = tokio::time::interval(REPROBE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let cfg = shared.config();
        if !cfg.probes.required || !cfg.features.local_agents {
            continue;
        }
        for target in routed_local_targets(&cfg) {
            let fresh = store(&shared).latest(&target, cfg.probes.max_age_days);
            match fresh {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "could not read the scorecards");
                    break;
                }
            }
            match probe(&shared, &target, Priority::Background).await {
                Ok(card) => {
                    tracing::info!(target = %target, passed = ?card.passed_classes, "re-probed")
                }
                Err(e) => tracing::warn!(target = %target, error = %e.message, "re-probe failed"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_routed_enabled_local_targets_are_reprobed() {
        let cfg: Config = toml_like(
            r#"{
            "backends": {
                "a": {"kind": "ollama", "url": "http://x"},
                "b": {"kind": "ollama", "url": "http://x", "enabled": false},
                "c": {"kind": "ollama", "url": "http://x"}
            },
            "routes": [
                {"match": {"class": ["auxiliary"]}, "to": ["local:a", "local:b", "claude:haiku", "local:a"]}
            ],
            "pin": "local:c"
        }"#,
        );
        let got: Vec<String> = routed_local_targets(&cfg)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(got, vec!["local:a", "local:c"]);
    }

    fn toml_like(json: &str) -> Config {
        serde_json::from_str(json).unwrap()
    }
}
