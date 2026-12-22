//! SSH tunnels for backends with `ssh` set (spec
//! `docs/specs/2026-12-19-remote-and-openai-backends-design.md`, item 4): the daemon runs the
//! system `ssh -N -L` to the destination, restarts it with backoff when it exits, and the
//! backend's adapter talks to the forwarded loopback port.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncBufReadExt as _;

/// The first wait before restarting an ssh that exited.
pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest wait between restarts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A tunnel up this long starts its backoff over.
pub const STABLE_AFTER: Duration = Duration::from_secs(300);
/// How much of ssh's stderr is kept.
const STDERR_TAIL: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelState {
    /// ssh is running and the forward does not answer yet.
    Starting,
    /// The forwarded port accepts connections.
    Up,
    /// ssh is not running; it restarts in `retry_in`.
    Down { detail: String, retry_in: Duration },
}

impl TunnelState {
    /// The state as a user reads it: `up`, `starting`, `restarting in 4s: <detail>`.
    pub fn describe(&self) -> String {
        match self {
            Self::Starting => "starting".to_owned(),
            Self::Up => "up".to_owned(),
            Self::Down { detail, retry_in } => {
                format!("restarting in {}s: {detail}", retry_in.as_secs().max(1))
            }
        }
    }
}

/// The pids of every ssh this daemon runs, mirrored to the pid file.
static LIVE: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

fn live() -> std::sync::MutexGuard<'static, BTreeSet<u32>> {
    LIVE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_pidfile(pidfile: &Path) {
    let text: String = live().iter().map(|p| format!("{p}\n")).collect();
    if let Err(e) = std::fs::write(pidfile, text) {
        tracing::warn!(error = %e, file = %pidfile.display(), "could not write the tunnel pid file");
    }
}

/// One supervised ssh forward. Dropping it stops ssh.
pub struct Tunnel {
    local_port: u16,
    path: String,
    state: Arc<Mutex<TunnelState>>,
    pid: Arc<AtomicU32>,
    pidfile: PathBuf,
    task: tokio::task::AbortHandle,
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel")
            .field("local_port", &self.local_port)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

/// `url`'s host, port (default 80) and path, for `-L` and the local URL.
fn split_url(url: &str) -> anyhow::Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow::anyhow!("the ssh tunnel carries plain HTTP; use http:// in url"))?;
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')),
        None => (rest, ""),
    };
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("url {url}: unclosed [ in the host"))?;
        (h.to_owned(), after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_owned(), Some(p)),
            None => (authority.to_owned(), None),
        }
    };
    let port = match port {
        Some(p) => p
            .parse()
            .map_err(|_| anyhow::anyhow!("url {url}: the port is not a number"))?,
        None => 80,
    };
    if host.is_empty() {
        anyhow::bail!("url {url} names no host");
    }
    Ok((host, port, path.to_owned()))
}

/// The ssh arguments for forwarding `127.0.0.1:<local_port>` to `host:port` on `dest`.
fn ssh_args(dest: &str, local_port: u16, host: &str, port: u16) -> Vec<String> {
    let target_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let mut args: Vec<String> = ["-N", "-T"].iter().map(|s| (*s).to_owned()).collect();
    for opt in [
        "BatchMode=yes",
        "ExitOnForwardFailure=yes",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        "StrictHostKeyChecking=accept-new",
        // A user's ControlMaster setting would hand the forward to a shared master that
        // outlives this process; the tunnel must live and die with its own ssh.
        "ControlMaster=no",
        "ControlPath=none",
    ] {
        args.push("-o".to_owned());
        args.push(opt.to_owned());
    }
    args.push("-L".to_owned());
    args.push(format!("127.0.0.1:{local_port}:{target_host}:{port}"));
    // The destination is checked at config load never to start with `-`.
    args.push(dest.to_owned());
    args
}

/// The wait before restarting ssh after a run that lasted `up_for`, given the previous
/// wait `last`: `first` for the first restart and after a stable run, else twice `last` up
/// to [`MAX_BACKOFF`].
pub fn next_backoff(last: Option<Duration>, up_for: Duration, first: Duration) -> Duration {
    match last {
        Some(last) if up_for < STABLE_AFTER => (last * 2).min(MAX_BACKOFF),
        _ => first,
    }
}

fn free_port() -> anyhow::Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| anyhow::anyhow!("could not find a free local port for the tunnel: {e}"))?;
    Ok(l.local_addr()?.port())
}

