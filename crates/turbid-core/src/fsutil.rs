//! File helpers shared by every crate: private directories and atomic writes.
//!
//! Atomic writes create their temp file with `O_CREAT | O_EXCL` (never following a path that
//! already exists, symlinks included) under a name unique to this process and call, then
//! rename it over the target. Concurrent writers of the same target therefore never share a
//! temp file.

use anyhow::Context as _;
use std::io::Write as _;
use std::path::Path;

#[cfg(unix)]
pub use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// Stands in for Unix modes on Windows, where a new file takes the access list of its folder:
/// under the user profile, where Turbid keeps its files, that is this user, the system and
/// administrators.
#[cfg(windows)]
pub trait DirBuilderExt {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}
#[cfg(windows)]
impl DirBuilderExt for std::fs::DirBuilder {}

/// See [`DirBuilderExt`].
#[cfg(windows)]
pub trait OpenOptionsExt {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}
#[cfg(windows)]
impl OpenOptionsExt for std::fs::OpenOptions {}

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

/// Sets `path` to `mode` exactly. On Windows there is nothing to set (see [`DirBuilderExt`]).
pub fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    set_mode_io(path, mode).with_context(|| {
        format!(
            "could not set the permissions of {}; check its owner",
            path.display()
        )
    })
}

#[cfg(unix)]
fn set_mode_io(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}
#[cfg(windows)]
fn set_mode_io(path: &Path, _mode: u32) -> std::io::Result<()> {
    std::fs::metadata(path).map(|_| ())
}

/// The permission bits in `meta`; `None` on Windows, which has none.
pub fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        Some(meta.permissions().mode() & 0o777)
    }
    #[cfg(windows)]
    {
        let _ = meta;
        None
    }
}

/// The mode to rewrite `path` with: the one it has, 0644 for a new file.
pub fn mode_to_keep(path: &Path) -> u32 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| mode_of(&m))
        .unwrap_or(0o644)
}

/// `path` absolute with symlinks followed, as [`std::fs::canonicalize`], but on Windows in the
/// usual `C:\...` form where there is one: git, Claude Code and the user do not take the
/// `\\?\C:\...` one.
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<std::path::PathBuf> {
    dunce::canonicalize(path)
}

/// Renames `from` over `to`. On Windows that fails while another process has `to` open (another
/// turbid reading it, a virus scanner), so it is tried again for a moment.
pub fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e)
                if cfg!(windows)
                    && tries < 50
                    && e.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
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
    let result = written.and_then(|()| rename(&tmp, path));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(e));
    }
    Ok(())
}
