//! Turbid's MCP server and vault-mcp client (ADR-007, ADR-014, ADR-016).
//! `vault` is plan task T8; `manifest` and `server` are plan task T9.

pub mod manifest;
pub mod server;
pub mod vault;

use std::path::PathBuf;
use turbid_core::paths::Paths;

pub struct McpOptions {
    pub paths: Paths,
    /// Repo root the agents are sandboxed to (cwd of the Claude Code session).
    pub start_dir: PathBuf,
    pub session: Option<String>,
}

/// Serve MCP over stdio until the client disconnects. Connects to the daemon socket.
pub async fn serve_stdio(_opts: McpOptions) -> anyhow::Result<()> {
    todo!("plan task T9")
}
