//! Benchmarks used as a regression gate: proxy overhead (non-streamed and streamed), the
//! daemon's RSS growth over 500 requests, and `turbid --version` startup. Measured values go
//! to `target/bench-result.json` and are compared with `bench/baseline.json`; see
//! `bench/README.md`.
//!
//! Run with:
//! `cargo build --release -p turbid-cli && cargo test --release -p turbid-daemon --test bench -- --ignored --nocapture`
//!
//! The daemon setup is a minimal copy of the helpers in `tests/proxy.rs`.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::task::JoinHandle;
use turbid_core::ipc;
use turbid_core::ipc::{ReadHalf as OwnedReadHalf, WriteHalf as OwnedWriteHalf};
use turbid_core::paths::Paths;
use turbid_core::probe::{Scorecard, ScorecardStore};
use turbid_core::types::RequestClass;
use turbid_daemon::{DaemonOptions, run};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(15);
/// PATH stands in for the API key variable, as in `tests/proxy.rs`: it is always set.
const KEY_ENV: &str = "PATH";
const OVERHEAD_REQUESTS: usize = 300;
const RSS_REQUESTS: usize = 500;
const WARMUP_REQUESTS: usize = 20;
const CLI_RUNS: usize = 20;
/// Number of SSE events in the streamed answer.
const STREAM_EVENTS: usize = 20;
const DEFAULT_TOLERANCE: f64 = 2.0;

/// Rounds of the overhead measurement; each metric keeps its best (minimum) round, which
/// cuts jitter on shared machines.
const ROUNDS: usize = 3;

/// The gated metrics: a baseline entry here fails the run when the metric is missing from the
/// results or above `baseline * tolerance`. p95 latency is not gated: on shared CI runners it
/// moves by several times between quiet runs.
const GATED: [&str; 4] = [
    "proxy_overhead_p50_us",
    "stream_overhead_p50_us",
    "rss_growth_kb_500",
    "cli_startup_ms",
];

/// Reported and written to the baseline, never failing.
const ADVISORY: [&str; 2] = ["proxy_overhead_p95_us", "stream_overhead_p95_us"];

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

// ---------------------------------------------------------------------------------------
// Bodies

fn message(model: &str, text: &str) -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 120, "output_tokens": 7}
    })
}

fn frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// An SSE answer of exactly [`STREAM_EVENTS`] events: start, block start, deltas, block
/// stop, message delta, stop.
fn sse_answer(model: &str) -> String {
    let deltas = STREAM_EVENTS - 5;
    let mut out = frame(
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": "msg_1", "type": "message", "role": "assistant", "model": model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 120, "output_tokens": 0}
            }
        }),
    );
    out.push_str(&frame(
        "content_block_start",
        &json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ));
    for i in 0..deltas {
        out.push_str(&frame(
            "content_block_delta",
            &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": format!("word{i} ")}}),
        ));
    }
    out.push_str(&frame(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": 0}),
    ));
    out.push_str(&frame(
        "message_delta",
        &json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": deltas}}),
    ));
    out.push_str(&frame("message_stop", &json!({"type": "message_stop"})));
    out
}

fn request_body(stream: bool) -> Value {
    json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 256,
        "stream": stream,
        "system": [{"type": "text", "text": "You are Claude Code."}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "title please"}]}],
        "metadata": {"user_id": "user_abc_session_s1"}
    })
}

// ---------------------------------------------------------------------------------------
// The mock backend: answers immediately, keeps no record of requests (so its own memory
// does not grow with the request count and pollute the RSS metric).

async fn local_mock() -> MockServer {
    let server = MockServer::builder()
        .disable_request_recording()
        .start()
        .await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_partial_json(json!({"stream": true})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_answer("qwen3:8b")),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("qwen3:8b", "ok")))
        .mount(&server)
        .await;
    server
}

/// Stands in for Anthropic; the bench routes nothing there.
async fn anthropic_mock() -> MockServer {
    MockServer::builder()
        .disable_request_recording()
        .start()
        .await
}

// ---------------------------------------------------------------------------------------
// The daemon

fn config(local: &str, upstream: &str) -> String {
    format!(
        "auth = \"api-key\"\n\n\
         [features]\ngpu_scheduler = false\nvault = false\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"{KEY_ENV}\"\n\n\
         [backends.qwen]\nkind = \"ollama\"\nurl = \"{local}\"\nmodel = \"qwen3:8b\"\ncontext = 8192\nslots = 2\n\n\
         [[routes]]\nmatch.class = [\"auxiliary\"]\nto = [\"local:qwen\"]\n"
    )
}

