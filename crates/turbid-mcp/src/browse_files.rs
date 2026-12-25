//! Which files `browse` may send to a website: the project's and the session's temp files, never
//! secrets or local-only content. The extension then asks the user about each one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use turbid_agents::{PrivacyGuard, is_secret};
use turbid_core::fsutil::canonicalize;
use turbid_core::navigate::{Files, Step};
use turbid_core::privacy::is_local_only;

/// Together, for one step: the extension and the page hold them in memory.
const MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Text files up to this size are compared with local-only content.
const MAX_TEXT: u64 = 8 * 1024 * 1024;

pub struct Uploads<'a> {
    pub root: &'a Path,
    /// Folders besides the project: what Turbid saved, and the session's temp folder.
    pub also: Vec<PathBuf>,
    /// `privacy.local_only`.
    pub local_only: &'a [String],
    pub guard: Option<&'a PrivacyGuard>,
}

/// Claude Code's own folders under the system's temp folder. The rest of it belongs to other
/// programs.
pub fn session_temp(temp: &Path) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(temp) else {
        return Vec::new();
    };
    dir.flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name == "claude" || name.starts_with("claude-")
        })
        .map(|e| e.path())
        .collect()
}

impl Uploads<'_> {
    /// Every file `steps` send, with its real path; an error when one may not be sent.
    pub fn check(&self, steps: &[Step]) -> anyhow::Result<BTreeMap<String, PathBuf>> {
        let mut out = BTreeMap::new();
        for step in steps {
            let Step::Upload {
                files: Files::Paths(paths),
                ..
            } = step
            else {
                continue;
            };
            let mut size = 0;
            for p in paths {
                let real = self.one(p)?;
                size += std::fs::metadata(&real)?.len();
                out.insert(p.clone(), real);
            }
            if size > MAX_BYTES {
                anyhow::bail!("the files are over {} MB together", MAX_BYTES >> 20);
            }
        }
        Ok(out)
    }

    fn one(&self, path: &str) -> anyhow::Result<PathBuf> {
        // Links are followed first, so what is checked is what would be read.
        let real = canonicalize(self.root.join(path))
            .map_err(|_| anyhow::anyhow!("there is no file {path}"))?;
        let bases = std::iter::once(self.root.to_path_buf()).chain(self.also.iter().cloned());
        let rel = bases
            .filter_map(|b| canonicalize(b).ok())
            .find_map(|b| real.strip_prefix(&b).ok().map(Path::to_path_buf))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{path} is outside the project and the session's temp folder, so it cannot be sent; the user can copy it into the project"
                )
            })?;
        let meta = std::fs::metadata(&real)?;
        if !meta.is_file() {
            anyhow::bail!("{path} is not a file");
        }
        // The path as written too: a link's own name may be the one that is covered.
        if is_secret(&rel) || is_secret(Path::new(path)) {
            anyhow::bail!("{path} may hold secrets and is never sent");
        }
        if is_local_only(&rel, self.local_only) || is_local_only(Path::new(path), self.local_only) {
            anyhow::bail!("{path} is local-only and may not leave this machine");
        }
        if let Some(guard) = self.guard
            && meta.len() <= MAX_TEXT
            && let Ok(text) = String::from_utf8(std::fs::read(&real)?)
            && let Some(source) = guard.store().contains(&text)?
        {
            anyhow::bail!(
                "{path} holds local-only content ({source}), which may not leave this machine"
            );
        }
        Ok(real)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(path: &str) -> Vec<Step> {
        vec![Step::parse(&format!("upload e1 '{path}'")).unwrap()]
    }

    #[test]
    fn only_files_of_the_project_and_the_session_are_sent() {
        let dir = tempfile::tempdir().unwrap();
        let (root, temp, out) = (
            dir.path().join("repo"),
            dir.path().join("temp"),
            dir.path().join("elsewhere"),
        );
        for d in [&root.join("secrets"), &temp.join("claude-1"), &out] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in [
            root.join("a.txt"),
            root.join(".env"),
            root.join("server.pem"),
            root.join("secrets/plan.txt"),
            temp.join("claude-1/shot.jpg"),
            temp.join("other.txt"),
            out.join("private.txt"),
        ] {
            std::fs::write(f, "x").unwrap();
        }
        let labels = vec!["secrets/**".to_owned()];
        let up = Uploads {
            root: &root,
            also: session_temp(&temp),
            local_only: &labels,
            guard: None,
        };
        let ok = |p: &str| up.check(&steps(p));
        let found = ok("a.txt").unwrap();
        assert_eq!(found["a.txt"], canonicalize(root.join("a.txt")).unwrap());
        assert!(ok(&temp.join("claude-1/shot.jpg").display().to_string()).is_ok());
        for (path, why) in [
            ("nope.txt".to_owned(), "no file"),
            ("secrets".to_owned(), "not a file"),
            (".env".to_owned(), "secrets"),
            ("server.pem".to_owned(), "secrets"),
            ("secrets/plan.txt".to_owned(), "local-only"),
            ("./secrets/../secrets/plan.txt".to_owned(), "local-only"),
            ("../elsewhere/private.txt".to_owned(), "outside"),
            (out.join("private.txt").display().to_string(), "outside"),
            (temp.join("other.txt").display().to_string(), "outside"),
        ] {
            let e = ok(&path).expect_err(&path).to_string();
            assert!(e.contains(why), "{path}: {e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_what_it_points_to() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(dir.path().join("private.txt"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path().join("private.txt"), root.join("a.txt")).unwrap();
        let up = Uploads {
            root: &root,
            also: Vec::new(),
            local_only: &[],
            guard: None,
        };
        let e = up.check(&steps("a.txt")).unwrap_err().to_string();
        assert!(e.contains("outside"), "{e}");
    }
}
