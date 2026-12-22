//! Searching the transcript (Ctrl+F): which blocks hold the text, newest last.

use crate::transcript::{Kind, Transcript};

/// Indexes of the blocks whose text contains `query`, ignoring case.
pub fn hits(t: &Transcript, query: &str) -> Vec<usize> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    t.blocks
        .iter()
        .enumerate()
        // Thinking is in the right column, not the conversation, unless details are on: a hit
        // there would jump to nothing.
        .filter(|(_, b)| t.detail || !matches!(b.kind, Kind::Thinking { .. }))
        .filter(|(_, b)| text_of(&b.kind).is_some_and(|s| s.to_lowercase().contains(&q)))
        .map(|(i, _)| i)
        .collect()
}

fn text_of(k: &Kind) -> Option<String> {
    match k {
        Kind::User { text, .. } | Kind::Assistant { text, .. } | Kind::Thinking { text, .. } => {
            Some(text.clone())
        }
        Kind::Notice { text, .. } => Some(text.clone()),
        Kind::Tool(t) => Some(format!(
            "{} {} {}",
            t.name,
            t.input,
            t.output.as_ref().map(|o| o.0.as_str()).unwrap_or_default()
        )),
        Kind::Unsupported { kind } => Some(kind.clone()),
        Kind::Turn(_) | Kind::TakenBack => None,
    }
}

/// An open transcript search.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Search {
    pub query: String,
    pub hits: Vec<usize>,
    /// Index into `hits` of the one shown, counted from the newest.
    pub current: usize,
}
