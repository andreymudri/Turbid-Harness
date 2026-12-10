//! Tool-call repair (ADR-004/005): small local models often write their tool calls as text
//! instead of Anthropic `tool_use` blocks, e.g.
//!
//! ```text
//! <tools>
//! {"name": "glob", "arguments": {"pattern": "**/lib.rs"}}
//! </tools>
//! ```
//!
//! [`extract`] finds such calls in `<tools>`, `<tool_call>` / `<tool_calls>` tags and in
//! fenced ```` ```json ```` blocks holding `{"name": .., "arguments": ..}` or
//! `{"name": .., "input": ..}`, for tool names offered in the request only.

use serde_json::Value;

/// A tool call recovered from a model's text.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub name: String,
    pub input: Value,
}

/// What [`extract`] found in one model response.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Repair {
    /// Well-formed calls to offered tools, in text order.
    pub calls: Vec<Call>,
    /// One message per embedded call that could not be parsed.
    pub malformed: Vec<String>,
    /// The text with every recognised call removed, trimmed.
    pub prose: String,
}

impl Repair {
    /// True when the text held no embedded call worth acting on.
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty() && self.malformed.is_empty()
    }
}

/// Find embedded tool calls in `text`; only names in `offered` count, anything else is ignored.
pub fn extract(text: &str, offered: &[&str]) -> Repair {
    let mut repair = Repair::default();
    // Byte ranges of `text` that held a recognised call, removed from the prose.
    let mut spans: Vec<(usize, usize)> = Vec::new();

    for (start, end, body) in tagged_blocks(text) {
        let before = (repair.calls.len(), repair.malformed.len());
        parse_tagged(strip_fence(body), offered, &mut repair);
        if (repair.calls.len(), repair.malformed.len()) != before {
            spans.push((start, end));
        }
    }
    for (start, end, body) in fenced_blocks(text) {
        if spans.iter().any(|&(s, e)| start < e && s < end) {
            continue;
        }
        // A fence is only a call when it parses as one to an offered tool; anything else is
        // ordinary content the model chose to show.
        let Ok(value) = serde_json::from_str::<Value>(body.trim()) else {
            continue;
        };
        let Value::Object(obj) = &value else {
            continue;
        };
        if !obj.contains_key("arguments") && !obj.contains_key("input") {
            continue;
        }
        if let Some(Ok(call)) = to_call(&value, offered) {
            repair.calls.push(call);
            spans.push((start, end));
        }
    }

    spans.sort_unstable();
    let mut prose = String::new();
    let mut at = 0;
    for (start, end) in spans {
        prose.push_str(&text[at..start]);
        at = end;
    }
    prose.push_str(&text[at..]);
    repair.prose = prose.trim().to_owned();
    repair
}

/// Tag names small models wrap their calls in.
const TAGS: &[&str] = &["tool_calls", "tool_call", "tools"];

/// `(start, end, inner)` for every `<tag>..</tag>` block; an unclosed tag runs to the end.
fn tagged_blocks(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let next = TAGS
            .iter()
            .filter_map(|tag| {
                let open = format!("<{tag}>");
                text[at..].find(&open).map(|i| (at + i, *tag, open.len()))
            })
            .min_by_key(|&(i, _, _)| i);
        let Some((start, tag, open_len)) = next else {
            break;
        };
        let inner_start = start + open_len;
        let close = format!("</{tag}>");
        let (inner_end, end) = match text[inner_start..].find(&close) {
            Some(i) => (inner_start + i, inner_start + i + close.len()),
            None => (text.len(), text.len()),
        };
        out.push((start, end, &text[inner_start..inner_end]));
        at = end;
    }
    out
}

/// `(start, end, inner)` for every ```` ``` ```` / ```` ```json ```` fenced block.
fn fenced_blocks(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = text[at..].find("```") {
        let start = at + i;
        let after = start + 3;
        let line_end = text[after..].find('\n').map_or(text.len(), |j| after + j);
        let lang = text[after..line_end].trim();
        if !(lang.is_empty() || lang.eq_ignore_ascii_case("json")) || line_end == text.len() {
            at = after;
            continue;
        }
        let body_start = line_end + 1;
        let Some(j) = text[body_start..].find("```") else {
            break;
        };
        let body_end = body_start + j;
        out.push((start, body_end + 3, &text[body_start..body_end]));
        at = body_end + 3;
    }
    out
}

