//! Prefix-cache monitor: compares a request's prompt segments (model, system, tools, each
//! message) with the previous request of the same session on the same local backend,
//! estimates the tokens the server can reuse, and names the cause when more than
//! `prefix_cache.min_missed_tokens` must be reprocessed. Only hashes and token estimates are
//! stored, never prompt text.
//! Design adapted from jcode's `crates/jcode-base/src/kv_cache_monitor.rs` (MIT, (c) 2025 Jeremy Huang).

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;
use sha2::{Digest, Sha256};
use turbid_core::protocol::{PrefixMissCause, PrefixReuse};

/// Most (session, backend) shapes kept; the least recently used is dropped past this.
const MAX_SESSIONS: usize = 256;

/// Hash and token estimate of one prompt segment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    hash: [u8; 32],
    tokens: u32,
}

#[derive(Debug)]
struct Shape {
    segments: Vec<Segment>,
    last_used: u64,
}

#[derive(Debug, Default)]
struct State {
    shapes: HashMap<(String, String), Shape>,
    last_session: HashMap<String, String>,
    tick: u64,
}

/// Per (session, backend) prompt shapes and, per backend, the session it served last.
#[derive(Debug, Default)]
pub struct PrefixMonitor {
    state: Mutex<State>,
}

impl PrefixMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `body` about to go to `backend` for `session` and estimate reuse against the
    /// previous request of that session on that backend. `min_missed` is
    /// `prefix_cache.min_missed_tokens`.
    pub fn observe(
        &self,
        session: Option<&str>,
        backend: &str,
        body: &Value,
        min_missed: u32,
    ) -> PrefixReuse {
        let segments = segments_of(body);
        let total: u32 = segments.iter().map(|s| s.tokens).sum();
        let (mut reused, mut cause) = (0, None);
        if let Some(session) = session {
            let key = (session.to_string(), backend.to_string());
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let st = &mut *guard;
            st.tick += 1;
            let evicted = st
                .last_session
                .get(backend)
                .is_some_and(|last| last != session);
            let prev_len = st.shapes.get(&key).map(|prev| prev.segments.len());
            let differs = st
                .shapes
                .get(&key)
                .map(|prev| first_difference(&prev.segments, &segments));
            // The previous request is a prefix of this one: new tokens are growth, not a miss.
            let pure_append = differs.is_some() && differs == prev_len;
            let reusable_until = differs.unwrap_or(0);
            // A changed model reuses nothing, whatever follows it.
            let model_changed = differs == Some(0);
            if !model_changed {
                reused = segments.iter().take(reusable_until).map(|s| s.tokens).sum();
            }
            if total.saturating_sub(reused) >= min_missed {
                cause = match differs {
                    None => Some(PrefixMissCause::FirstRequest),
                    Some(_) if evicted => Some(PrefixMissCause::EvictedByOtherSession),
                    Some(_) if pure_append => None,
                    Some(_) if model_changed => Some(PrefixMissCause::ModelChanged),
                    Some(1) => Some(PrefixMissCause::SystemChanged),
                    Some(2) => Some(PrefixMissCause::ToolsChanged),
                    Some(_) => Some(PrefixMissCause::HistoryRewritten),
                };
            }
            let tick = st.tick;
            st.shapes.insert(
                key,
                Shape {
                    segments,
                    last_used: tick,
                },
            );
            st.last_session
                .insert(backend.to_string(), session.to_string());
            while st.shapes.len() > MAX_SESSIONS {
                let oldest = st
                    .shapes
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(k) => st.shapes.remove(&k),
                    None => break,
                };
            }
        }
        PrefixReuse {
            reused_tokens: reused,
            total_tokens: total,
            cause,
            reported_cache_read: None,
        }
    }

    /// Attach `usage.cache_read_input_tokens` from the answer when present.
    pub fn reported(reuse: &mut PrefixReuse, usage: &Value) {
        if let Some(n) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            reuse.reported_cache_read = Some(u32::try_from(n).unwrap_or(u32::MAX));
        }
    }
}