impl Tunnel {
    /// Picks a free loopback port and starts supervising the system `ssh` forwarding it to
    /// `url`'s host and port on `dest`. Needs a tokio runtime.
    pub fn start(dest: &str, url: &str, pidfile: PathBuf) -> anyhow::Result<Self> {
        Self::start_with(PathBuf::from("ssh"), dest, url, pidfile, FIRST_BACKOFF)
    }

    /// [`Tunnel::start`] with another ssh binary and first backoff, for tests.
    pub fn start_with(
        binary: PathBuf,
        dest: &str,
        url: &str,
        pidfile: PathBuf,
        first_backoff: Duration,
    ) -> anyhow::Result<Self> {
        let (host, port, path) = split_url(url)?;
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| anyhow::anyhow!("an ssh tunnel needs the daemon's runtime"))?;
        let local_port = free_port()?;
        let args = ssh_args(dest, local_port, &host, port);
        let state = Arc::new(Mutex::new(TunnelState::Starting));
        let pid = Arc::new(AtomicU32::new(0));
        let task = runtime
            .spawn(supervise(
                binary,
                args,
                local_port,
                state.clone(),
                pid.clone(),
                pidfile.clone(),
                first_backoff,
            ))
            .abort_handle();
        Ok(Self {
            local_port,
            path,
            state,
            pid,
            pidfile,
            task,
        })
    }

    /// `http://127.0.0.1:<port>` plus the configured URL's path.
    pub fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.local_port, self.path)
    }

    pub fn state(&self) -> TunnelState {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        // Aborting drops the running child, and `kill_on_drop` kills it.
        self.task.abort();
        let pid = self.pid.swap(0, Ordering::SeqCst);
        if pid != 0 {
            live().remove(&pid);
            write_pidfile(&self.pidfile);
        }
    }
}

fn set(state: &Mutex<TunnelState>, s: TunnelState) {
    *state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = s;
}

async fn supervise(
    binary: PathBuf,
    args: Vec<String>,
    local_port: u16,
    state: Arc<Mutex<TunnelState>>,
    pid: Arc<AtomicU32>,
    pidfile: PathBuf,
    first: Duration,
) {
    let mut last_wait: Option<Duration> = None;
    loop {
        set(&state, TunnelState::Starting);
        let started = Instant::now();
        let spawned = tokio::process::Command::new(&binary)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let detail = match spawned {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "ssh not found".to_owned(),
            Err(e) => format!("could not start ssh: {e}"),
            Ok(mut child) => {
                if let Some(id) = child.id() {
                    pid.store(id, Ordering::SeqCst);
                    live().insert(id);
                    write_pidfile(&pidfile);
                }
                let tail = Arc::new(Mutex::new(String::new()));
                let reader = child.stderr.take().map(|err| {
                    let tail = tail.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(err).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let mut t = tail
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            t.push_str(&line);
                            t.push('\n');
                            if t.len() > STDERR_TAIL {
                                let cut = t.len() - STDERR_TAIL;
                                let cut =
                                    (cut..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(0);
                                t.drain(..cut);
                            }
                        }
                    })
                });
                let up = async {
                    loop {
                        if tokio::net::TcpStream::connect(("127.0.0.1", local_port))
                            .await
                            .is_ok()
                        {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                };
                let status = tokio::select! {
                    s = child.wait() => s,
                    () = up => {
                        set(&state, TunnelState::Up);
                        child.wait().await
                    }
                };
                if let Some(r) = reader {
                    let _ = r.await;
                }
                let id = pid.swap(0, Ordering::SeqCst);
                if id != 0 {
                    live().remove(&id);
                    write_pidfile(&pidfile);
                }
                let last = tail
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(str::to_owned);
                match (last, status) {
                    (Some(l), _) => l,
                    (None, Ok(s)) => format!("ssh exited with {s}"),
                    (None, Err(e)) => format!("could not wait for ssh: {e}"),
                }
            }
        };
        let backoff = next_backoff(last_wait, started.elapsed(), first);
        last_wait = Some(backoff);
        tracing::warn!(detail = %detail, retry_in_s = backoff.as_secs_f64(), "ssh tunnel down");
        set(
            &state,
            TunnelState::Down {
                detail,
                retry_in: backoff,
            },
        );
        tokio::time::sleep(backoff).await;
    }
}