/// The inside of a fenced block when `body` is one, else `body`.
fn strip_fence(body: &str) -> &str {
    let t = body.trim();
    let Some(rest) = t.strip_prefix("```") else {
        return t;
    };
    let rest = rest.strip_suffix("```").unwrap_or(rest);
    match rest.find('\n') {
        Some(i) if rest[..i].trim().is_empty() || rest[..i].trim().eq_ignore_ascii_case("json") => {
            &rest[i + 1..]
        }
        _ => rest,
    }
}

/// Parse the body of a tag: one or more JSON values, each an object or an array of them.
fn parse_tagged(body: &str, offered: &[&str], repair: &mut Repair) {
    let mut values = Vec::new();
    for value in serde_json::Deserializer::from_str(body).into_iter::<Value>() {
        match value {
            Ok(v) => values.push(v),
            Err(e) => {
                // Unparseable: a call only when it names an offered tool or no tool at all.
                let named = name_in_text(body);
                if named.is_none_or(|n| offered.contains(&n.as_str())) {
                    repair
                        .malformed
                        .push(format!("embedded tool call is not valid JSON: {e}"));
                }
                break;
            }
        }
    }
    for value in values {
        let items = match value {
            Value::Array(items) => items,
            other => vec![other],
        };
        for item in items {
            match to_call(&item, offered) {
                Some(Ok(call)) => repair.calls.push(call),
                Some(Err(e)) => repair.malformed.push(e),
                None => {}
            }
        }
    }
}

/// A call from `{"name", "arguments" | "input"}`: `None` for a tool that is not offered,
/// `Err` when the object is not a usable call.
fn to_call(value: &Value, offered: &[&str]) -> Option<Result<Call, String>> {
    let Some(name) = value.get("name").and_then(Value::as_str) else {
        return Some(Err(format!("embedded tool call has no \"name\": {value}")));
    };
    if !offered.contains(&name) {
        return None;
    }
    let args = value
        .get("arguments")
        .or_else(|| value.get("input"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));
    let input = match args {
        Value::String(s) => match serde_json::from_str::<Value>(&s) {
            Ok(v) => v,
            Err(e) => {
                return Some(Err(format!(
                    "arguments of embedded {name} call are not valid JSON: {e}"
                )));
            }
        },
        other => other,
    };
    if !input.is_object() {
        return Some(Err(format!(
            "arguments of embedded {name} call must be a JSON object, got {input}"
        )));
    }
    Some(Ok(Call {
        name: name.to_owned(),
        input,
    }))
}