/// Index of the first segment that differs from the previous request's, or the shorter
/// length when one is a prefix of the other (a pure append is not a miss).
fn first_difference(prev: &[Segment], now: &[Segment]) -> usize {
    prev.iter()
        .zip(now)
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| prev.len().min(now.len()))
}

fn segment(v: &Value) -> Segment {
    let text = v.to_string();
    Segment {
        hash: Sha256::digest(text.as_bytes()).into(),
        tokens: u32::try_from(text.chars().count().div_ceil(4)).unwrap_or(u32::MAX),
    }
}

/// `model`, `system`, `tools`, then each message, in that order.
fn segments_of(body: &Value) -> Vec<Segment> {
    let get = |k: &str| body.get(k).unwrap_or(&Value::Null).clone();
    let mut out = vec![
        segment(&get("model")),
        segment(&get("system")),
        segment(&get("tools")),
    ];
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        out.extend(msgs.iter().map(segment));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn filler(n: usize) -> String {
        "x".repeat(n)
    }

    fn body(model: &str, system: &str, tools: Value, msgs: &[&str]) -> Value {
        let messages: Vec<Value> = msgs
            .iter()
            .enumerate()
            .map(|(i, m)| json!({"role": if i % 2 == 0 {"user"} else {"assistant"}, "content": m}))
            .collect();
        json!({"model": model, "system": system, "tools": tools, "messages": messages})
    }

    fn big() -> String {
        filler(8000)
    }

    #[test]
    fn first_request_reuses_nothing_and_says_so() {
        let m = PrefixMonitor::new();
        let b = body("m", &big(), json!([]), &["hi"]);
        let r = m.observe(Some("s"), "ollama", &b, 1024);
        assert_eq!(r.reused_tokens, 0);
        assert!(r.total_tokens >= 2000);
        assert_eq!(r.cause, Some(PrefixMissCause::FirstRequest));
    }

    #[test]
    fn a_small_first_request_is_below_the_threshold() {
        let m = PrefixMonitor::new();
        let b = body("m", "sys", json!([]), &["hi"]);
        assert_eq!(m.observe(Some("s"), "o", &b, 1024).cause, None);
    }

    #[test]
    fn append_only_conversation_reuses_all_previous_segments() {
        let m = PrefixMonitor::new();
        let sys = big();
        let a = body("m", &sys, json!([]), &["one"]);
        let first = m.observe(Some("s"), "o", &a, 1024);
        let b = body("m", &sys, json!([]), &["one", "two", "three"]);
        let r = m.observe(Some("s"), "o", &b, 1024);
        assert_eq!(r.reused_tokens, first.total_tokens);
        assert!(r.total_tokens > r.reused_tokens);
        assert_eq!(r.cause, None);
    }

    #[test]
    fn edited_system_prompt_is_system_changed() {
        let m = PrefixMonitor::new();
        let tools = json!([{"name": "t", "description": filler(4000)}]);
        m.observe(
            Some("s"),
            "o",
            &body("m", &big(), tools.clone(), &["a"]),
            1024,
        );
        let sys2 = format!("{}!", big());
        let r = m.observe(Some("s"), "o", &body("m", &sys2, tools, &["a"]), 1024);
        assert_eq!(r.cause, Some(PrefixMissCause::SystemChanged));
        assert!(r.reused_tokens < 10);
    }

    #[test]
    fn tool_list_change_is_tools_changed_and_keeps_the_system() {
        let m = PrefixMonitor::new();
        let sys = big();
        m.observe(
            Some("s"),
            "o",
            &body("m", &sys, json!([{"name": "a", "d": filler(6000)}]), &["a"]),
            1024,
        );
        let r = m.observe(
            Some("s"),
            "o",
            &body("m", &sys, json!([{"name": "b", "d": filler(6000)}]), &["a"]),
            1024,
        );
        assert_eq!(r.cause, Some(PrefixMissCause::ToolsChanged));
        assert!(r.reused_tokens >= 2000, "system is still reused");
    }

    #[test]
    fn history_edit_in_the_middle_is_history_rewritten() {
        let m = PrefixMonitor::new();
        let (p, q) = (filler(6000), filler(6000));
        m.observe(
            Some("s"),
            "o",
            &body("m", "sys", json!([]), &["a", &p, "c"]),
            1024,
        );
        let edited = format!("{q}!");
        let r = m.observe(
            Some("s"),
            "o",
            &body("m", "sys", json!([]), &["a", &edited, "c"]),
            1024,
        );
        assert_eq!(r.cause, Some(PrefixMissCause::HistoryRewritten));
    }

    #[test]
    fn large_pure_append_has_no_cause() {
        let m = PrefixMonitor::new();
        let sys = filler(4000);
        m.observe(Some("s"), "o", &body("m", &sys, json!([]), &["hi"]), 1024);
        let big_tail = filler(20000);
        let r = m.observe(
            Some("s"),
            "o",
            &body("m", &sys, json!([]), &["hi", "ok", &big_tail]),
            1024,
        );
        assert_eq!(r.cause, None);
        assert!(r.total_tokens - r.reused_tokens >= 1024);
    }

    #[test]
    fn another_session_in_between_is_eviction() {
        let m = PrefixMonitor::new();
        let sys = big();
        let a = body("m", &sys, json!([]), &["one"]);
        m.observe(Some("s1"), "o", &a, 1024);
        m.observe(
            Some("s2"),
            "o",
            &body("m", "other", json!([]), &["z"]),
            1024,
        );
        let b = body("m", &sys, json!([]), &["one", &filler(6000)]);
        let r = m.observe(Some("s1"), "o", &b, 1024);
        assert_eq!(r.cause, Some(PrefixMissCause::EvictedByOtherSession));
    }

    #[test]
    fn model_switch_reuses_nothing() {
        let m = PrefixMonitor::new();
        let sys = big();
        m.observe(Some("s"), "o", &body("m1", &sys, json!([]), &["a"]), 1024);
        let r = m.observe(Some("s"), "o", &body("m2", &sys, json!([]), &["a"]), 1024);
        assert_eq!(r.reused_tokens, 0);
        assert_eq!(r.cause, Some(PrefixMissCause::ModelChanged));
    }

    #[test]
    fn below_threshold_has_no_cause() {
        let m = PrefixMonitor::new();
        m.observe(Some("s"), "o", &body("m", "a", json!([]), &["x"]), 1024);
        let r = m.observe(Some("s"), "o", &body("m", "b", json!([]), &["x"]), 1024);
        assert_eq!(r.cause, None);
    }

    #[test]
    fn no_session_keeps_no_state() {
        let m = PrefixMonitor::new();
        let b = body("m", &big(), json!([]), &["x"]);
        let r1 = m.observe(None, "o", &b, 1024);
        let r2 = m.observe(None, "o", &b, 1024);
        assert_eq!((r1.cause, r2.cause, r2.reused_tokens), (None, None, 0));
        assert!(m.state.lock().unwrap().shapes.is_empty());
    }

    #[test]
    fn sessions_are_bounded_and_lru() {
        let m = PrefixMonitor::new();
        let b = body("m", "sys", json!([]), &["x"]);
        for i in 0..(MAX_SESSIONS + 10) {
            m.observe(Some(&format!("s{i}")), "o", &b, 1024);
        }
        let st = m.state.lock().unwrap();
        assert_eq!(st.shapes.len(), MAX_SESSIONS);
        assert!(!st.shapes.contains_key(&("s0".to_string(), "o".to_string())));
        assert!(
            st.shapes
                .contains_key(&(format!("s{}", MAX_SESSIONS + 9), "o".to_string()))
        );
    }

    #[test]
    fn reported_reads_cache_read_input_tokens() {
        let mut r = PrefixReuse {
            reused_tokens: 1,
            total_tokens: 2,
            cause: None,
            reported_cache_read: None,
        };
        PrefixMonitor::reported(&mut r, &json!({"input_tokens": 5}));
        assert_eq!(r.reported_cache_read, None);
        PrefixMonitor::reported(&mut r, &json!({"cache_read_input_tokens": 1234}));
        assert_eq!(r.reported_cache_read, Some(1234));
    }
}
