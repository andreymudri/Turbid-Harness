//! Socket client for the control protocol. Implemented by plan task T2.

use crate::protocol::{Event, InferRequest, InferResponse, Inference, StatusReport, TraceRecord};
use std::path::PathBuf;

pub struct ControlClient {
    pub socket: PathBuf,
}

impl ControlClient {
    /// Connect and exchange `hello`. Errors if no daemon listens.
    pub async fn connect(_socket: PathBuf, _client: &str) -> anyhow::Result<Self> {
        todo!("plan task T2")
    }
    pub async fn status(&self) -> anyhow::Result<StatusReport> {
        todo!("plan task T2")
    }
    pub async fn recent_traces(&self, _limit: u32) -> anyhow::Result<Vec<TraceRecord>> {
        todo!("plan task T2")
    }
    pub async fn set_live(&self, _key: &str, _value: serde_json::Value) -> anyhow::Result<()> {
        todo!("plan task T2")
    }
    /// Opens a second connection and yields events until it closes.
    pub async fn subscribe(&self) -> anyhow::Result<tokio::sync::mpsc::Receiver<Event>> {
        todo!("plan task T2")
    }
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        todo!("plan task T2")
    }
}

#[async_trait::async_trait]
impl Inference for ControlClient {
    async fn infer(&self, _req: InferRequest) -> anyhow::Result<InferResponse> {
        todo!("plan task T2")
    }
}