fn all_classes() -> Vec<RequestClass> {
    vec![
        RequestClass::Main,
        RequestClass::Subagent,
        RequestClass::Workflow,
        RequestClass::Compaction,
        RequestClass::Auxiliary,
    ]
}

struct Proxy {
    home: tempfile::TempDir,
    paths: Paths,
    handle: JoinHandle<anyhow::Result<()>>,
    base: String,
    token: String,
    http: reqwest::Client,
}

async fn start(local: &str, upstream: &str) -> Proxy {
    assert!(
        std::env::var_os(KEY_ENV).is_some_and(|v| !v.is_empty()),
        "{KEY_ENV} must be set: the bench uses its value as the Anthropic API key"
    );
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::write(paths.user_config(), config(local, upstream)).unwrap();
    ScorecardStore::new(paths.data_dir.join("scorecards.json"))
        .save(&Scorecard {
            target: "local:qwen".parse().unwrap(),
            model: Some("qwen3:8b".into()),
            ts_ms: now_ms(),
            results: Vec::new(),
            passed_classes: all_classes(),
        })
        .unwrap();
    let handle = tokio::spawn(run(DaemonOptions {
        paths: paths.clone(),
        start_dir: home.path().to_path_buf(),
        listener: None,
        gpu: None,
        backends: None,
        idle_exit: None,
    }));
    let deadline = Instant::now() + WAIT;
    while ipc::connect(&paths.control_socket()).await.is_err() {
        assert!(Instant::now() < deadline, "daemon socket never came up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut c = Conn::open(&paths.control_socket()).await;
    c.hello().await;
    let addr = loop {
        let s = c.call(json!({"method": "status"})).await;
        if let Some(a) = s["result"]["proxy"].as_str() {
            break a.to_owned();
        }
        assert!(Instant::now() < deadline, "proxy never came up: {s}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let token = format!("tok-{}", uuid::Uuid::new_v4().simple());
    let hash: String = Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let r = c
        .call(json!({"method": "set_live", "params": {"key": format!("proxy.tokens.{hash}"), "value": true}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    Proxy {
        home,
        paths,
        handle,
        base: format!("http://{addr}"),
        token,
        http: reqwest::Client::new(),
    }
}

impl Proxy {
    /// One request through the proxy, answer read to the end: `(status, body)`.
    async fn ask(&self, stream: bool) -> (u16, String) {
        let r = self
            .http
            .post(format!("{}/v1/messages?beta=true", self.base))
            .header("authorization", format!("Bearer {}", self.token))
            .header("x-claude-code-request-class", "auxiliary")
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "claude-code-20250219")
            .json(&request_body(stream))
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.text().await.unwrap())
    }

    async fn stop(self) {
        let mut c = Conn::open(&self.paths.control_socket()).await;
        c.hello().await;
        let _ = c.call(json!({"method": "shutdown"})).await;
        let out = tokio::time::timeout(WAIT, self.handle)
            .await
            .expect("daemon did not stop in time")
            .unwrap();
        out.unwrap();
        drop(self.home);
    }
}

/// One request straight to the mock, answer read to the end.
async fn ask_direct(http: &reqwest::Client, mock: &str, stream: bool) -> (u16, String) {
    let r = http
        .post(format!("{mock}/v1/messages"))
        .json(&request_body(stream))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.text().await.unwrap())
}

struct Conn {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Conn {
    async fn open(path: &Path) -> Conn {
        let s = ipc::connect(path).await.unwrap();
        let (r, w) = s.into_split();
        Conn {
            lines: BufReader::new(r).lines(),
            writer: w,
            next_id: 1,
        }
    }
    async fn call(&mut self, method: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"id": id, "method": method}).to_string();
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        loop {
            let line = tokio::time::timeout(WAIT, self.lines.next_line())
                .await
                .expect("no message from the daemon in time")
                .unwrap()
                .expect("daemon closed the connection");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }
    async fn hello(&mut self) -> Value {
        self.call(json!({"method": "hello", "params": {"client": "bench", "protocol": 1}}))
            .await
    }
}

// ---------------------------------------------------------------------------------------
// Measurements

fn check_answer(stream: bool, status: u16, body: &str) {
    assert_eq!(status, 200, "{body}");
    if stream {
        assert_eq!(
            body.matches("event: ").count(),
            STREAM_EVENTS,
            "streamed answer lost events: {body}"
        );
        assert!(body.contains("message_stop"), "{body}");
    } else {
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["type"], "message", "{body}");
    }
}

/// Nearest-rank percentile of `sorted`, `p` in 0..=100.
fn percentile(sorted: &[u64], p: usize) -> u64 {
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

/// Best (minimum) `(p50, p95)` over [`ROUNDS`] rounds of [`overhead`].
async fn best_overhead(p: &Proxy, mock: &str, stream: bool) -> (u64, u64) {
    let mut best = (u64::MAX, u64::MAX);
    for _ in 0..ROUNDS {
        let (p50, p95) = overhead(p, mock, stream).await;
        best = (best.0.min(p50), best.1.min(p95));
    }
    best
}

/// `(p50, p95)` in microseconds of per-request overhead: wall time through the proxy minus
/// wall time of the same request sent straight to the mock, measured back to back.
async fn overhead(p: &Proxy, mock: &str, stream: bool) -> (u64, u64) {
    let direct_http = reqwest::Client::new();
    for _ in 0..WARMUP_REQUESTS {
        let (s, b) = ask_direct(&direct_http, mock, stream).await;
        check_answer(stream, s, &b);
        let (s, b) = p.ask(stream).await;
        check_answer(stream, s, &b);
    }
    let mut samples = Vec::with_capacity(OVERHEAD_REQUESTS);
    for _ in 0..OVERHEAD_REQUESTS {
        let t = Instant::now();
        let (s, b) = ask_direct(&direct_http, mock, stream).await;
        let direct = t.elapsed();
        check_answer(stream, s, &b);
        let t = Instant::now();
        let (s, b) = p.ask(stream).await;
        let proxied = t.elapsed();
        check_answer(stream, s, &b);
        samples.push(proxied.saturating_sub(direct).as_micros() as u64);
    }
    samples.sort_unstable();
    (percentile(&samples, 50), percentile(&samples, 95))
}

/// `VmRSS` of this process in KB.
fn rss_kb() -> i64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("no VmRSS in /proc/self/status")
}

/// RSS growth in KB over [`RSS_REQUESTS`] non-streamed requests; the daemon runs in this
/// process. Negative growth reports as 0.
async fn rss_growth(p: &Proxy) -> u64 {
    let before = rss_kb();
    for _ in 0..RSS_REQUESTS {
        let (s, b) = p.ask(false).await;
        check_answer(false, s, &b);
    }
    let after = rss_kb();
    println!("bench: VmRSS {before} kB before, {after} kB after {RSS_REQUESTS} requests");
    after.saturating_sub(before).max(0) as u64
}

/// The workspace `target` directory: `CARGO_TARGET_DIR` when set, else `<workspace>/target`.
fn target_dir() -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => workspace_dir().join("target"),
    }
}

fn workspace_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

/// The built `turbid` binary: `TURBID_BENCH_CLI` when set, relative to the workspace (CI
/// points it at the static musl build that ships), else the one of this profile, when it
/// exists.
fn turbid_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TURBID_BENCH_CLI").filter(|p| !p.is_empty()) {
        // cargo runs this test from the package folder: a relative path is the workspace's.
        let bin = workspace_dir().join(PathBuf::from(p));
        return bin.is_file().then_some(bin);
    }
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let bin = target_dir().join(profile).join("turbid");
    bin.is_file().then_some(bin)
}

