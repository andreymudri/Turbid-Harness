//! The Turbid daemon (ADR-003, ADR-021): control socket, backends, GPU scheduler, traces,
//! incidents. Implemented by plan task T6.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use turbid_backends::backend::Backend;
use turbid_backends::gpu::GpuProbe;
use turbid_core::paths::Paths;

pub struct DaemonOptions {
    pub paths: Paths,
    /// Directory used to find the repo `.turbid.toml` (usually the cwd at start).
    pub start_dir: PathBuf,
    /// Pre-bound listener (systemd socket activation); `None` binds `paths.control_socket()`.
    pub listener: Option<std::os::unix::net::UnixListener>,
    /// `None` uses the nvidia-smi probe when `features.gpu_scheduler` is on.
    pub gpu: Option<Arc<dyn GpuProbe>>,
    /// Test hook: use these backends instead of building them from config.
    pub backends: Option<BTreeMap<String, Arc<dyn Backend>>>,
    /// Exit after this long with no connected clients and no in-flight work.
    pub idle_exit: Option<Duration>,
}

/// Run until `shutdown` is requested, a signal arrives, or `idle_exit` elapses.
pub async fn run(_opts: DaemonOptions) -> anyhow::Result<()> {
    todo!("plan task T6")
}

/// Take a listener passed by systemd (`LISTEN_FDS`), if any.
pub fn listener_from_env() -> anyhow::Result<Option<std::os::unix::net::UnixListener>> {
    todo!("plan task T6")
}
