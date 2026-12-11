//! Shadow replay in the daemon (ADR-012): replay captured Claude-served requests against a
//! local target and score its answers against Claude's.

use turbid_core::shadow::ShadowRunStore;

use crate::state::Shared;

/// `<data_dir>/shadow_runs.json`.
pub(crate) fn store(shared: &Shared) -> ShadowRunStore {
    ShadowRunStore::new(shared.paths.data_dir.join("shadow_runs.json"))
}