/// Median wall time in ms of `turbid --version`, over [`CLI_RUNS`] runs.
fn cli_startup_ms(bin: &Path) -> f64 {
    let mut runs: Vec<f64> = (0..CLI_RUNS)
        .map(|_| {
            let t = Instant::now();
            let out = std::process::Command::new(bin)
                .arg("--version")
                .output()
                .unwrap();
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            assert!(out.status.success(), "{bin:?} --version failed: {out:?}");
            ms
        })
        .collect();
    runs.sort_by(f64::total_cmp);
    let mid = runs.len() / 2;
    (runs[mid - 1] + runs[mid]) / 2.0
}

// ---------------------------------------------------------------------------------------
// Baseline

fn baseline_path() -> PathBuf {
    workspace_dir().join("bench").join("baseline.json")
}

/// Gated metrics that fail, one line each: above `baseline * tolerance`, or in the baseline
/// but missing from the measured set. Advisory metrics are printed, never failing.
fn regressions(measured: &Map<String, Value>, baseline: &Value) -> Vec<String> {
    let tolerance = baseline["tolerance"]
        .as_f64()
        .expect("bench/baseline.json has no numeric \"tolerance\"");
    for name in ADVISORY {
        if let (Some(got), Some(base)) = (
            measured.get(name).and_then(Value::as_f64),
            baseline["advisory"].get(name).and_then(Value::as_f64),
        ) {
            println!("bench: advisory {name}: {got} (baseline {base}, not gated)");
        }
    }
    GATED
        .iter()
        .filter_map(|name| {
            let base = baseline["metrics"].get(*name)?.as_f64()?;
            let Some(got) = measured.get(*name).and_then(Value::as_f64) else {
                return Some(format!(
                    "{name}: in the baseline but missing from the results"
                ));
            };
            let limit = base * tolerance;
            (got > limit).then(|| {
                format!("{name}: {got} is above the limit {limit} (baseline {base} x {tolerance})")
            })
        })
        .collect()
}

