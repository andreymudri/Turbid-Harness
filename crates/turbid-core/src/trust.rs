//! `turbid trust` store (ADR-017): sha256 of each trusted repo config file, keyed by its
//! canonical path, in `Paths::trust_store()`. Implemented by plan task T3.

use anyhow::Context as _;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct TrustStore {
    pub file: PathBuf,
}

type TrustMap = BTreeMap<String, String>;

impl TrustStore {
    pub fn new(file: &Path) -> Self {
        Self {
            file: file.to_path_buf(),
        }
    }
    /// True when `repo_file`'s current content hash matches the recorded one.
    pub fn is_trusted(&self, repo_file: &Path) -> anyhow::Result<bool> {
        let Ok(canon) = std::fs::canonicalize(repo_file) else {
            return Ok(false);
        };
        let map = self.load()?;
        let Some(recorded) = map.get(&key(&canon)) else {
            return Ok(false);
        };
        match hash_file(&canon) {
            Ok(h) => Ok(&h == recorded),
            Err(_) => Ok(false),
        }
    }
    /// Record the file's current hash.
    pub fn trust(&self, repo_file: &Path) -> anyhow::Result<()> {
        let canon = std::fs::canonicalize(repo_file).with_context(|| {
            format!(
                "could not find {}; check the path of the repo config to trust",
                repo_file.display()
            )
        })?;
        let hash = hash_file(&canon)?;
        let mut map = self.load()?;
        map.insert(key(&canon), hash);
        self.save(&map)
    }
    pub fn revoke(&self, repo_file: &Path) -> anyhow::Result<()> {
        let path = std::fs::canonicalize(repo_file).unwrap_or_else(|_| repo_file.to_path_buf());
        let mut map = self.load()?;
        if map.remove(&key(&path)).is_some() {
            self.save(&map)?;
        }
        Ok(())
    }

    fn load(&self) -> anyhow::Result<TrustMap> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => serde_json::from_str(&text).with_context(|| {
                format!(
                    "the trust store {} is not valid JSON; fix it or delete it and trust again",
                    self.file.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TrustMap::new()),
            Err(e) => Err(anyhow::Error::new(e).context(format!(
                "could not read the trust store {}; check its permissions",
                self.file.display()
            ))),
        }
    }

    fn save(&self, map: &TrustMap) -> anyhow::Result<()> {
        if let Some(parent) = self.file.parent() {
            crate::fsutil::create_private_dir(parent)?;
        }
        let mut text = serde_json::to_string_pretty(map)?;
        text.push('\n');
        crate::incident::write_atomic(&self.file, text.as_bytes())
    }
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Lowercase hex sha256 of a file's content.
pub fn hash_file(path: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path).with_context(|| {
        format!(
            "could not read {}; check that it exists and is readable",
            path.display()
        )
    })?;
    Ok(sha256_hex(&bytes))
}

/// Lowercase hex sha256 of `data`.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_file_is_sha256_hex() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        std::fs::write(&f, "abc").unwrap();
        assert_eq!(
            hash_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn trust_then_change_then_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(&dir.path().join("state/trust.json"));
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let file = repo.join(".turbid.toml");
        std::fs::write(&file, "mode = \"auto\"\n").unwrap();

        assert!(!store.is_trusted(&file).unwrap());
        store.trust(&file).unwrap();
        assert!(store.is_trusted(&file).unwrap());
        // Keyed by canonical path: a non-canonical spelling of the same file matches.
        assert!(
            store
                .is_trusted(&repo.join("../repo/.turbid.toml"))
                .unwrap()
        );

        let map: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&store.file).unwrap()).unwrap();
        let canon = std::fs::canonicalize(&file).unwrap();
        assert_eq!(
            map.get(canon.to_str().unwrap()),
            Some(&hash_file(&file).unwrap())
        );

        std::fs::write(&file, "mode = \"pin\"\n").unwrap();
        assert!(!store.is_trusted(&file).unwrap());
        store.trust(&file).unwrap();
        assert!(store.is_trusted(&file).unwrap());

        store.revoke(&file).unwrap();
        assert!(!store.is_trusted(&file).unwrap());
        // Only the store file remains: writes leave no temp files.
        assert_eq!(
            std::fs::read_dir(dir.path().join("state")).unwrap().count(),
            1
        );
    }

    #[test]
    fn trust_store_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(&dir.path().join("data/trust.json"));
        let file = dir.path().join(".turbid.toml");
        std::fs::write(&file, "x").unwrap();
        store.trust(&file).unwrap();
        assert_eq!(mode(&store.file), 0o600);
        assert_eq!(mode(&dir.path().join("data")), 0o700);
    }

    #[test]
    fn missing_repo_file_is_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(&dir.path().join("trust.json"));
        let file = dir.path().join(".turbid.toml");
        std::fs::write(&file, "x").unwrap();
        store.trust(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(!store.is_trusted(&file).unwrap());
    }
}
