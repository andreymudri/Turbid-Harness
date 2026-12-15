//! Answers from a local model for the chat itself (`/review`, `/recap`), asked through the
//! daemon so they show in `turbid why`. Nothing here goes to Claude.

use crate::transcript::{Kind, Transcript};
use serde_json::json;
use std::path::{Path, PathBuf};
use turbid_core::client::ControlClient;
use turbid_core::protocol::{InferRequest, Inference as _};
use turbid_core::types::{Priority, RequestClass};

/// What a local answer is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Review,
    Recap,
    Btw,
    Handoff,
}

impl Purpose {
    /// The trace origin: `chat:review`, `chat:recap`.
    pub fn origin(self) -> &'static str {
        match self {
            Self::Review => "chat:review",
            Self::Recap => "chat:recap",
            Self::Btw => "chat:btw",
            Self::Handoff => "chat:handoff",
        }
    }
}

pub const REVIEW_SYSTEM: &str = "You review a git diff for bugs. Report only real problems: \
wrong behaviour, crashes, data loss, security holes, missing error handling. One finding per \
line, as `severity path:line — issue — suggestion`, severity high, medium or low, most severe \
first. No preamble and no summary. If there is nothing worth fixing, answer exactly `no findings`.";

pub const RECAP_SYSTEM: &str = "You are given the latest part of a coding session between a user \
and an assistant. In one sentence of at most 30 words, say what the session is working on and \
where it stopped. No preamble.";

pub const BTW_SYSTEM: &str = "You are given the latest part of a coding session between a user \
and an assistant, then a side question from the user. Answer the question briefly and directly, \
from the session where you can. No preamble.";

pub const HANDOFF_SYSTEM: &str = "You are given the latest part of a coding session between a \
user and an assistant. Write a handoff note for a fresh session that continues the work: the \
goal, what is done, what is left, and the files involved. Short bullet points, no preamble.";

/// Diffs larger than this are cut.
pub const MAX_DIFF: usize = 200 * 1024;

/// How many transcript blocks a recap reads, from the end.
const RECAP_BLOCKS: usize = 40;

/// The prompt for a review of `diff` (against `base`), cut at [`MAX_DIFF`] bytes.
pub fn review_prompt(diff: &str, base: &str) -> String {
    let (diff, cut) = if diff.len() > MAX_DIFF {
        let mut end = MAX_DIFF;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        (&diff[..end], true)
    } else {
        (diff, false)
    };
    let note = if cut {
        format!(
            "\n\n(The diff was cut at {} KB; review what is here.)",
            MAX_DIFF / 1024
        )
    } else {
        String::new()
    };
    format!("Changes against {base}:\n\n```diff\n{diff}\n```{note}")
}

/// The prompt for a recap of the latest blocks, or `None` when there is no answer yet.
/// Thinking is left out; tools appear by name only.
pub fn recap_prompt(t: &Transcript) -> Option<String> {
    let answered = t
        .blocks
        .iter()
        .any(|b| matches!(&b.kind, Kind::Assistant { text, .. } if !text.trim().is_empty()));
    answered.then(|| context(t))
}

/// The prompt for `/btw`: the latest blocks, then the question.
pub fn btw_prompt(t: &Transcript, question: &str) -> String {
    format!("{}Question: {question}", context(t))
}

/// The latest blocks as text: user and assistant messages, tools by name.
fn context(t: &Transcript) -> String {
    let start = t.blocks.len().saturating_sub(RECAP_BLOCKS);
    let mut out = String::new();
    for b in &t.blocks[start..] {
        match &b.kind {
            Kind::User { text, .. } => out.push_str(&format!("User: {}\n\n", clip(text))),
            Kind::Assistant { text, .. } => {
                out.push_str(&format!("Assistant: {}\n\n", clip(text)));
            }
            Kind::Tool(tool) => out.push_str(&format!("(tool {})\n", tool.name)),
            _ => {}
        }
    }
    out
}

/// One message, at most 2000 characters.
fn clip(text: &str) -> String {
    crate::text::truncate(text.trim(), 2000)
}

/// `git diff <base>` in `cwd`.
pub fn git_diff(cwd: &Path, base: &str) -> Result<String, String> {
    if base.starts_with('-') {
        return Err(format!("Not a git ref: {base}"));
    }
    let out = std::process::Command::new("git")
        .args(["diff", "--no-color", "--no-ext-diff", base, "--"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git diff {base} failed: {}", err.trim()));
    }
    let diff = String::from_utf8_lossy(&out.stdout).into_owned();
    if diff.trim().is_empty() {
        return Err(format!("Nothing to review: no changes against {base}"));
    }
    Ok(diff)
}

/// Ask `backend` through the daemon at `socket`.
pub async fn ask(
    socket: PathBuf,
    backend: Option<String>,
    purpose: Purpose,
    system: &str,
    prompt: String,
    repo_dir: Option<PathBuf>,
) -> Result<String, String> {
    let backend =
        backend.ok_or("No local backend is enabled; add one with `turbid init`".to_owned())?;
    let client = ControlClient::connect(socket, "turbid-chat")
        .await
        .map_err(|e| format!("The Turbid daemon is not reachable: {e:#}"))?;
    let resp = client
        .infer(InferRequest {
            backend: backend.clone(),
            priority: Priority::Interactive,
            class: RequestClass::Auxiliary,
            session: None,
            origin: Some(purpose.origin().to_owned()),
            repo_dir: repo_dir.map(|d| d.display().to_string()),
            body: json!({
                "system": system,
                "messages": [{"role": "user", "content": prompt}],
                "max_tokens": 2048,
            }),
        })
        .await
        .map_err(|e| format!("local:{backend} failed: {e:#}"))?;
    let text = resp.body["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    if text.trim().is_empty() {
        return Err(format!("local:{backend} returned no text"));
    }
    Ok(text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_a_backend_or_a_daemon_nothing_is_asked() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let sock = tmp.path().join("none.sock");
        let e = ask(
            sock.clone(),
            None,
            Purpose::Recap,
            RECAP_SYSTEM,
            "x".into(),
            None,
        )
        .await
        .unwrap_err();
        assert!(e.contains("No local backend"), "{e}");
        let e = ask(
            sock,
            Some("qwen".into()),
            Purpose::Recap,
            RECAP_SYSTEM,
            "x".into(),
            None,
        )
        .await
        .unwrap_err();
        assert!(e.contains("daemon is not reachable"), "{e}");
    }

    #[test]
    fn a_large_diff_is_cut_on_a_char_boundary() {
        let diff = "é".repeat(MAX_DIFF);
        let p = review_prompt(&diff, "HEAD");
        assert!(p.contains("cut at 200 KB"));
        assert!(p.len() < MAX_DIFF + 200);
        assert!(review_prompt("+x", "main").starts_with("Changes against main"));
        assert!(!review_prompt("+x", "main").contains("cut at"));
    }

    #[test]
    fn git_diff_refuses_options_and_reports_an_empty_diff() {
        assert!(git_diff(Path::new("."), "--output=/tmp/x").is_err());
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(tmp.path())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git(&["init", "-q"]) {
            return;
        }
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ]);
        let e = git_diff(tmp.path(), "HEAD").unwrap_err();
        assert!(e.contains("Nothing to review"), "{e}");
        std::fs::write(tmp.path().join("a.txt"), "x").unwrap_or_else(|e| panic!("{e}"));
        git(&["add", "a.txt"]);
        let d = git_diff(tmp.path(), "HEAD").unwrap_or_else(|e| panic!("{e}"));
        assert!(d.contains("a.txt"), "{d}");
    }
}
