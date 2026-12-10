//! The full-screen TUI (ADR-008, ADR-022). Plan task T10.

use std::path::PathBuf;

pub struct TuiOptions {
    pub socket: PathBuf,
    /// Force the compact 80x24 layout; `None` picks by terminal size.
    pub compact: Option<bool>,
    /// Honour `NO_COLOR` (set by the caller from the environment).
    pub no_color: bool,
}

/// Run until the user quits. Shows onboarding when no daemon answers on `socket`.
pub async fn run(_opts: TuiOptions) -> anyhow::Result<()> {
    todo!("plan task T10")
}
