//! The Tuner in the daemon: turn recent traces and scorecards into proposals, and apply a
//! proposal only when the user approves it, by writing its file (never a live change).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use turbid_core::config::{Layer, Resolved};
use turbid_core::protocol::{Event, RpcError, RpcErrorCode, TraceRecord};
use turbid_core::trust::TrustStore;
use turbid_core::tuner::{Proposal, ProposalState, ProposalStore, ProposalTarget};

use crate::state::{Shared, is_trusted, lock, now_ms, read};

/// How often the background tuner runs while `features.tuner` is on.
const TUNE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// Most traces read for one tuner run.
const TRACE_LIMIT: u32 = 100_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// `<data_dir>/proposals`.
pub(crate) fn store(shared: &Shared) -> ProposalStore {
    ProposalStore::new(shared.paths.data_dir.join("proposals"))
}

fn rpc_error(code: RpcErrorCode, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
    }
}

fn internal(what: &str, e: &anyhow::Error) -> RpcError {
    rpc_error(
        RpcErrorCode::Internal,
        format!("could not {what} ({e:#}); check the data directory"),
    )
}

/// The file the tuner edits: the repo file when the effective `routes` come from it,
/// else the user's `config.toml`.
fn tuned_file(shared: &Shared, resolved: &Resolved) -> (PathBuf, ProposalTarget) {
    if resolved.provenance.get("routes") == Some(&Layer::Repo)
        && let Some(f) = &resolved.repo_file
    {
        return (f.clone(), ProposalTarget::Repo);
    }
    (shared.paths.user_config(), ProposalTarget::User)
}

/// The text of `path`; `None` when it does not exist.
fn read_text(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "could not read {}; check its permissions",
            path.display()
        ))),
    }
}

fn diff_key(p: &Proposal) -> String {
    crate::routing::sha256_hex(&p.diff)
}

/// One tuner run: proposals from the last 7 days of traces, the scorecards, the shadow runs
/// and the current file text. New proposals (not a duplicate of a stored one by id or by diff) are saved and
/// broadcast, and returned.
pub(crate) async fn tune(shared: &Arc<Shared>) -> Result<Vec<Proposal>, RpcError> {
    let _one_at_a_time = shared.tune_lock.lock().await;
    let resolved = read(&shared.resolved).clone();
    let (file, target) = tuned_file(shared, &resolved);
    let text = read_text(&file)
        .map_err(|e| internal("read the config file", &e))?
        .unwrap_or_default();
    let since = now_ms() - turbid_core::tuner::WINDOW_DAYS * DAY_MS;
    let traces: Vec<TraceRecord> = lock(&shared.traces)
        .recent(TRACE_LIMIT)
        .map_err(|e| internal("read the trace store", &e))?
        .into_iter()
        .filter(|t| t.ts_ms >= since)
        .collect();
    let cards = crate::probes::store(shared)
        .all()
        .map_err(|e| internal("read the scorecards", &e))?;
    let shadows = crate::shadow::store(shared)
        .all()
        .map_err(|e| internal("read the shadow runs", &e))?;
    let store = store(shared);
    store
        .mark_stale(target, &text)
        .map_err(|e| internal("update the proposals", &e))?;
    let existing = store
        .list()
        .map_err(|e| internal("read the proposals", &e))?;
    let mut out = Vec::new();
    for mut p in turbid_core::tuner::propose(&traces, &cards, &shadows, &text, &resolved.config) {
        p.target_file = target;
        let duplicate = existing.iter().chain(out.iter()).any(|e| {
            e.id == p.id || (e.target_file == p.target_file && diff_key(e) == diff_key(&p))
        });
        if duplicate {
            continue;
        }
        store
            .save(&p)
            .map_err(|e| internal("save a proposal", &e))?;
        shared.broadcast(Event::ProposalCreated(p.clone()));
        out.push(p);
    }
    Ok(out)
}

/// Every proposal, newest first, after marking those whose file changed as stale.
pub(crate) fn list(shared: &Shared) -> Result<Vec<Proposal>, RpcError> {
    let store = store(shared);
    let resolved = read(&shared.resolved).clone();
    let mut files = vec![(shared.paths.user_config(), ProposalTarget::User)];
    if let Some(f) = &resolved.repo_file {
        files.push((f.clone(), ProposalTarget::Repo));
    }
    for (file, target) in files {
        if let Ok(text) = read_text(&file) {
            store
                .mark_stale(target, &text.unwrap_or_default())
                .map_err(|e| internal("update the proposals", &e))?;
        }
    }
    store.list().map_err(|e| internal("read the proposals", &e))
}

