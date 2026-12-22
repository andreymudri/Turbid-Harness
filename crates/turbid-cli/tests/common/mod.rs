//! What the tests need to run the same on Windows: programs that are shell scripts, and a
//! `PATH` with the few system tools those use.
#![allow(dead_code, clippy::unwrap_used)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Writes `text`, a shell script, as the program `path`. Returns the program: `path`, or on
/// Windows `path` with `.exe`.
pub fn script(path: &Path, text: &str) -> PathBuf {
    if cfg!(windows) {
        std::fs::write(path.with_extension("sh"), with_slashes(text)).unwrap();
        let exe = path.with_extension("exe");
        let _ = std::fs::remove_file(&exe);
        std::fs::copy(shim(), &exe).unwrap();
        exe
    } else {
        std::fs::write(path, text).unwrap();
        turbid_core::fsutil::set_mode(path, 0o755).unwrap();
        path.to_path_buf()
    }
}

/// `bin`, and on Windows the folders of the system and of Git, which nothing starts without.
pub fn path_with(bin: &Path) -> OsString {
    let mut dirs = vec![bin.to_path_buf()];
    if cfg!(windows) {
        let bash = bash();
        let git = bash.parent().and_then(Path::parent).unwrap();
        let root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        dirs.extend([
            git.join("cmd"),
            git.join("usr/bin"),
            root.join("System32"),
            root.join("System32/WindowsPowerShell/v1.0"),
        ]);
    }
    std::env::join_paths(dirs).unwrap()
}

/// Makes the system's `tools` available in `bin`; Windows has them on [`path_with`].
pub fn link_tools(bin: &Path, tools: &[&str]) {
    #[cfg(unix)]
    for tool in tools {
        let found = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(tool))
            .find(|p| p.is_file())
            .unwrap_or_else(|| panic!("{tool} not found"));
        std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
    }
    #[cfg(windows)]
    let _ = (bin, tools);
}

/// Absolute path of a system tool for fake scripts, whose `PATH` is only the test's `bin`; on
/// Windows its name, as [`path_with`] has it.
pub fn system_tool(name: &str) -> String {
    if cfg!(windows) {
        return name.to_owned();
    }
    for dir in ["/usr/bin", "/bin"] {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return p.display().to_string();
        }
    }
    panic!("{name} not found in /usr/bin or /bin");
}

/// `path` with one kind of separator, as the programs under test print it.
pub fn native(path: &Path) -> String {
    path.components().collect::<PathBuf>().display().to_string()
}

/// `path` as the first line of a dry run prints it: a Windows path is quoted, for `sh`.
pub fn printed(path: &Path) -> String {
    if cfg!(windows) {
        format!("'{}'", native(path))
    } else {
        path.display().to_string()
    }
}

/// `text` with `/` in its Windows paths: `sh` takes `\` for an escape.
fn with_slashes(text: &str) -> String {
    let mut out = String::new();
    let mut in_path = false;
    let mut before = [' '; 2];
    for c in text.chars() {
        if c == '\\' && before[1] == ':' && before[0].is_ascii_alphabetic() {
            in_path = true;
        } else if c.is_whitespace() || matches!(c, '\'' | '"' | ';' | ')') {
            in_path = false;
        }
        out.push(if in_path && c == '\\' { '/' } else { c });
        before = [before[1], c];
    }
    out
}

/// `path` as a shell script writes it.
pub fn sh_path(path: &Path) -> String {
    turbid_core::platform::slashed(path)
}

fn bash() -> PathBuf {
    match turbid_core::platform::shell() {
        turbid_core::platform::Shell::Posix(p) => p.clone(),
        turbid_core::platform::Shell::Cmd => panic!("these tests need Git Bash"),
    }
}

/// The compiled `shim.rs`, built once for all the tests.
fn shim() -> PathBuf {
    static SHIM: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    SHIM.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let done = dir.join("shim.exe");
        if done.is_file() {
            return done;
        }
        let made = dir.join(format!("shim-{}.exe", std::process::id()));
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../turbid-cli/tests/common/shim.rs");
        let ok = std::process::Command::new("rustc")
            .args(["--edition", "2024", "-O", "-o"])
            .arg(&made)
            .arg(source)
            .env("SHIM_BASH", bash())
            .status()
            .unwrap()
            .success();
        assert!(ok, "the shim did not compile");
        // Another test binary may have been first.
        let _ = std::fs::rename(&made, &done);
        if done.is_file() { done } else { made }
    })
    .clone()
}
