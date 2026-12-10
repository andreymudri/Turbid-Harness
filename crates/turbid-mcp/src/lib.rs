//! Turbid's MCP server and vault-mcp client (ADR-007, ADR-014, ADR-016).
//! `vault` is plan task T8; `manifest` and `server` are plan task T9.

pub mod manifest;
pub mod server;
pub mod vault;

use std::path::PathBuf;
use std::sync::Arc;
use turbid_core::client::ControlClient;
use turbid_core::config::{self, Sources};
use turbid_core::incident::IncidentLog;
use turbid_core::paths::Paths;
use turbid_core::protocol::{InferRequest, InferResponse, Inference};
use turbid_core::trust::TrustStore;

pub struct McpOptions {
    pub paths: Paths,
    /// Repo root the agents are sandboxed to (cwd of the Claude Code session).
    pub start_dir: PathBuf,
    pub session: Option<String>,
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

    let repo_file = config::find_repo_file(&opts.start_dir);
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
        start_dir: Some(opts.start_dir.clone()),
        live: Default::default(),
        repo_trusted,
    })?;
    for key in &resolved.untrusted_ignored {
        tracing::info!(key, "repo config key ignored until `turbid trust`");
    }

    let inference: Arc<dyn Inference> =
        match ControlClient::connect(opts.paths.control_socket(), "turbid-mcp").await {
            Ok(client) => Arc::new(client),
            Err(e) => {
                tracing::warn!(error = %e, "{DAEMON_DOWN}");
                Arc::new(NoDaemon)
            }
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

    let (manifests, errors) = server::manifests_for(&resolved, &opts.paths.config_dir);
    for e in &errors {
        tracing::warn!("tool manifest skipped: {e}");
    }

    let server = server::TurbidMcp::new(inference, resolved, vault, opts.start_dir, opts.session)
        .with_manifests(manifests)
        .with_incidents(incidents);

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
