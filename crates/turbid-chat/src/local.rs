//! Answers from a local model for the chat itself (`/review`, `/recap`), asked through the
//! daemon so they show in `turbid why`. Nothing here goes to Claude.

use crate::transcript::{Kind, Transcript};
use serde_json::json;
use std::path::{Path, PathBuf};
use turbid_core::client::ControlClient;
use turbid_core::protocol::{InferRequest, Inference};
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
pub const MAX_DIFF: usize = turbid_core::budget::UNKNOWN_CONTEXT_CHARS;

/// How many transcript blocks a recap reads, from the end.
const RECAP_BLOCKS: usize = 40;

/// How many characters of input fit the local model's `context` (tokens); [`MAX_DIFF`] when
/// it is unknown (see [`turbid_core::budget::budget_chars`]).
pub fn budget_chars(context: Option<u32>) -> usize {
    turbid_core::budget::budget_chars(context)
}

/// The prompt for a review of `diff` (against `base`), cut at `budget` bytes.
pub fn review_prompt(diff: &str, base: &str, budget: usize) -> String {
    let (diff, cut) = if diff.len() > budget {
        let mut end = budget;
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
            budget / 1024
        )
    } else {
        String::new()
    };
    format!("Changes against {base}:\n\n```diff\n{diff}\n```{note}")
}

/// The prompt for a recap of the latest blocks within `budget` characters, or `None` when
/// there is no answer yet. Thinking is left out; tools appear by name only.
pub fn recap_prompt(t: &Transcript, budget: usize) -> Option<String> {
    let answered = t
        .blocks
        .iter()
        .any(|b| matches!(&b.kind, Kind::Assistant { text, .. } if !text.trim().is_empty()));
    answered.then(|| context(t, budget))
}

/// The prompt for `/btw`: the latest blocks within `budget`, then the question.
pub fn btw_prompt(t: &Transcript, question: &str, budget: usize) -> String {
    format!("{}Question: {question}", context(t, budget))
}

/// The latest blocks as text, at most [`RECAP_BLOCKS`] of them and `budget` characters:
/// user and assistant messages, tools by name. Older blocks go first.
fn context(t: &Transcript, budget: usize) -> String {
    let start = t.blocks.len().saturating_sub(RECAP_BLOCKS);
    let mut parts: Vec<String> = Vec::new();
    let mut used = 0;
    for b in t.blocks[start..].iter().rev() {
        let part = match &b.kind {
            Kind::User { text, .. } => format!("User: {}\n\n", clip(text)),
            Kind::Assistant { text, .. } => format!("Assistant: {}\n\n", clip(text)),
            Kind::Tool(tool) => format!("(tool {})\n", tool.name),
            _ => continue,
        };
        if used + part.len() > budget {
            break;
        }
        used += part.len();
        parts.push(part);
    }
    parts.reverse();
    parts.concat()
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
    use crate::panels::{git_run, toplevel, untracked};
    let top = toplevel(cwd);
    let out = git_run(
        &top,
        &["diff", "--no-color", "--no-ext-diff", base, "--"],
        None,
    )?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git diff {base} failed: {}", err.trim()));
    }
    let mut diff = String::from_utf8_lossy(&out.stdout).into_owned();
    // Untracked files are new files to review; `git diff` leaves them out. Stop adding once
    // the diff is past what any prompt keeps.
    for path in untracked(&top) {
        if diff.len() > MAX_DIFF {
            break;
        }
        let args = [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-index",
            "--",
            "/dev/null",
            &path,
        ];
        // With --no-index, exit code 1 means "there are differences".
        if let Ok(o) = git_run(&top, &args, None)
            && o.status.code() == Some(1)
        {
            diff.push_str(&String::from_utf8_lossy(&o.stdout));
        }
    }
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
    ask_on(&client, &backend, purpose, system, prompt, repo_dir).await
}

