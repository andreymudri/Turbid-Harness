//! Prefix-cache monitor (stub, filled by a later task): will hold the comparison of a
//! request's prompt segments (system, tools, each message) with the previous request of the
//! same session and local backend, the estimate of tokens the server can reuse, and the cause
//! named when more than `prefix_cache.min_missed_tokens` must be reprocessed.
//! Design adapted from jcode's `crates/jcode-base/src/kv_cache_monitor.rs` (MIT, (c) 2025 Jeremy Huang).
