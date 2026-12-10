//! `turbid trust` store (ADR-017): sha256 of each trusted repo config file, keyed by its
//! canonical path, in `Paths::trust_store()`. Implemented by plan task T3.

use std::path::{Path, PathBuf};

pub struct TrustStore {
    pub file: PathBuf,
}

impl TrustStore {
    pub fn new(file: &Path) -> Self {
        Self {
            file: file.to_path_buf(),
        }
    }
    /// True when `repo_file`'s current content hash matches the recorded one.
    pub fn is_trusted(&self, _repo_file: &Path) -> anyhow::Result<bool> {
        todo!("plan task T3")
    }
    /// Record the file's current hash.
    pub fn trust(&self, _repo_file: &Path) -> anyhow::Result<()> {
        todo!("plan task T3")
    }
    pub fn revoke(&self, _repo_file: &Path) -> anyhow::Result<()> {
        todo!("plan task T3")
    }
}
