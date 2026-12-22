//! What differs between Linux and Windows outside files ([`crate::fsutil`]), the control
//! socket ([`crate::ipc`]) and signals ([`crate::signal`]): the home folder, the shell that
//! runs commands, and other processes.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The user's home folder: `$HOME`, or on Windows `%USERPROFILE%` (where Claude Code keeps
/// `.claude`), then `$HOME`.
pub fn home_dir() -> Option<PathBuf> {
    let vars: &[&str] = if cfg!(windows) {
        &["USERPROFILE", "HOME"]
    } else {
        &["HOME"]
    };
    vars.iter()
        .filter_map(std::env::var_os)
        .find(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `path` as a shell command or a glob wants it: with `/`. On Windows `C:\a\b` becomes
/// `C:/a/b`, which Windows programs, Git Bash and PowerShell all take; elsewhere a `\` is an
/// ordinary character and stays.
pub fn slashed(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

/// A path as git prints it (`C:/a/b` on Windows) with the system's own separators, so it is the
/// same text as from anywhere else.
pub fn native(path: &str) -> PathBuf {
    if cfg!(windows) {
        Path::new(path).components().collect()
    } else {
        PathBuf::from(path)
    }
}

/// What runs a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shell {
    /// `sh`, or on Windows Git's `bash.exe`: `-c <command>`.
    Posix(PathBuf),
    /// `cmd.exe`, on Windows without Git Bash.
    Cmd,
}

/// The shell for command lines: `sh`; on Windows Git Bash, the shell Claude Code uses there
/// too, else `cmd.exe`. The `bash.exe` in System32 is WSL's, which sees another file system,
/// and is never picked.
pub fn shell() -> &'static Shell {
    static SHELL: std::sync::OnceLock<Shell> = std::sync::OnceLock::new();
    SHELL.get_or_init(|| {
        if cfg!(windows) {
            git_bash().map_or(Shell::Cmd, Shell::Posix)
        } else {
            Shell::Posix(PathBuf::from("sh"))
        }
    })
}

/// Git for Windows' `bash.exe`: `$CLAUDE_CODE_GIT_BASH_PATH`, else beside the `git` on
/// `PATH`, else in the usual install folders.
fn git_bash() -> Option<PathBuf> {
    let var = |n: &str| {
        std::env::var_os(n)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let given = var("CLAUDE_CODE_GIT_BASH_PATH");
    let beside = which::which("git").ok();
    let beside = beside.iter().flat_map(|git| git_roots(git));
    let usual = [
        var("ProgramFiles").map(|d| d.join("Git")),
        var("LOCALAPPDATA").map(|d| d.join("Programs").join("Git")),
        var("ProgramFiles(x86)").map(|d| d.join("Git")),
    ];
    given
        .into_iter()
        .chain(
            beside
                .chain(usual.into_iter().flatten())
                .map(|d| d.join("bin").join("bash.exe")),
        )
        .find(|p| p.is_file())
}

/// Folders that may be Git's install folder, for a `git.exe` in its `cmd`, `bin` or
/// `mingw64\bin`.
fn git_roots(git: &Path) -> Vec<PathBuf> {
    git.ancestors()
        .skip(2)
        .take(2)
        .map(Path::to_path_buf)
        .collect()
}

impl Shell {
    /// `cmd` as this shell runs it.
    pub fn command(&self, cmd: &str) -> Command {
        match self {
            Self::Posix(sh) if cfg!(windows) => {
                // Git Bash makes `\\` in an argument `\` when a Windows program starts it,
                // so the command goes through the environment, which it leaves alone.
                let mut c = Command::new(sh);
                c.env("TURBID_SH", cmd)
                    .args(["-c", "c=$TURBID_SH; unset TURBID_SH; eval \"$c\""]);
                c
            }
            Self::Posix(sh) => {
                let mut c = Command::new(sh);
                c.args(["-c", cmd]);
                c
            }
            Self::Cmd => cmd_exe(cmd),
        }
    }

    /// Its name for a user.
    pub fn describe(&self) -> String {
        match self {
            Self::Posix(sh) => sh.display().to_string(),
            Self::Cmd => "cmd.exe".to_owned(),
        }
    }
}

#[cfg(windows)]
fn cmd_exe(cmd: &str) -> Command {
    use std::os::windows::process::CommandExt as _;
    let mut c = Command::new("cmd.exe");
    // cmd takes the text as it is, between the outer quotes `/s` strips.
    c.args(["/d", "/s", "/c"]).raw_arg(format!("\"{cmd}\""));
    c
}

#[cfg(not(windows))]
fn cmd_exe(cmd: &str) -> Command {
    let mut c = Command::new("cmd.exe");
    c.args(["/d", "/s", "/c", cmd]);
    c
}

/// The exit code shells give when they do not find the program.
pub const NOT_FOUND: i32 = 127;

/// `code` with `cmd.exe`'s own "not found" (9009) as [`NOT_FOUND`].
pub fn exit_code(code: Option<i32>) -> Option<i32> {
    code.map(|c| {
        if cfg!(windows) && c == 9009 {
            NOT_FOUND
        } else {
            c
        }
    })
}

/// Settings for a child that is not part of this terminal's foreground job.
pub trait DetachExt {
    /// Its own process group, so the terminal's Ctrl+C does not reach it and a [`Group`] can
    /// stop everything it started. On Windows it also gets a console of its
    /// own, never shown: closing the terminal does not end it, and no window flashes up.
    fn own_group(&mut self) -> &mut Self;
}

#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

impl DetachExt for Command {
    #[cfg(unix)]
    fn own_group(&mut self) -> &mut Self {
        std::os::unix::process::CommandExt::process_group(self, 0)
    }
    #[cfg(windows)]
    fn own_group(&mut self) -> &mut Self {
        std::os::windows::process::CommandExt::creation_flags(
            self,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        )
    }
}

impl DetachExt for tokio::process::Command {
    fn own_group(&mut self) -> &mut Self {
        self.as_std_mut().own_group();
        self
    }
}

fn quiet(cmd: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

/// A child started with [`DetachExt::own_group`] and everything it starts: its process group,
/// or on Windows a job object, which holds them also after the child has ended.
pub struct Group {
    leader: Option<u32>,
    #[cfg(windows)]
    job: Option<win32job::Job>,
}

impl Group {
    pub fn of(child: &std::process::Child) -> Self {
        Self {
            leader: Some(child.id()),
            #[cfg(windows)]
            job: job(std::os::windows::io::AsRawHandle::as_raw_handle(child)),
        }
    }

    /// [`Self::of`] for a child of tokio's.
    pub fn of_tokio(child: &tokio::process::Child) -> Self {
        Self {
            leader: child.id(),
            #[cfg(windows)]
            job: child.raw_handle().and_then(job),
        }
    }

    /// Kills all of it, at once. Without this call what still runs goes on.
    pub fn kill(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            let mut limits = win32job::ExtendedLimitInfo::new();
            limits.limit_kill_on_job_close();
            if job.set_extended_limit_info(&limits).is_ok() {
                // Closed here, by the only handle to it.
                return;
            }
        }
        let Some(leader) = self.leader else {
            return;
        };
        let _ = if cfg!(windows) {
            quiet(Command::new("taskkill").args(["/F", "/T", "/PID", &leader.to_string()]))
        } else {
            quiet(Command::new("kill").args(["-KILL", "--", &format!("-{leader}")]))
        };
    }
}

#[cfg(windows)]
fn job(process: std::os::windows::io::RawHandle) -> Option<win32job::Job> {
    let job = win32job::Job::create().ok()?;
    job.assign_process(process as isize).ok()?;
    Some(job)
}

/// Sends `signal` (`HUP`, `TERM`, …) to a process. On Windows, which has none of them, the
/// process is ended.
pub fn signal_process(pid: u32, signal: &str) {
    let _ = if cfg!(windows) {
        quiet(Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]))
    } else {
        quiet(Command::new("kill").args([format!("-{signal}"), pid.to_string()]))
    };
}