/// Kills the ssh processes a previous daemon left running, by the pids in `pidfile`: only
/// those whose command line names `ssh` and forwards `-L 127.0.0.1:…`. Removes the file.
pub fn kill_stale(pidfile: &Path) {
    let Ok(text) = std::fs::read_to_string(pidfile) else {
        return;
    };
    for pid in text.lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
        if is_our_ssh(pid) {
            tracing::info!(pid, "stopping an ssh tunnel left by an earlier daemon");
            turbid_core::platform::signal_process(pid, "TERM");
        }
    }
    let _ = std::fs::remove_file(pidfile);
}

/// The command line comes from WMI, asked through PowerShell: slow, but only when a daemon
/// was killed with tunnels open.
#[cfg(windows)]
fn is_our_ssh(pid: u32) -> bool {
    let ask = format!("(Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}').CommandLine");
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ask])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| ssh_forward_line(&String::from_utf8_lossy(&o.stdout)))
}

/// Whether a Windows command line runs `ssh` with a forward from loopback.
#[cfg(any(windows, test))]
fn ssh_forward_line(line: &str) -> bool {
    let line = line.trim();
    let program = match line.strip_prefix('"') {
        Some(rest) => rest.split('"').next(),
        None => line.split_whitespace().next(),
    };
    let name = program
        .and_then(|p| p.rsplit(['\\', '/']).next())
        .unwrap_or_default()
        .to_ascii_lowercase();
    (name == "ssh" || name == "ssh.exe") && line.contains(" -L 127.0.0.1:")
}

#[cfg(not(windows))]
fn is_our_ssh(pid: u32) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let args: Vec<String> = raw
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let names_ssh = args
        .iter()
        .take(2)
        .any(|a| Path::new(a).file_name().is_some_and(|n| n == "ssh"));
    let forwards = args
        .windows(2)
        .any(|w| w[0] == "-L" && w[1].starts_with("127.0.0.1:"));
    names_ssh && forwards
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_url_reads_host_port_and_path() {
        assert_eq!(
            split_url("http://127.0.0.1:8000/v1/").unwrap(),
            ("127.0.0.1".into(), 8000, "/v1".into())
        );
        assert_eq!(
            split_url("http://gpu.lan").unwrap(),
            ("gpu.lan".into(), 80, String::new())
        );
        assert_eq!(
            split_url("http://[::1]:9").unwrap(),
            ("::1".into(), 9, String::new())
        );
        assert!(split_url("https://h:1").is_err());
        assert!(split_url("http://h:x").is_err());
    }

    #[test]
    fn a_windows_command_line_is_matched_on_program_and_forward() {
        let fwd = "-N -T -L 127.0.0.1:4000:127.0.0.1:8000 dgx";
        for exe in [
            "ssh",
            r"C:\Windows\System32\OpenSSH\ssh.exe",
            r#""C:\Program Files\Git\usr\bin\ssh.exe""#,
        ] {
            assert!(ssh_forward_line(&format!("{exe} {fwd}\r\n")), "{exe}");
        }
        assert!(!ssh_forward_line(&format!("notssh.exe {fwd}")));
        assert!(!ssh_forward_line("ssh.exe user@host"));
        assert!(!ssh_forward_line(""));
    }

    #[test]
    fn ssh_args_forward_the_local_port() {
        let a = ssh_args("dgx", 4000, "127.0.0.1", 8000);
        assert_eq!(
            a.join(" "),
            "-N -T -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 \
             -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new \
             -o ControlMaster=no -o ControlPath=none \
             -L 127.0.0.1:4000:127.0.0.1:8000 dgx"
        );
        assert!(ssh_args("d", 1, "::1", 2).contains(&"127.0.0.1:1:[::1]:2".to_owned()));
    }

    #[test]
    fn backoff_doubles_to_a_cap_and_resets_after_a_stable_run() {
        let first = Duration::from_secs(1);
        assert_eq!(next_backoff(None, Duration::ZERO, first), first);
        assert_eq!(
            next_backoff(Some(first), Duration::ZERO, first),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_backoff(Some(Duration::from_secs(40)), Duration::ZERO, first),
            MAX_BACKOFF
        );
        assert_eq!(
            next_backoff(
                Some(MAX_BACKOFF),
                STABLE_AFTER - Duration::from_secs(1),
                first
            ),
            MAX_BACKOFF
        );
        assert_eq!(next_backoff(Some(MAX_BACKOFF), STABLE_AFTER, first), first);
    }

    #[test]
    fn describe_reads_well() {
        assert_eq!(TunnelState::Up.describe(), "up");
        assert_eq!(
            TunnelState::Down {
                detail: "ssh not found".into(),
                retry_in: Duration::from_secs(4)
            }
            .describe(),
            "restarting in 4s: ssh not found"
        );
    }
}
