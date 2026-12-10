//! `turbid run`: make sure a daemon answers, register turbid with Claude Code for this
//! launch only, run `claude`, and keep the daemon alive while it runs (ADR-021).

use crate::commands;
use anyhow::Context as _;
use clap::Args;
use serde_json::json;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use turbid_core::client::ControlClient;
use turbid_core::fsutil;
use turbid_core::incident::{IncidentKind, IncidentLog, Versions};
use turbid_core::paths::Paths;

/// The delegation skill, frontmatter included (installed by `turbid init --install-skill`).
pub const SKILL: &str = include_str!("../../../assets/skills/turbid-delegate/SKILL.md");

/// How long a freshly started daemon gets to answer.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// The supervisor gives up after this many restarts within [`RESTART_WINDOW`].
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Print the claude command line and the files it would get, then exit without starting
    /// or writing anything
    #[arg(long)]
    pub dry_run: bool,
    /// Arguments passed to claude unchanged; put them after `--`
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CLAUDE ARGS"
    )]
    pub claude_args: Vec<String>,
}

/// The skill body without its YAML frontmatter, for `--append-system-prompt`.
pub fn skill_body() -> &'static str {
    let body = SKILL
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(SKILL, |(_, body)| body);
    body.trim()
}

/// The `claude` binary: `TURBID_CLAUDE_BIN` when set, else `claude` on `PATH`.
pub fn find_claude() -> anyhow::Result<PathBuf> {
    if let Some(bin) = std::env::var_os("TURBID_CLAUDE_BIN").filter(|v| !v.is_empty()) {
        let bin = PathBuf::from(bin);
        if !bin.is_file() {
            anyhow::bail!(
                "TURBID_CLAUDE_BIN points to {}, which does not exist; fix the path or unset it",
                bin.display()
            );
        }
        return Ok(bin);
    }
    which::which("claude").map_err(|_| {
        anyhow::anyhow!(
            "could not find `claude` on PATH; install Claude Code or set TURBID_CLAUDE_BIN to its path"
        )
    })
}

/// Everything one launch of claude needs.
struct Launch {
    claude: PathBuf,
    argv: Vec<String>,
    mcp_path: PathBuf,
    mcp: serde_json::Value,
    settings_path: PathBuf,
    settings: serde_json::Value,
}

impl Launch {
    fn new(
        paths: &Paths,
        exe: &Path,
        claude: PathBuf,
        delegate: bool,
        user_args: &[String],
    ) -> Self {
        let exe = exe.display().to_string();
        let mcp_path = paths.runtime_dir.join("mcp.json");
        let settings_path = paths.runtime_dir.join("settings.json");
        let mut argv = vec![
            "--mcp-config".to_owned(),
            mcp_path.display().to_string(),
            "--settings".to_owned(),
            settings_path.display().to_string(),
        ];
        if delegate {
            argv.push("--append-system-prompt".to_owned());
            argv.push(skill_body().to_owned());
        }
        argv.extend(user_args.iter().cloned());
        Self {
            claude,
            argv,
            mcp_path,
            mcp: json!({"mcpServers": {"turbid": {"command": exe, "args": ["mcp"]}}}),
            settings_path,
            settings: json!({"statusLine": {"type": "command", "command": format!("{exe} statusline")}}),
        }
    }

