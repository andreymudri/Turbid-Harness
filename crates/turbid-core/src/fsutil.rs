//! File helpers shared by every crate: private directories and atomic writes.
//!
//! Atomic writes create their temp file with `O_CREAT | O_EXCL` (never following a path that
//! already exists, symlinks included) under a name unique to this process and call, then
//! rename it over the target. Concurrent writers of the same target therefore never share a
//! temp file.

use anyhow::Context as _;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

/// Mode of files only the user may read: traces, incidents, the trust store, launch files.
pub const PRIVATE_FILE: u32 = 0o600;
/// Mode of directories only the user may enter.
pub const PRIVATE_DIR: u32 = 0o700;

/// Creates `dir` and its missing parents with mode 0700. An existing directory is kept as it
/// is.
pub fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR)
        .create(dir)
        .with_context(|| {
            format!(
                "could not create {}; check that its parent is writable",
                dir.display()
            )
        })
}

/// Sets `path` to `mode` exactly.
pub fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).with_context(|| {
        format!(
            "could not set the permissions of {}; check its owner",
            path.display()
        )
    })
}

/// Writes `bytes` to `path` through a fresh temp file in the same directory, created with
/// `mode` (the umask still applies), then renames it over `path`. The parent must exist.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "turbid".into(), |n| n.to_string_lossy().into_owned());
    let fail = |e: std::io::Error| {
        anyhow::Error::new(e).context(format!(
            "could not write {}; check that its folder is writable",
            path.display()
        ))
    };
    let mut attempts = 0;
    let (tmp, mut file) = loop {
        let tmp = parent.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
        {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempts < 8 => {
                attempts += 1;
            }
            Err(e) => return Err(fail(e)),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(e));
    }
    Ok(())
}