fn write_baseline(measured: &Map<String, Value>) {
    let path = baseline_path();
    let tolerance = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["tolerance"].as_f64())
        .unwrap_or(DEFAULT_TOLERANCE);
    let pick = |names: &[&str]| -> Map<String, Value> {
        names
            .iter()
            .filter_map(|n| Some((n.to_string(), measured.get(*n)?.clone())))
            .collect()
    };
    let doc = json!({
        "tolerance": tolerance,
        "metrics": pick(&GATED),
        "advisory": pick(&ADVISORY),
    });
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap() + "\n").unwrap();
    println!("bench: wrote a new baseline to {}", path.display());
}

// ---------------------------------------------------------------------------------------
// The bench

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark; run with --release -- --ignored"]
async fn bench_against_the_baseline() {
    let mut measured = Map::new();

    match turbid_binary() {
        Some(bin) => {
            let ms = tokio::task::spawn_blocking(move || cli_startup_ms(&bin))
                .await
                .unwrap();
            measured.insert("cli_startup_ms".into(), json!((ms * 100.0).round() / 100.0));
        }
        None => {
            let msg = format!(
                "no turbid binary under {}; run `cargo build --release -p turbid-cli` first",
                target_dir().display()
            );
            assert!(
                std::env::var("TURBID_BENCH_REQUIRE_CLI").as_deref() != Ok("1"),
                "TURBID_BENCH_REQUIRE_CLI=1: {msg}"
            );
            println!("bench: skipping cli_startup_ms: {msg}");
        }
    }

    let local = local_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&local.uri(), &anthropic.uri()).await;

    let (p50, p95) = best_overhead(&p, &local.uri(), false).await;
    measured.insert("proxy_overhead_p50_us".into(), json!(p50));
    measured.insert("proxy_overhead_p95_us".into(), json!(p95));
    let (p50, p95) = best_overhead(&p, &local.uri(), true).await;
    measured.insert("stream_overhead_p50_us".into(), json!(p50));
    measured.insert("stream_overhead_p95_us".into(), json!(p95));
    measured.insert("rss_growth_kb_500".into(), json!(rss_growth(&p).await));
    p.stop().await;

    let out = target_dir().join("bench-result.json");
    std::fs::create_dir_all(target_dir()).unwrap();
    let text = serde_json::to_string_pretty(&Value::Object(measured.clone())).unwrap();
    std::fs::write(&out, format!("{text}\n")).unwrap();
    println!("bench: results (also in {}):\n{text}", out.display());

    if std::env::var("TURBID_BENCH_WRITE_BASELINE").as_deref() == Ok("1") {
        write_baseline(&measured);
        return;
    }
    let path = baseline_path();
    let baseline: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display())),
    )
    .unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()));
    let worse = regressions(&measured, &baseline);
    assert!(
        worse.is_empty(),
        "performance regressions against {}:\n{}",
        path.display(),
        worse.join("\n")
    );
    println!("bench: every metric is within its baseline limit");
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn baseline() -> Value {
        json!({
            "tolerance": 4.0,
            "metrics": {"proxy_overhead_p50_us": 100, "cli_startup_ms": 3},
            "advisory": {"proxy_overhead_p95_us": 100}
        })
    }

    fn measured(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn p95_is_advisory_and_never_fails() {
        let m = measured(json!({
            "proxy_overhead_p50_us": 100, "cli_startup_ms": 3, "proxy_overhead_p95_us": 99999
        }));
        assert!(regressions(&m, &baseline()).is_empty());
    }

    #[test]
    fn a_gated_metric_above_the_limit_fails() {
        let m = measured(json!({"proxy_overhead_p50_us": 401, "cli_startup_ms": 3}));
        assert_eq!(regressions(&m, &baseline()).len(), 1);
    }

    #[test]
    fn a_gated_baseline_metric_missing_from_the_results_fails() {
        let m = measured(json!({"proxy_overhead_p50_us": 100}));
        let w = regressions(&m, &baseline());
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("cli_startup_ms") && w[0].contains("missing"));
    }
}
