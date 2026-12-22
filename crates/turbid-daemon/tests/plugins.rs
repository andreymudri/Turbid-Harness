//! Plugin host tests: fake plugins are small python3 scripts written to temp dirs and spoken
//! to over newline-delimited JSON-RPC 2.0. Each test skips (with a message) when `python3`
//! is not on PATH, and fails instead when the `CI` variable is set.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use turbid_core::config::Plugins;
use turbid_core::plugin::{RequestParams, RouteParams, StreamEndParams};
use turbid_core::protocol::{TraceRecord, Verdict};
use turbid_core::types::{RequestClass, Target};
use turbid_daemon::plugins::PluginHost;

const WAIT: Duration = Duration::from_secs(10);

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// Whether python3 runs. Missing, the test skips with a printed reason, except under CI
/// (the `CI` variable set), where a missing python3 fails the test instead of passing it
/// without checking anything.
fn have_python() -> bool {
    let ok = std::process::Command::new(PYTHON)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        assert!(
            std::env::var_os("CI").is_none(),
            "python3 is not on PATH, and CI is set: the plugin tests need python3 in CI (install it in the job)"
        );
        eprintln!("skipping: python3 is not available (set CI to make this a failure)");
    }
    ok
}

/// Writes an executable python3 plugin whose body handles one parsed message `msg` and may
/// `reply(result)`.
fn plugin(dir: &Path, name: &str, prelude: &str, handler: &str) -> String {
    let indented: String = handler.lines().map(|l| format!("    {l}\n")).collect();
    let src = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, time
{prelude}
def reply(msg, result):
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": msg.get("id"), "result": result}}) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    msg = json.loads(line)
    p = msg.get("params", {{}})
{indented}"#
    );
    write_exe(dir, name, &src)
}

/// On Windows, which starts no script by its first line, a `.cmd` file runs it.
fn write_exe(dir: &Path, name: &str, src: &str) -> String {
    if cfg!(windows) {
        std::fs::write(dir.join(format!("{name}.py")), src).unwrap();
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(&path, format!("@{PYTHON} \"%~dp0{name}.py\"\r\n")).unwrap();
        return path.to_string_lossy().into_owned();
    }
    let path = dir.join(name);
    std::fs::write(&path, src).unwrap();
    turbid_core::fsutil::set_mode(&path, 0o755).unwrap();
    path.to_string_lossy().into_owned()
}

fn t(s: &str) -> Target {
    s.parse().unwrap()
}

fn route_params(class: RequestClass, candidates: &[&str]) -> RouteParams {
    RouteParams {
        class,
        agent_type: None,
        session: Some("s1".into()),
        candidates: candidates.iter().map(|c| t(c)).collect(),
        rule: None,
    }
}

fn cfg(budget_ms: u32) -> Plugins {
    Plugins {
        budget_ms,
        ..Plugins::default()
    }
}

async fn started(cfg: &Plugins) -> PluginHost {
    let host = PluginHost::start(cfg, true);
    assert!(host.ready(WAIT).await, "plugins did not start");
    host
}

async fn wait_for(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "condition not reached in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn trace(id: &str) -> TraceRecord {
    TraceRecord {
        id: id.into(),
        ts_ms: 1,
        session: None,
        class: RequestClass::Main,
        agent_type: None,
        origin: None,
        target: "local:qwen".into(),
        rule: None,
        reason: "rule".into(),
        tokens_in: 1,
        tokens_out: 2,
        ttft_ms: None,
        duration_ms: 3,
        verdict: Verdict::Ok,
        detail: None,
        escalated_to: None,
        cost_avoided_usd: 0.0,
        guard: None,
        signals: Default::default(),
    }
}

#[tokio::test]
async fn route_plugins_apply_in_config_order() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let reverse = plugin(
        dir.path(),
        "reverse",
        "",
        r#"reply(msg, {"candidates": list(reversed(p["candidates"]))})"#,
    );
    let drop_last = plugin(
        dir.path(),
        "drop-last",
        "",
        r#"reply(msg, {"candidates": p["candidates"][:-1]})"#,
    );
    let mut c = cfg(5000);
    c.route = vec![reverse, drop_last];
    let host = started(&c).await;
    let out = host
        .route(route_params(
            RequestClass::Main,
            &["local:a", "local:b", "claude:sonnet"],
        ))
        .await;
    assert_eq!(out, vec![t("claude:sonnet"), t("local:b")]);
    for s in host.stats() {
        assert_eq!(s.calls, 1, "{s:?}");
        assert_eq!(s.failures + s.timeouts, 0, "{s:?}");
    }
}

