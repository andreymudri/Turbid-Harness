//! Shared types, configuration, control protocol and stores for Turbid.
//!
//! Contracts in `types`, `config` (the structs), `protocol` and `paths` are fixed by the
//! architecture (docs/specs/2026-12-10-turbid-architecture.md). Behaviour lives in the
//! modules each plan task owns.

pub mod budget;
pub mod chat_keys;
pub mod claude_plugins;
pub mod client;
pub mod command_risk;
pub mod config;
pub mod fsutil;
pub mod gates;
pub mod guard;
pub mod incident;
pub mod ipc;
pub mod manifests;
pub mod navigate;
pub mod otlp;
pub mod paths;
pub mod platform;
pub mod plugin;
pub mod privacy;
pub mod probe;
pub mod protocol;
pub mod router;
pub mod schema_dialect;
pub mod shadow;
pub mod signal;
pub mod trace;
pub mod trust;
pub mod tuner;
pub mod types;