    fn command_line(&self) -> String {
        std::iter::once(self.claude.display().to_string())
            .chain(self.argv.iter().cloned())
            .map(|a| shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn files(&self) -> anyhow::Result<[(&Path, String); 2]> {
        let pretty = |v: &serde_json::Value| {
            serde_json::to_string_pretty(v)
                .context("could not encode a launch file; this is a turbid bug, please report it")
        };
        Ok([
            (self.mcp_path.as_path(), pretty(&self.mcp)?),
            (self.settings_path.as_path(), pretty(&self.settings)?),
        ])
    }

    fn write_files(&self, runtime_dir: &Path) -> anyhow::Result<()> {
        fsutil::create_private_dir(runtime_dir)?;
        fsutil::set_mode(runtime_dir, fsutil::PRIVATE_DIR).with_context(|| {
            format!(
                "could not restrict {} to your user; check its owner",
                runtime_dir.display()
            )
        })?;
        for (path, text) in self.files()? {
            commands::write_private(path, &format!("{text}\n"))?;
        }
        Ok(())
    }
}

/// Quotes `s` for a POSIX shell, leaving plain words alone.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if plain {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

pub async fn run(args: RunArgs, verbose: bool) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let cwd = commands::cwd()?;
    let resolved = commands::load_config(&paths, &cwd)?;
    let claude = find_claude()?;
    let exe = std::env::current_exe()
        .context("could not find the turbid executable; run turbid by its full path")?;
    let launch = Launch::new(
        &paths,
        &exe,
        claude,
        resolved.config.features.local_agents,
        &args.claude_args,
    );

    if args.dry_run {
        println!("{}", launch.command_line());
        for (path, text) in launch.files()? {
            println!("\n{}:\n{text}", path.display());
        }
        println!("\n(dry run: no daemon was started and no file was written)");
        return Ok(ExitCode::SUCCESS);
    }

    let daemon = ensure_daemon(
        &paths,
        &exe,
        &cwd,
        resolved.config.features.socket_activation,
        verbose,
    )
    .await?;
    launch.write_files(&paths.runtime_dir)?;

    let supervisor = daemon.map(|child| {
        tokio::spawn(supervise(
            child,
            paths.clone(),
            exe.clone(),
            cwd.clone(),
            verbose,
        ))
    });
    // Ctrl-C and Ctrl-\ belong to claude while it runs; keep them from killing turbid.
    let _int = ignore_signal(tokio::signal::unix::SignalKind::interrupt());
    let _quit = ignore_signal(tokio::signal::unix::SignalKind::quit());

    let status = tokio::process::Command::new(&launch.claude)
        .args(&launch.argv)
        .status()
        .await
        .with_context(|| {
            format!(
                "could not start {}; check that it is an executable Claude Code binary",
                launch.claude.display()
            )
        });
    if let Some(task) = supervisor {
        task.abort();
    }
    Ok(exit_code(status?))
}

/// Registers a handler so the signal no longer terminates turbid; the stream is dropped
/// unread with the returned guard.
fn ignore_signal(kind: tokio::signal::unix::SignalKind) -> Option<tokio::signal::unix::Signal> {
    tokio::signal::unix::signal(kind).ok()
}

/// claude's exit code, or 128 + the signal that ended it.
fn exit_code(status: ExitStatus) -> ExitCode {
    match (status.code(), status.signal()) {
        (Some(code), _) => ExitCode::from(u8::try_from(code & 0xff).unwrap_or(1)),
        (None, Some(sig)) => ExitCode::from(u8::try_from(128 + sig).unwrap_or(1)),
        (None, None) => ExitCode::FAILURE,
    }
}

/// True when `systemctl --user is-active turbid.socket` says the socket unit is active.
pub async fn systemd_socket_active() -> bool {
    let status = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", "turbid.socket"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await;
    matches!(status, Ok(Ok(s)) if s.success())
}

async fn answers(socket: &Path) -> bool {
    ControlClient::connect(socket.to_path_buf(), "turbid-run")
        .await
        .is_ok()
}

/// True when `status` is `turbid daemon` refusing to start because another daemon runs.
fn lost_start_race(status: ExitStatus) -> bool {
    status.code() == Some(i32::from(turbid_daemon::ALREADY_RUNNING_EXIT))
}

/// Makes sure a daemon answers. Returns the child when this call started it and that child
/// is the daemon answering, so it can be supervised; `None` when one was already running,
/// another launch won the start race, or systemd owns it. systemd is only asked (`systemctl
/// --user is-active`) when `socket_activation` is on.
async fn ensure_daemon(
    paths: &Paths,
    exe: &Path,
    cwd: &Path,
    socket_activation: bool,
    verbose: bool,
) -> anyhow::Result<Option<tokio::process::Child>> {
    let socket = paths.control_socket();
    if answers(&socket).await {
        return Ok(None);
    }
    if socket_activation && systemd_socket_active().await {
        // Connecting is what makes systemd start the service.
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if answers(&socket).await {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!(
            "turbid.socket is active but the daemon did not answer within 5 s; check `journalctl --user -u turbid.service`"
        );
    }
    let mut child = spawn_daemon(paths, exe, cwd, verbose)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let exited = child.try_wait().ok().flatten();
        if answers(&socket).await {
            // Ours once it has recorded its pid; a child that exited lost the start race
            // to the daemon that answers, which is not ours to supervise.
            if exited.is_some() {
                return Ok(None);
            }
            if child.id().is_some() && turbid_daemon::read_pid_file(paths) == child.id() {
                return Ok(Some(child));
            }
        } else if let Some(status) = exited {
            if lost_start_race(status) && answers(&socket).await {
                return Ok(None);
            }
            anyhow::bail!(
                "the turbid daemon exited while starting ({status}); see {}",
                daemon_log(paths).display()
            );
        }
        if Instant::now() >= deadline {
            if answers(&socket).await {
                // A daemon answers but never showed as ours (no pid file): use it unsupervised
                // rather than kill a working daemon.
                return Ok(None);
            }
            let _ = child.start_kill();
            anyhow::bail!(
                "the turbid daemon did not answer within 5 s; see {}",
                daemon_log(paths).display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn daemon_log(paths: &Paths) -> PathBuf {
    paths.data_dir.join("daemon.log")
}

/// Starts `<exe> daemon` detached: own process group, no stdin/stdout, stderr appended to
/// `<data_dir>/daemon.log`.
fn spawn_daemon(
    paths: &Paths,
    exe: &Path,
    cwd: &Path,
    verbose: bool,
) -> anyhow::Result<tokio::process::Child> {
    fsutil::create_private_dir(&paths.data_dir)?;
    let log_path = daemon_log(paths);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| {
            format!(
                "could not open {}; check that it is writable",
                log_path.display()
            )
        })?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("daemon")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .process_group(0)
        .kill_on_drop(false);
    if verbose {
        cmd.env("RUST_LOG", "debug");
    }
    cmd.spawn().with_context(|| {
        format!(
            "could not start the turbid daemon from {}; reinstall turbid",
            exe.display()
        )
    })
}

/// Restarts the daemon this launch started whenever it dies with a failure, recording a
/// `panic` incident each time. A clean exit (a requested stop) is left alone.
async fn supervise(
    mut child: tokio::process::Child,
    paths: Paths,
    exe: PathBuf,
    cwd: PathBuf,
    verbose: bool,
) {
    let incidents = IncidentLog::new(&paths.incidents_dir());
    let mut restarts: Vec<Instant> = Vec::new();
    loop {
        let status = match child.wait().await {
            Ok(s) => s,
            Err(e) => {
                tracing::info!(error = %e, "lost track of the daemon process");
                return;
            }
        };
        if status.success() {
            tracing::info!("daemon stopped cleanly; not restarting it");
            return;
        }
        if lost_start_race(status) {
            tracing::info!("another daemon is running; leaving it to its owner");
            return;
        }
        let fixture = json!({
            "exit_status": status.to_string(),
            "code": status.code(),
            "signal": status.signal(),
        });
        if let Err(e) = incidents.record(
            IncidentKind::Panic,
            &format!("daemon exit: {status}"),
            &format!("turbid daemon exited unexpectedly ({status})"),
            Versions {
                turbid: env!("CARGO_PKG_VERSION").to_owned(),
                ..Versions::default()
            },
            Some(fixture),
        ) {
            tracing::info!(error = %e, "could not record the daemon crash");
        }
        restarts.retain(|t| t.elapsed() < RESTART_WINDOW);
        if restarts.len() >= MAX_RESTARTS {
            tracing::info!("daemon keeps crashing; giving up restarting it");
            return;
        }
        restarts.push(Instant::now());
        tokio::time::sleep(Duration::from_millis(500)).await;
        child = match spawn_daemon(&paths, &exe, &cwd, verbose) {
            Ok(c) => c,
            Err(e) => {
                tracing::info!(error = %e, "could not restart the daemon");
                return;
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("--resume"), "--resume");
        assert_eq!(shell_quote("hi there"), "'hi there'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn launch_files_and_runtime_dir_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let launch = Launch::new(
            &paths,
            Path::new("/bin/turbid"),
            "claude".into(),
            false,
            &[],
        );
        launch.write_files(&paths.runtime_dir).unwrap();
        assert_eq!(mode(&paths.runtime_dir), 0o700);
        assert_eq!(mode(&launch.mcp_path), 0o600);
        assert_eq!(mode(&launch.settings_path), 0o600);
    }

    #[test]
    fn skill_body_has_no_frontmatter() {
        let body = skill_body();
        assert!(body.starts_with("# Delegating to local models with turbid"));
        assert!(!body.contains("name: turbid-delegate"));
    }
}
