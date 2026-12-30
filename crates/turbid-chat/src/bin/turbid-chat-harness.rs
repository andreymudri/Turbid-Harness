//! The chat over `fake-claude`, for the PTY tests (`tests/pty.rs`, `tests/perf.rs`). Not
//! installed and not for users: `turbid run` is the real entry point.
//!
//! Environment:
//! - `HARNESS_FAKE_CLAUDE`: the `fake-claude` binary.
//! - `HARNESS_DIR`: a scratch directory (journal, fake-claude log and state).
//! - `HARNESS_SCENARIO`: the fake-claude scenario (JSONL).
//! - `HARNESS_PREP_MS`: how long preparing the route takes (default 0).
//! - `HARNESS_PANIC_MS`: panic on another thread this long after start, then exit 101, to test
//!   that the panic hook gives the terminal back.
//! - `HARNESS_ROUTES`: the routes offered, comma-separated (default `claude`).
//! - `HARNESS_GATES`: `1` turns the quality gates on.
//! - `HARNESS_SESSIONS_DIR`: where the session files are (default: none).
//! - `HARNESS_START`: `continue`, or the id of the session to open.
//! - `HARNESS_FAIL_LAUNCH`: the launch with this number, from 1, fails.

use futures::future::BoxFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use turbid_chat::{ChatOptions, Guard, Launched, Launcher, RelaunchRequest, RouteChoice, Start};
use turbid_engine::LaunchSpec;

struct NoGuard;

impl Guard for NoGuard {
    fn finish(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn ms(name: &str) -> Option<Duration> {
    var(name)
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = PathBuf::from(var("HARNESS_DIR").ok_or_else(|| anyhow::anyhow!("HARNESS_DIR"))?);
    let fake = PathBuf::from(
        var("HARNESS_FAKE_CLAUDE").ok_or_else(|| anyhow::anyhow!("HARNESS_FAKE_CLAUDE"))?,
    );
    let scenario = var("HARNESS_SCENARIO").unwrap_or_default();
    let prep = ms("HARNESS_PREP_MS").unwrap_or_default();
    let state = dir.join("state");
    std::fs::create_dir_all(&state)?;
    let spec = LaunchSpec {
        program: fake,
        args: vec!["--model".into(), "m".into()],
        env: vec![
            ("FAKE_CLAUDE_SCENARIO".into(), scenario.into()),
            ("FAKE_CLAUDE_LOG".into(), dir.join("log.jsonl").into()),
            ("FAKE_CLAUDE_STATE".into(), state.into()),
        ],
        env_remove: vec![],
        cwd: Some(dir.clone()),
        route: "claude".into(),
        fork: false,
    };
    // The launch with this number (from 1) fails.
    let fails = var("HARNESS_FAIL_LAUNCH").and_then(|n| n.parse::<usize>().ok());
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let launcher: Launcher = Arc::new(move |_req: RelaunchRequest| {
        let spec = spec.clone();
        let n = 1 + count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            tokio::time::sleep(prep).await;
            if fails == Some(n) {
                return Err("forced launch failure".to_owned());
            }
            Ok(Launched {
                spec,
                notes: vec![],
                guard: Box::new(NoGuard),
            })
        })
    });
    let opts = ChatOptions {
        no_color: false,
        journal: dir.join("chat.db"),
        launcher,
        initial: RelaunchRequest {
            route: RouteChoice::Default,
            resume: None,
            add_dirs: Vec::new(),
            fork: false,
            auto: false,
        },
        start: match var("HARNESS_START").as_deref() {
            None => Start::Fresh,
            Some("continue") => Start::Newest,
            Some(id) => Start::Session(id.to_owned()),
        },
        default_route: "claude".into(),
        routes: var("HARNESS_ROUTES").map_or_else(
            || vec!["claude".into()],
            |r| r.split(',').map(str::to_owned).collect(),
        ),
        local_only: false,
        sessions_dir: var("HARNESS_SESSIONS_DIR").map_or_else(PathBuf::new, PathBuf::from),
        socket: dir.join("no-daemon.sock"),
        local_backend: None,
        local_context: None,
        recap_after: None,
        status_items: turbid_core::chat_keys::STATUS_ITEMS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        keys: std::collections::BTreeMap::new(),
        gates: var("HARNESS_GATES").as_deref() == Some("1"),
        auto: Err("not in the harness".into()),
    };
    if let Some(after) = ms("HARNESS_PANIC_MS") {
        // A panic on another thread while the chat holds the terminal: only the panic hook can
        // restore it before the message is printed.
        let panicker = std::thread::spawn(move || {
            std::thread::sleep(after);
            panic!("forced panic for the restore test");
        });
        let joined = tokio::task::spawn_blocking(move || panicker.join());
        tokio::select! {
            r = turbid_chat::run(opts) => return r,
            _ = joined => std::process::exit(101),
        }
    }
    turbid_chat::run(opts).await
}