/// Whether process `pid` runs; `None` where that cannot be told.
pub fn is_running(pid: u32) -> Option<bool> {
    if cfg!(windows) {
        let out = Command::new("tasklist")
            .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        // `"name.exe","123",…`, or a sentence saying nothing matched.
        Some(String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\"")))
    } else {
        Path::new("/proc/self")
            .exists()
            .then(|| Path::new(&format!("/proc/{pid}")).exists())
    }
}

/// The local time's offset from UTC, in seconds.
#[cfg(windows)]
pub fn utc_offset_s() -> i32 {
    time::UtcOffset::current_local_offset().map_or(0, time::UtcOffset::whole_seconds)
}

/// Keeps the programs this process starts from holding on to its stdin, stdout and stderr:
/// Windows hands every inheritable handle to every child, so a daemon started by
/// `turbid run … | more` would keep the pipe open and `more` waiting. Children given
/// `Stdio::inherit` still get theirs. Call it first in `main`.
#[cfg(windows)]
pub fn keep_std_handles() {
    use filedescriptor::{FileDescriptor, StdioDescriptor};
    // Dropped together at the end: stdout and stderr may be one handle.
    let _old = (
        FileDescriptor::redirect_stdio(&std::io::stdin(), StdioDescriptor::Stdin),
        FileDescriptor::redirect_stdio(&std::io::stdout(), StdioDescriptor::Stdout),
        FileDescriptor::redirect_stdio(&std::io::stderr(), StdioDescriptor::Stderr),
    );
}
#[cfg(not(windows))]
pub fn keep_std_handles() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_gets_the_command_whole() {
        let run = |cmd: &str| {
            let o = shell().command(cmd).output().unwrap();
            (
                String::from_utf8_lossy(&o.stdout).trim_end().to_owned(),
                exit_code(o.status.code()),
            )
        };
        if matches!(shell(), Shell::Posix(_)) {
            assert_eq!(
                run(r#"printf '%s %s %s' "a  b" 'c"d' \\e"#).0,
                r#"a  b c"d \e"#
            );
            assert_eq!(run("printf '%s' '*'").0, "*");
        }
        assert_eq!(run("exit 3").1, Some(3));
        assert_eq!(run("no-such-program-turbid").1, Some(NOT_FOUND));
    }

    #[cfg(windows)]
    #[test]
    fn cmd_takes_quotes_and_operators() {
        let o = Shell::Cmd
            .command(r#"echo "a b" && exit 4"#)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "\"a b\"");
        assert_eq!(o.status.code(), Some(4));
        let o = Shell::Cmd.command("no-such-program-turbid").output();
        // A direct `cmd /c` reports 1, a nested one 9009.
        assert!(!o.unwrap().status.success());
    }

    #[test]
    fn git_bash_is_looked_for_above_git() {
        let git = Path::new("/g/Git/mingw64/bin/git.exe");
        assert_eq!(
            git_roots(git),
            [PathBuf::from("/g/Git/mingw64"), PathBuf::from("/g/Git")]
        );
        assert_eq!(
            git_roots(Path::new("/g/Git/cmd/git.exe"))[0],
            PathBuf::from("/g/Git")
        );
    }

    #[test]
    fn a_running_process_is_told_from_a_gone_one() {
        assert_ne!(is_running(std::process::id()), Some(false));
        assert_ne!(is_running(4_000_000_001), Some(true));
    }
}