/// Rejects, or approves and applies, the open proposal `id`. Approval re-checks that the
/// file is unchanged since the proposal was made (else marks it stale), writes `new_toml`
/// atomically (a repo file only while trusted, and re-trusted afterwards since the user
/// approved the change), and reloads the config; a config that does not load is rolled back.
pub(crate) async fn decide(
    shared: &Arc<Shared>,
    id: &str,
    approve: bool,
) -> Result<Proposal, RpcError> {
    let _one_at_a_time = shared.tune_lock.lock().await;
    let store = store(shared);
    let bad = |m: String| rpc_error(RpcErrorCode::BadRequest, m);
    let p = store
        .get(id)
        .map_err(|e| bad(format!("{e:#}")))?
        .ok_or_else(|| bad(format!("no proposal {id}; list them with turbid proposals")))?;
    if p.state != ProposalState::Open {
        let state = serde_json::to_value(p.state)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        return Err(bad(format!(
            "proposal {id} is {state}; only open proposals can be approved or rejected"
        )));
    }
    if !approve {
        return store
            .set_state(id, ProposalState::Rejected)
            .map_err(|e| internal("update the proposal", &e));
    }

    let file = match p.target_file {
        ProposalTarget::User => shared.paths.user_config(),
        ProposalTarget::Repo => {
            let Some(f) = read(&shared.resolved).repo_file.clone() else {
                return Err(bad(format!(
                    "proposal {id} edits a repo .turbid.toml, but the daemon has none; start the daemon in that repo"
                )));
            };
            if !is_trusted(&shared.paths, &f) {
                return Err(bad(format!(
                    "{} is not trusted, so turbid will not edit it; run `turbid trust` there first",
                    f.display()
                )));
            }
            f
        }
    };
    let before = read_text(&file).map_err(|e| internal("read the config file", &e))?;
    if p.is_stale_against(before.as_deref().unwrap_or("")) {
        let _ = store.set_state(id, ProposalState::Stale);
        return Err(bad(format!(
            "proposal {id} is stale: {} changed after it was made; run turbid tune again",
            file.display()
        )));
    }

    write_config(&file, &p.new_toml, p.target_file)
        .map_err(|e| internal("write the config file", &e))?;
    retrust(shared, &file, p.target_file);
    if let Err(e) = shared.reload() {
        let restored = match &before {
            Some(text) => write_config(&file, text, p.target_file),
            None => std::fs::remove_file(&file).map_err(anyhow::Error::from),
        };
        retrust(shared, &file, p.target_file);
        if let Err(r) = restored {
            tracing::warn!(error = %r, file = %file.display(), "could not restore the config file");
        }
        return Err(bad(format!(
            "proposal {id} does not load ({e:#}); {} was left as it was",
            file.display()
        )));
    }
    let approved = store
        .set_state(id, ProposalState::Approved)
        .map_err(|e| internal("update the proposal", &e))?;
    if let Err(e) = store.mark_stale(p.target_file, &p.new_toml) {
        tracing::warn!(error = %e, "could not mark the other proposals stale");
    }
    Ok(approved)
}

/// Writes a config file atomically: the user file 0600 (creating its folder), a repo file
/// keeping its mode (0644 when new).
fn write_config(file: &Path, text: &str, target: ProposalTarget) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    match target {
        ProposalTarget::User => {
            if let Some(parent) = file.parent() {
                turbid_core::fsutil::create_private_dir(parent)?;
            }
            turbid_core::fsutil::write_atomic(
                file,
                text.as_bytes(),
                turbid_core::fsutil::PRIVATE_FILE,
            )
        }
        ProposalTarget::Repo => {
            let mode = std::fs::metadata(file).map_or(0o644, |m| m.permissions().mode() & 0o777);
            turbid_core::fsutil::write_atomic(file, text.as_bytes(), mode)?;
            turbid_core::fsutil::set_mode(file, mode)
        }
    }
}

/// Trusts a repo file again after a write the user approved (a no-op for the user file),
/// so its gated keys keep applying.
fn retrust(shared: &Shared, file: &Path, target: ProposalTarget) {
    if target != ProposalTarget::Repo {
        return;
    }
    if let Err(e) = TrustStore::new(&shared.paths.trust_store()).trust(file) {
        tracing::warn!(error = %e, "could not re-trust the repo file");
    }
}

/// Every 6 hours while `features.tuner` is on, runs the tuner.
pub(crate) async fn tuner_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(TUNE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        if !shared.config().features.tuner {
            continue;
        }
        match tune(&shared).await {
            Ok(made) if !made.is_empty() => tracing::info!(count = made.len(), "new proposals"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e.message, "the tuner failed"),
        }
    }
}
