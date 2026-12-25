//! Turbid's MCP server and vault-mcp client (ADR-007, ADR-014, ADR-016).
//! `vault` is plan task T8; `manifest` and `server` are plan task T9.

pub mod browse;
pub mod browse_files;
pub mod draft_pr;
pub mod manifest;
pub mod server;
pub mod vault;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use turbid_core::client::ControlClient;
use turbid_core::config::{self, Sources};
use turbid_core::incident::IncidentLog;
use turbid_core::paths::Paths;
use turbid_core::protocol::{InferRequest, InferResponse, Inference};
use turbid_core::trust::TrustStore;

pub struct McpOptions {
    pub paths: Paths,
    /// Working directory of the Claude Code session; the sandbox root is found from here
    /// with [`sandbox_root`].
    pub start_dir: PathBuf,
    pub session: Option<String>,
}

/// The repo the agents are sandboxed to, and whether file tools may run there: the first
/// directory from `cwd` upwards that contains `.git` or `.turbid.toml`. Without one it is
/// `cwd` itself, and file tools are refused when that is `home` or `/`.
pub fn sandbox_root(cwd: &Path, home: Option<&Path>) -> (PathBuf, bool) {
    let marked = cwd
        .ancestors()
        .find(|d| d.join(".git").exists() || d.join(turbid_core::paths::REPO_CONFIG).is_file());
    match marked {
        Some(root) => (root.to_path_buf(), true),
        None => {
            let exposed = cwd.parent().is_none() || home.is_some_and(|h| same_dir(h, cwd));
            (cwd.to_path_buf(), !exposed)
        }
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// What every local call answers when no daemon listened at startup.
pub const DAEMON_DOWN: &str = "turbid daemon is not running; start it with `turbid run`";

/// Stands in for the daemon when it could not be reached.
struct NoDaemon;

#[async_trait::async_trait]
impl Inference for NoDaemon {
    async fn infer(&self, _req: InferRequest) -> anyhow::Result<InferResponse> {
        anyhow::bail!(DAEMON_DOWN)
    }
}

/// Serve MCP over stdio until the client disconnects. Connects to the daemon socket.
///
/// Logs go to stderr only (through `tracing`); stdout carries the MCP protocol.
pub async fn serve_stdio(opts: McpOptions) -> anyhow::Result<()> {
    use rmcp::ServiceExt;

    let home = turbid_core::platform::home_dir();
    let (root, file_tools) = sandbox_root(&opts.start_dir, home.as_deref());
    if !file_tools {
        tracing::warn!(dir = %root.display(), "not inside a project; file tools are off");
    }
    let repo_file = config::find_repo_file(&root);
    let repo_trusted = match &repo_file {
        Some(file) => TrustStore::new(&opts.paths.trust_store())
            .is_trusted(file)
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not read the trust store; treating the repo config as untrusted");
                false
            }),
        None => false,
    };
    let resolved = config::load(&Sources {
        user_file: Some(opts.paths.user_config()),
        start_dir: Some(root.clone()),
        live: Default::default(),
        repo_trusted,
    })?;
    for key in &resolved.untrusted_ignored {
        tracing::info!(key, "repo config key ignored until `turbid trust`");
    }

    let daemon = match ControlClient::connect(opts.paths.control_socket(), "turbid-mcp").await {
        Ok(client) => Some(Arc::new(client)),
        Err(e) => {
            tracing::warn!(error = %e, "{DAEMON_DOWN}");
            None
        }
    };
    let inference: Arc<dyn Inference> = match &daemon {
        Some(client) => client.clone(),
        None => Arc::new(NoDaemon),
    };

    let incidents = IncidentLog::new(&opts.paths.incidents_dir());
    let vault = if resolved.config.features.vault {
        match vault::Vault::connect(&resolved.config.vault).await {
            Ok(v) => Some(Arc::new(v)),
            Err(e) => {
                let kind = server::vault_error_kind(&e);
                tracing::warn!(kind, "vault unavailable; local tools carry on without it");
                record_connect_failure(&incidents, kind);
                None
            }
        }
    } else {
        None
    };

    // Privacy routing records into the same fingerprint store the daemon's proxy reads.
    // Any layer that turned it on keeps it on (`privacy_checked`), so a repo file cannot
    // switch the screening off.
    let privacy = if resolved.privacy_checked() {
        let path = turbid_agents::PrivacyGuard::store_path(&opts.paths);
        let guard =
            turbid_agents::PrivacyGuard::open(resolved.config.privacy.local_only.clone(), &path)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "{e:#}; privacy_routing needs it, so fix it or turn the feature off with `turbid feature privacy_routing off`"
                    )
                })?;
        Some(Arc::new(guard))
    } else {
        None
    };

    let (manifests, errors) = server::manifests_for(&resolved, &opts.paths.config_dir);
    for e in &errors {
        tracing::warn!("tool manifest skipped: {e}");
    }

    let mut server = server::TurbidMcp::new(inference, resolved, vault, root.clone(), opts.session)
        .with_repo_dir(&root)
        .with_privacy(privacy)
        .with_manifests(manifests)
        .with_incidents(incidents)
        .with_draft_pr(draft_pr::DraftPr::from_env()?)
        .with_saved_files(opts.paths.navigate_files());
    if let Some(client) = daemon {
        server = server.with_browser(client);
    }
    if !file_tools {
        server = server.without_file_tools();
    }

    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| anyhow::anyhow!("MCP handshake on stdio failed: {e}; check the MCP client"))?;
    running
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("MCP server stopped unexpectedly: {e}"))?;
    Ok(())
}

fn record_connect_failure(log: &IncidentLog, kind: &str) {
    let versions = turbid_core::incident::Versions {
        turbid: env!("CARGO_PKG_VERSION").to_owned(),
        ..Default::default()
    };
    if let Err(e) = log.record(
        turbid_core::incident::IncidentKind::VaultError,
        &format!("vault_connect:{kind}"),
        &format!("vault could not be connected ({kind})"),
        versions,
        None,
    ) {
        tracing::warn!(error = %e, "could not record the vault incident");
    }
}