/// [`ask`] through `client`: the answer's text, with [`TRUNCATED_NOTE`] after it when the
/// daemon says the prompt was cut.
async fn ask_on(
    client: &impl Inference,
    backend: &str,
    purpose: Purpose,
    system: &str,
    prompt: String,
    repo_dir: Option<PathBuf>,
) -> Result<String, String> {
    let resp = client
        .infer(InferRequest {
            backend: backend.to_owned(),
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
    Ok(with_truncation_note(text.trim(), resp.truncated))
}

pub use turbid_core::budget::TRUNCATED_NOTE;

/// `text`, with [`TRUNCATED_NOTE`] after it when `truncated`.
pub fn with_truncation_note(text: &str, truncated: bool) -> String {
    if truncated {
        format!("{text}\n\n{TRUNCATED_NOTE}")
    } else {
        text.to_owned()
    }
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
        let p = review_prompt(&diff, "HEAD", MAX_DIFF);
        assert!(p.contains("cut at 200 KB"));
        assert!(p.len() < MAX_DIFF + 200);
        assert!(review_prompt("+x", "main", MAX_DIFF).starts_with("Changes against main"));
        assert!(!review_prompt("+x", "main", MAX_DIFF).contains("cut at"));
    }

    use turbid_core::protocol::InferResponse;

    /// A daemon that answers `text`, flagged `truncated`.
    struct Answers(&'static str, bool);

    #[async_trait::async_trait]
    impl Inference for Answers {
        async fn infer(&self, _: InferRequest) -> anyhow::Result<InferResponse> {
            Ok(InferResponse {
                body: json!({"content": [{"type": "text", "text": self.0}]}),
                trace_id: "t".into(),
                truncated: self.1,
            })
        }
    }

    #[tokio::test]
    async fn an_answer_to_a_cut_prompt_says_so() {
        let ask = |d: Answers| async move {
            ask_on(&d, "qwen", Purpose::Recap, RECAP_SYSTEM, "x".into(), None).await
        };
        assert_eq!(
            ask(Answers(" the recap \n", true)).await,
            Ok(format!("the recap\n\n{TRUNCATED_NOTE}"))
        );
        assert_eq!(
            ask(Answers("the recap", false)).await,
            Ok("the recap".into())
        );
        assert_eq!(
            ask(Answers("  ", true)).await,
            Err("local:qwen returned no text".into())
        );
    }

    #[test]
    fn a_cut_prompt_is_said_after_the_answer() {
        assert_eq!(with_truncation_note("ok", false), "ok");
        assert_eq!(
            with_truncation_note("ok", true),
            format!("ok\n\n{TRUNCATED_NOTE}")
        );
    }

    #[test]
    fn the_budget_follows_the_local_models_context() {
        assert_eq!(budget_chars(None), MAX_DIFF);
        // 8192 tokens: (8192 - 3072) * 4 * 0.9 characters.
        assert_eq!(budget_chars(Some(8192)), 18_432);
        // A context smaller than the reserve still leaves something.
        assert_eq!(budget_chars(Some(2048)), 3_686);
        let p = review_prompt(&"x".repeat(50_000), "HEAD", budget_chars(Some(8192)));
        assert!(p.contains("cut at 18 KB"), "{}", &p[p.len() - 80..]);
        assert!(p.len() < 18_432 + 200);
    }

    #[test]
    fn the_session_context_keeps_the_latest_blocks_within_the_budget() {
        let mut t = Transcript::default();
        for i in 0..30 {
            t.push(Kind::User {
                text: format!("question {i} {}", "q".repeat(900)),
                images: 0,
                queued: false,
                dropped: false,
                waiting: false,
            });
            t.push(Kind::Assistant {
                text: format!("answer {i} {}", "a".repeat(900)),
                streaming: false,
            });
        }
        let p = recap_prompt(&t, 10_000).unwrap();
        assert!(p.len() <= 10_000, "{}", p.len());
        assert!(p.contains("answer 29"), "the latest stays");
        assert!(!p.contains("question 20 "), "older ones go first");
        let p = btw_prompt(&t, "why?", 10_000);
        assert!(p.ends_with("Question: why?"));
        assert!(p.len() <= 10_000 + 20);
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
        // Signing off: the user's git config must not decide whether the test runs.
        assert!(
            git(&[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ]),
            "the test commit failed"
        );
        let e = git_diff(tmp.path(), "HEAD").unwrap_err();
        assert!(e.contains("Nothing to review"), "{e}");
        std::fs::write(tmp.path().join("a.txt"), "x").unwrap_or_else(|e| panic!("{e}"));
        git(&["add", "a.txt"]);
        let d = git_diff(tmp.path(), "HEAD").unwrap_or_else(|e| panic!("{e}"));
        assert!(d.contains("a.txt"), "{d}");
        // Untracked files are reviewed too, as new files; from a subfolder as well.
        std::fs::create_dir(tmp.path().join("sub")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(tmp.path().join("sub/u.txt"), "untracked line\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let d = git_diff(&tmp.path().join("sub"), "HEAD").unwrap_or_else(|e| panic!("{e}"));
        assert!(d.contains("a.txt"), "{d}");
        assert!(d.contains("/sub/u.txt"), "{d}");
        assert!(d.contains("+untracked line"), "{d}");
    }
}