#[tokio::test]
async fn a_veto_empties_the_list() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let veto = plugin(
        dir.path(),
        "veto",
        "",
        r#"reply(msg, {"veto": "office hours"})"#,
    );
    let mut c = cfg(5000);
    c.route = vec![veto];
    let host = started(&c).await;
    let out = host
        .route(route_params(
            RequestClass::Main,
            &["local:a", "claude:sonnet"],
        ))
        .await;
    assert!(out.is_empty());
}

#[tokio::test]
async fn slow_broken_and_lying_plugins_fail_open() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let slow = plugin(
        dir.path(),
        "slow",
        "",
        "time.sleep(5)\nreply(msg, {\"candidates\": []})",
    );
    let garbage = plugin(
        dir.path(),
        "garbage",
        "",
        "sys.stdout.write('this is not json\\n'); sys.stdout.flush()",
    );
    let stranger = plugin(
        dir.path(),
        "stranger",
        "",
        r#"reply(msg, {"candidates": ["claude:opus"]})"#,
    );
    let error = plugin(
        dir.path(),
        "error",
        "",
        r#"sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "nope"}}) + "\n"); sys.stdout.flush()"#,
    );
    let missing = dir
        .path()
        .join("does-not-exist")
        .to_string_lossy()
        .into_owned();
    // Long enough for a loaded machine to answer, far shorter than the slow plugin.
    let mut c = cfg(1500);
    c.route = vec![
        slow.clone(),
        garbage.clone(),
        stranger.clone(),
        error.clone(),
        missing.clone(),
    ];
    let host = PluginHost::start(&c, true);
    // The missing executable never becomes ready (so `ready` would time out); wait for the
    // others to be up.
    wait_for(|| {
        host.stats()
            .iter()
            .filter(|s| s.name != missing)
            .all(|s| s.running)
    })
    .await;
    let original = ["local:a", "claude:sonnet"];
    let out = host
        .route(route_params(RequestClass::Main, &original))
        .await;
    assert_eq!(out, vec![t("local:a"), t("claude:sonnet")]);

    let stats = host.stats();
    let by_name = |n: &str| stats.iter().find(|s| s.name == n).unwrap().clone();
    assert_eq!(by_name(&slow).timeouts, 1);
    assert_eq!(
        by_name(&garbage).timeouts,
        1,
        "garbage never answers the id"
    );
    assert_eq!(by_name(&garbage).bad_lines, 1);
    assert_eq!(by_name(&stranger).failures, 1);
    assert_eq!(by_name(&error).failures, 1);
    assert!(
        stats
            .iter()
            .any(|s| s.name.ends_with("does-not-exist") && !s.running)
    );
}

#[tokio::test]
async fn request_plugins_rewrite_the_body_or_leave_it() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rewrite = plugin(
        dir.path(),
        "rewrite",
        "",
        "b = p[\"body\"]\nb[\"max_tokens\"] = 7\nreply(msg, {\"body\": b})",
    );
    let leave = plugin(dir.path(), "leave", "", "reply(msg, {})");
    let mut c = cfg(5000);
    c.request = vec![leave.clone()];
    let host = started(&c).await;
    let body = json!({"model": "m", "max_tokens": 100});
    let params = RequestParams {
        class: RequestClass::Main,
        body: body.clone(),
    };
    assert_eq!(host.request(params.clone()).await, None);
    drop(host);

    c.request = vec![leave, rewrite];
    let host = started(&c).await;
    assert_eq!(
        host.request(params).await,
        Some(json!({"model": "m", "max_tokens": 7}))
    );
}