/// The `"name": "<x>"` value in text that does not parse as JSON.
fn name_in_text(text: &str) -> Option<String> {
    let at = text.find("\"name\"")? + "\"name\"".len();
    let rest = text[at..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    rest.find('"').map(|end| rest[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OFFERED: &[&str] = &["read", "grep", "glob", "list"];

    fn call(name: &str, input: Value) -> Call {
        Call {
            name: name.into(),
            input,
        }
    }

    #[test]
    fn tools_tag_with_arguments() {
        let r = extract(
            "<tools>\n{\"name\": \"glob\", \"arguments\": {\"pattern\": \"**/lib.rs\"}}\n</tools>",
            OFFERED,
        );
        assert_eq!(r.calls, vec![call("glob", json!({"pattern": "**/lib.rs"}))]);
        assert!(r.malformed.is_empty());
        assert_eq!(r.prose, "");
    }

    #[test]
    fn tool_call_tag_with_input_and_surrounding_prose() {
        let r = extract(
            "Let me look.\n<tool_call>\n{\"name\": \"read\", \"input\": {\"path\": \"src/lib.rs\"}}\n</tool_call>\nThen I answer.",
            OFFERED,
        );
        assert_eq!(r.calls, vec![call("read", json!({"path": "src/lib.rs"}))]);
        assert_eq!(r.prose, "Let me look.\n\nThen I answer.");
    }

    #[test]
    fn several_calls_in_one_tag_and_across_tags() {
        let r = extract(
            "<tools>\n{\"name\": \"list\", \"arguments\": {}}\n{\"name\": \"grep\", \"arguments\": {\"pattern\": \"fn\"}}\n</tools>\n<tool_call>[{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}]</tool_call>",
            OFFERED,
        );
        assert_eq!(
            r.calls,
            vec![
                call("list", json!({})),
                call("grep", json!({"pattern": "fn"})),
                call("read", json!({"path": "a"})),
            ]
        );
    }

    #[test]
    fn unclosed_tag_runs_to_the_end() {
        let r = extract(
            "<tool_call>{\"name\": \"list\", \"arguments\": {\"path\": \"src\"}}",
            OFFERED,
        );
        assert_eq!(r.calls, vec![call("list", json!({"path": "src"}))]);
    }

    #[test]
    fn arguments_given_as_a_json_string() {
        let r = extract(
            "<tool_call>{\"name\": \"read\", \"arguments\": \"{\\\"path\\\": \\\"x\\\"}\"}</tool_call>",
            OFFERED,
        );
        assert_eq!(r.calls, vec![call("read", json!({"path": "x"}))]);
    }

    #[test]
    fn fenced_json_with_arguments_or_input() {
        let r = extract(
            "I will search.\n```json\n{\"name\": \"grep\", \"arguments\": {\"pattern\": \"main\"}}\n```\nand\n```json\n{\"name\": \"read\", \"input\": {\"path\": \"src/main.rs\"}}\n```",
            OFFERED,
        );
        assert_eq!(
            r.calls,
            vec![
                call("grep", json!({"pattern": "main"})),
                call("read", json!({"path": "src/main.rs"})),
            ]
        );
        assert_eq!(r.prose, "I will search.\n\nand");
    }

    #[test]
    fn fenced_json_inside_a_tag_is_one_call() {
        let r = extract(
            "<tool_call>\n```json\n{\"name\": \"list\", \"arguments\": {}}\n```\n</tool_call>",
            OFFERED,
        );
        assert_eq!(r.calls, vec![call("list", json!({}))]);
    }

    #[test]
    fn fenced_json_that_is_not_a_tool_call_is_left_alone() {
        let text = "The config is:\n```json\n{\"name\": \"turbid\", \"version\": 1}\n```";
        let r = extract(text, OFFERED);
        assert!(r.is_empty(), "{r:?}");
        let r = extract("```json\n{not json\n```", OFFERED);
        assert!(r.is_empty(), "{r:?}");
    }

    #[test]
    fn unknown_tool_names_are_ignored() {
        let r = extract(
            "<tools>{\"name\": \"write\", \"arguments\": {\"path\": \"x\"}}</tools>\n```json\n{\"name\": \"bash\", \"input\": {\"cmd\": \"ls\"}}\n```",
            OFFERED,
        );
        assert!(r.is_empty(), "{r:?}");
        // A malformed call naming an unknown tool is ignored too.
        let r = extract(
            "<tool_call>{\"name\": \"write\", \"arguments\": {</tool_call>",
            OFFERED,
        );
        assert!(r.is_empty(), "{r:?}");
        // Known calls next to unknown ones are kept.
        let r = extract(
            "<tools>{\"name\": \"write\", \"arguments\": {}}\n{\"name\": \"list\", \"arguments\": {}}</tools>",
            OFFERED,
        );
        assert_eq!(r.calls, vec![call("list", json!({}))]);
    }

    #[test]
    fn malformed_json_is_reported() {
        let r = extract(
            "<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": </tool_call>",
            OFFERED,
        );
        assert!(r.calls.is_empty());
        assert_eq!(r.malformed.len(), 1, "{r:?}");
        assert!(!r.is_empty());
        let r = extract("<tools>not json at all</tools>", OFFERED);
        assert_eq!(r.malformed.len(), 1, "{r:?}");
        let r = extract(
            "<tool_call>{\"name\": \"read\", \"arguments\": \"{bad\"}</tool_call>",
            OFFERED,
        );
        assert_eq!(r.malformed.len(), 1, "{r:?}");
        let r = extract("<tool_call>{\"arguments\": {}}</tool_call>", OFFERED);
        assert_eq!(r.malformed.len(), 1, "{r:?}");
        let r = extract(
            "<tool_call>{\"name\": \"read\", \"arguments\": [1]}</tool_call>",
            OFFERED,
        );
        assert_eq!(r.malformed.len(), 1, "{r:?}");
    }

    #[test]
    fn plain_text_has_nothing_to_repair() {
        let r = extract("main is in src/main.rs:1", OFFERED);
        assert!(r.is_empty());
        assert_eq!(r.prose, "main is in src/main.rs:1");
    }
}
