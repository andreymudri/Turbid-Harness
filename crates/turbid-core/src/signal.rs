//! The signals Turbid's programs handle, and what stands for them on Windows.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// SIGTERM; on Windows the system shutting down.
    Terminate,
    /// SIGHUP; on Windows the console window closing.
    Hangup,
    /// SIGINT; on Windows Ctrl+C.
    Interrupt,
    /// SIGQUIT; on Windows Ctrl+Break.
    Quit,
    /// SIGTSTP. Windows has no job control: it never comes.
    Suspend,
    /// SIGCONT. Never on Windows.
    Continue,
}

#[cfg(unix)]
pub struct Signal(tokio::signal::unix::Signal);

#[cfg(unix)]
impl Signal {
    pub async fn recv(&mut self) -> Option<()> {
        self.0.recv().await
    }
}

/// Handles `kind` from now on: it no longer ends the process.
#[cfg(unix)]
pub fn listen(kind: Kind) -> std::io::Result<Signal> {
    use tokio::signal::unix::{SignalKind, signal};
    // Signal numbers differ between Linux and the BSDs (macOS).
    let linux = cfg!(any(target_os = "linux", target_os = "android"));
    signal(match kind {
        Kind::Terminate => SignalKind::terminate(),
        Kind::Hangup => SignalKind::hangup(),
        Kind::Interrupt => SignalKind::interrupt(),
        Kind::Quit => SignalKind::quit(),
        Kind::Suspend => SignalKind::from_raw(if linux { 20 } else { 18 }),
        Kind::Continue => SignalKind::from_raw(if linux { 18 } else { 19 }),
    })
    .map(Signal)
}

#[cfg(windows)]
pub enum Signal {
    Shutdown(tokio::signal::windows::CtrlShutdown),
    Close(tokio::signal::windows::CtrlClose),
    C(tokio::signal::windows::CtrlC),
    Break(tokio::signal::windows::CtrlBreak),
    Never,
}

#[cfg(windows)]
impl Signal {
    pub async fn recv(&mut self) -> Option<()> {
        match self {
            Self::Shutdown(s) => s.recv().await,
            Self::Close(s) => s.recv().await,
            Self::C(s) => s.recv().await,
            Self::Break(s) => s.recv().await,
            Self::Never => std::future::pending().await,
        }
    }
}

/// Handles `kind` from now on: it no longer ends the process (closing the console still
/// does, a few seconds later).
#[cfg(windows)]
pub fn listen(kind: Kind) -> std::io::Result<Signal> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
    Ok(match kind {
        Kind::Terminate => Signal::Shutdown(ctrl_shutdown()?),
        Kind::Hangup => Signal::Close(ctrl_close()?),
        Kind::Interrupt => Signal::C(ctrl_c()?),
        Kind::Quit => Signal::Break(ctrl_break()?),
        Kind::Suspend | Kind::Continue => Signal::Never,
    })
}