#[tokio::test]
async fn stream_end_escalates_when_any_plugin_asks() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let no = plugin(dir.path(), "no", "", r#"reply(msg, {"escalate": False})"#);
    let yes = plugin(
        dir.path(),
        "yes",
        "",
        r#"reply(msg, {"escalate": p["verdict"] == "failed"})"#,
    );
    let mut c = cfg(5000);
    c.stream_end = vec![no, yes];
    let host = started(&c).await;
    let params = |verdict: &str| StreamEndParams {
        trace_id: "tr1".into(),
        class: RequestClass::Main,
        target: t("local:a"),
        verdict: verdict.into(),
        guard: None,
    };
    assert!(host.stream_end(params("failed")).await);
    assert!(!host.stream_end(params("ok")).await);
}

#[tokio::test]
async fn the_budget_applies_to_stream_end_too() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let slow = plugin(
        dir.path(),
        "slow",
        "",
        "time.sleep(5)\nreply(msg, {\"escalate\": True})",
    );
    let mut c = cfg(500);
    c.stream_end = vec![slow];
    let host = started(&c).await;
    let started_at = Instant::now();
    let escalate = host
        .stream_end(StreamEndParams {
            trace_id: "tr1".into(),
            class: RequestClass::Main,
            target: t("local:a"),
            verdict: "failed".into(),
            guard: None,
        })
        .await;
    assert!(!escalate, "a late answer is ignored");
    assert!(started_at.elapsed() < Duration::from_secs(3));
    assert_eq!(host.stats()[0].timeouts, 1);
}

#[tokio::test]
async fn one_process_per_executable_and_events_are_notifications() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let both = plugin(
        dir.path(),
        "both",
        &format!(
            "LOG = {:?}\nopen(LOG, 'a').write('start %d\\n' % os.getpid())",
            log.to_string_lossy()
        ),
        r#"if msg["method"] == "event":
    assert "id" not in msg
    open(LOG, 'a').write('event %s\n' % p["trace"]["id"])
else:
    reply(msg, {})"#,
    );
    let mut c = cfg(5000);
    c.route = vec![both.clone()];
    c.event = vec![both.clone()];
    let host = started(&c).await;
    assert_eq!(host.stats().len(), 1);
    host.event(&trace("tr-a"));
    host.event(&trace("tr-b"));
    let out = host
        .route(route_params(RequestClass::Main, &["local:a"]))
        .await;
    assert_eq!(out, vec![t("local:a")]);
    wait_for(|| std::fs::read_to_string(&log).is_ok_and(|s| s.contains("event tr-b"))).await;
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().filter(|l| l.starts_with("start")).count(), 1);
    assert!(text.lines().any(|l| l == "event tr-a"), "{text}");
}

#[tokio::test]
async fn a_plugin_that_exits_is_restarted() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let once = plugin(
        dir.path(),
        "once",
        "",
        "reply(msg, {\"candidates\": list(reversed(p[\"candidates\"]))})\nsys.exit(0)",
    );
    let mut c = cfg(5000);
    c.route = vec![once];
    let host = started(&c).await;
    // Count from here: a start that had to be retried already counts as a restart.
    let before = host.stats()[0].restarts;
    let params = || route_params(RequestClass::Main, &["local:a", "local:b"]);
    assert_eq!(host.route(params()).await, vec![t("local:b"), t("local:a")]);
    // The process that answered exits; its successor is up once the count moved on and the
    // plugin runs again.
    wait_for(|| host.stats()[0].restarts == before + 1 && host.stats()[0].running).await;
    assert_eq!(
        host.route(params()).await,
        vec![t("local:b"), t("local:a")],
        "{:?}",
        host.stats()
    );
}

#[tokio::test]
async fn untrusted_config_starts_no_plugins() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let exe = write_exe(
        dir.path(),
        "marker",
        &format!("#!/bin/sh\ntouch {:?}\ncat >/dev/null\n", marker),
    );
    let mut c = cfg(5000);
    c.route = vec![exe];
    let host = PluginHost::start(&c, false);
    assert!(host.stats().is_empty());
    let out = host
        .route(route_params(RequestClass::Main, &["local:a"]))
        .await;
    assert_eq!(out, vec![t("local:a")]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!marker.exists());
}

fn example_plugin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/plugins/example-route-plugin.py")
}

