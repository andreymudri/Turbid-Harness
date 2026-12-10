//! GPU probe (ADR-018): VRAM free and foreign processes holding the GPU.
//! Implemented by plan task T5.

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GpuSnapshot {
    pub name: Option<String>,
    pub total_mb: u64,
    pub free_mb: u64,
    /// Processes other than known inference servers, with MB used.
    pub foreign: Vec<(String, u64)>,
}

#[async_trait::async_trait]
pub trait GpuProbe: Send + Sync {
    async fn snapshot(&self) -> anyhow::Result<Option<GpuSnapshot>>;
}
