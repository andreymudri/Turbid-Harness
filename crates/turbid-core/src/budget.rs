//! How much input fits a local model's context, and cutting text to fit. The daemon's
//! `infer` estimates 4 characters a token and refuses a prompt over the backend's context;
//! these helpers keep callers under it.

/// Said after an answer whose prompt the local server likely cut.
pub const TRUNCATED_NOTE: &str =
    "(The local model's context may have cut this prompt; the answer may miss part of it.)";

/// Characters used when the context is unknown.
pub const UNKNOWN_CONTEXT_CHARS: usize = 200 * 1024;

/// Tokens kept free for the answer and the system prompt.
const RESERVE_TOKENS: u32 = 3072;

/// How many characters of input fit `context` tokens, at 4 characters a token with a 10%
/// margin; [`UNKNOWN_CONTEXT_CHARS`] when it is unknown. At least 1024 tokens' worth.
pub fn budget_chars(context: Option<u32>) -> usize {
    match context {
        None => UNKNOWN_CONTEXT_CHARS,
        Some(c) => {
            let tokens = c.saturating_sub(RESERVE_TOKENS).max(1024);
            usize::try_from(tokens).unwrap_or(usize::MAX) * 4 * 9 / 10
        }
    }
}

/// `text` when it fits `budget` bytes; else its first third and last two thirds (the end of
/// a log is where the error usually is) joined by `[… N bytes omitted …]`, cut on character
/// boundaries. The flag says whether anything was cut.
pub fn head_and_tail(text: &str, budget: usize) -> (String, bool) {
    if text.len() <= budget {
        return (text.to_owned(), false);
    }
    let mut head_end = budget / 3;
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - (budget - budget / 3);
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start - head_end;
    (
        format!(
            "{}\n[… {omitted} bytes omitted …]\n{}",
            &text[..head_end],
            &text[tail_start..]
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_follows_the_context() {
        assert_eq!(budget_chars(None), UNKNOWN_CONTEXT_CHARS);
        // (8192 - 3072) * 4 * 0.9
        assert_eq!(budget_chars(Some(8192)), 18_432);
        // A context smaller than the reserve still leaves 1024 tokens' worth.
        assert_eq!(budget_chars(Some(2048)), 3_686);
    }

    #[test]
    fn text_over_the_budget_keeps_its_head_and_its_tail() {
        assert_eq!(head_and_tail("short", 100), ("short".to_owned(), false));
        let text = format!("START{}END", "é".repeat(1000));
        let (cut, was_cut) = head_and_tail(&text, 300);
        assert!(was_cut);
        assert!(cut.starts_with("START"), "{cut}");
        assert!(cut.ends_with("END"), "{cut}");
        assert!(cut.contains("bytes omitted"), "{cut}");
        assert!(cut.len() < 300 + 40, "{}", cut.len());
    }
}
