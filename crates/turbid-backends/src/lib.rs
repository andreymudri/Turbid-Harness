//! Inference backends (local servers and the Anthropic upstream) and the GPU scheduler.

pub mod anthropic;
pub mod backend;
pub mod compat;
pub mod gpu;
pub mod llamacpp;
pub mod ollama;
pub mod openai;
pub mod scheduler;
pub mod sse;