#[tokio::test]
async fn the_example_plugin_sends_compaction_local_in_office_hours() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let wrap = |name: &str, hours: &str| {
        if cfg!(windows) {
            let path = dir.path().join(format!("{name}.cmd"));
            let script = example_plugin();
            let text = format!(
                "@set TURBID_OFFICE_HOURS={hours}\r\n@{PYTHON} \"{}\"\r\n",
                script.display()
            );
            std::fs::write(&path, text).unwrap();
            return path.to_string_lossy().into_owned();
        }
        write_exe(
            dir.path(),
            name,
            &format!(
                "#!/bin/sh\nTURBID_OFFICE_HOURS={hours} exec python3 {:?}\n",
                example_plugin()
            ),
        )
    };
    let always = wrap("always", "00-24");
    let never = wrap("never", "00-00");
    let candidates = ["claude:sonnet", "local:a", "local:b"];

    let mut c = cfg(5000);
    c.route = vec![always.clone()];
    c.event = vec![always];
    let host = started(&c).await;
    host.event(&trace("tr-x"));
    assert_eq!(
        host.route(route_params(RequestClass::Compaction, &candidates))
            .await,
        vec![t("local:a"), t("claude:sonnet"), t("local:b")]
    );
    assert_eq!(
        host.route(route_params(RequestClass::Main, &candidates))
            .await,
        vec![t("claude:sonnet"), t("local:a"), t("local:b")]
    );
    assert_eq!(host.stats()[0].failures + host.stats()[0].timeouts, 0);
    drop(host);

    c.route = vec![never];
    c.event = Vec::new();
    let host = started(&c).await;
    assert_eq!(
        host.route(route_params(RequestClass::Compaction, &candidates))
            .await,
        vec![t("claude:sonnet"), t("local:a"), t("local:b")]
    );
    let s = &host.stats()[0];
    assert_eq!((s.calls, s.failures, s.timeouts), (1, 0, 0));
}

#[tokio::test]
async fn a_plugin_that_floods_stderr_still_answers() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // 512 KiB of stderr before the reply: far more than a pipe buffer, so the reply only
    // arrives if the host keeps reading the plugin's stderr.
    let noisy = plugin(
        dir.path(),
        "noisy",
        "",
        "for _ in range(4096):\n    sys.stderr.write('x' * 127 + '\\n')\nsys.stderr.flush()\nreply(msg, {\"candidates\": list(reversed(p[\"candidates\"]))})",
    );
    let mut c = cfg(5000);
    c.route = vec![noisy];
    let host = started(&c).await;
    assert_eq!(
        host.route(route_params(RequestClass::Main, &["local:a", "local:b"]))
            .await,
        vec![t("local:b"), t("local:a")]
    );
    let s = &host.stats()[0];
    assert_eq!((s.calls, s.failures, s.timeouts), (1, 0, 0));
}

#[tokio::test]
async fn results_the_hooks_reject_are_ignored() {
    if !have_python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let empty = plugin(dir.path(), "empty", "", r#"reply(msg, {"candidates": []})"#);
    let not_object = plugin(
        dir.path(),
        "not-object",
        "",
        r#"reply(msg, {"body": "just a string"})"#,
    );
    let wrong_shape = plugin(dir.path(), "wrong-shape", "", r#"reply(msg, [1, 2, 3])"#);
    let mut c = cfg(5000);
    c.route = vec![empty.clone(), wrong_shape.clone()];
    c.request = vec![not_object.clone()];
    let host = started(&c).await;
    assert_eq!(
        host.route(route_params(
            RequestClass::Main,
            &["local:a", "claude:sonnet"]
        ))
        .await,
        vec![t("local:a"), t("claude:sonnet")]
    );
    let params = RequestParams {
        class: RequestClass::Main,
        body: json!({"model": "m"}),
    };
    assert_eq!(host.request(params).await, None);
    let stats = host.stats();
    let by_name = |n: &str| stats.iter().find(|s| s.name == n).unwrap().clone();
    for name in [&empty, &not_object, &wrong_shape] {
        let s = by_name(name);
        assert_eq!((s.calls, s.failures, s.timeouts), (1, 1, 0), "{s:?}");
    }
}
