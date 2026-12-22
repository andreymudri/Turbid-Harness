//! Integration tests for the daemon: a real `run()` on a temp `TURBID_HOME`, fake backends and
//! a fake GPU probe, driven with raw JSON lines over the control socket.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::task::JoinHandle;
use turbid_backends::backend::{Backend, BackendError, Capabilities, Health, ModelInfo};
use turbid_backends::gpu::{GpuProbe, GpuSnapshot};
use turbid_core::incident::{IncidentKind, IncidentLog};
use turbid_core::ipc;
use turbid_core::ipc::{ReadHalf as OwnedReadHalf, WriteHalf as OwnedWriteHalf};
use turbid_core::paths::Paths;
use turbid_daemon::{DaemonOptions, run};

const WAIT: Duration = Duration::from_secs(10);

type Reply = Arc<dyn Fn() -> Result<Value, BackendError> + Send + Sync>;

struct FakeBackend {
    name: String,
    delay: Duration,
    panic: bool,
    reply: Reply,
}

#[async_trait::async_trait]
impl Backend for FakeBackend {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            slots: 1,
            ..Capabilities::default()
        }
    }
    async fn health(&self) -> Result<Health, BackendError> {
        Ok(Health {
            ok: true,
            version: Some("fake".into()),
            detail: None,
        })
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
        Ok(Vec::new())
    }
    async fn messages(&self, _body: Value) -> Result<Value, BackendError> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        if self.panic {
            panic!("fake backend blew up");
        }
        (self.reply)()
    }
    async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
        Ok(())
    }
    async fn unload(&self) -> Result<(), BackendError> {
        Ok(())
    }
}

fn canned() -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "fake-model",
        "content": [{"type": "text", "text": "the answer"}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 1000, "output_tokens": 2000}
    })
}

fn fake(reply: impl Fn() -> Result<Value, BackendError> + Send + Sync + 'static) -> FakeBackend {
    FakeBackend {
        name: "fake".into(),
        delay: Duration::ZERO,
        panic: false,
        reply: Arc::new(reply),
    }
}

struct FakeGpu {
    busy: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl GpuProbe for FakeGpu {
    async fn snapshot(&self) -> anyhow::Result<Option<GpuSnapshot>> {
        let foreign = if self.busy.load(Ordering::SeqCst) {
            vec![("blender".to_string(), 4096)]
        } else {
            Vec::new()
        };
        Ok(Some(GpuSnapshot {
            name: Some("Fake GPU".into()),
            total_mb: 24576,
            free_mb: 10000,
            foreign,
        }))
    }
}

struct Daemon {
    home: tempfile::TempDir,
    paths: Paths,
    handle: JoinHandle<anyhow::Result<()>>,
}

impl Daemon {
    fn socket(&self) -> PathBuf {
        self.paths.control_socket()
    }
    fn incidents(&self) -> Vec<turbid_core::incident::Incident> {
        IncidentLog::new(&self.paths.incidents_dir())
            .list()
            .unwrap()
    }
    async fn conn(&self) -> Conn {
        Conn::open(&self.socket()).await
    }
    /// Asks for shutdown and waits for `run` to return.
    async fn stop(self) {
        let mut c = self.conn().await;
        c.hello().await;
        let r = c.call(json!({"method": "shutdown"})).await;
        assert!(r.get("error").is_none(), "{r}");
        let out = tokio::time::timeout(WAIT, self.handle)
            .await
            .expect("daemon did not stop in time")
            .unwrap();
        out.unwrap();
        drop(self.home);
    }
}

fn config(gpu_scheduler: bool) -> String {
    format!(
        "[features]\nvault = true\ngpu_scheduler = {gpu_scheduler}\n\n\
         [backends.fake]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nmodel = \"fake-model\"\nslots = 1\n\n\
         [backends.off]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nenabled = false\n"
    )
}

fn options(
    home: &Path,
    backends: Vec<FakeBackend>,
    gpu: Option<Arc<dyn GpuProbe>>,
    idle_exit: Option<Duration>,
) -> DaemonOptions {
    let paths = Paths::under(home.to_path_buf());
    let mut map: BTreeMap<String, Arc<dyn Backend>> = BTreeMap::new();
    for b in backends {
        map.insert(b.name.clone(), Arc::new(b));
    }
    DaemonOptions {
        paths,
        start_dir: home.to_path_buf(),
        listener: None,
        gpu,
        backends: Some(map),
        idle_exit,
    }
}

fn write_config(home: &Path, gpu_scheduler: bool) {
    let paths = Paths::under(home.to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(paths.user_config(), config(gpu_scheduler)).unwrap();
}

async fn wait_for_socket(path: &Path) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if ipc::connect(path).await.is_ok() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon socket never came up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn start_with(
    backends: Vec<FakeBackend>,
    gpu: Option<Arc<dyn GpuProbe>>,
    idle_exit: Option<Duration>,
) -> Daemon {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), gpu.is_some());
    let opts = options(home.path(), backends, gpu, idle_exit);
    let paths = opts.paths.clone();
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    Daemon {
        home,
        paths,
        handle,
    }
}

async fn start(backends: Vec<FakeBackend>) -> Daemon {
    start_with(backends, None, None).await
}

/// [`start`] with `extra` appended to the config file.
async fn start_extra(backends: Vec<FakeBackend>, extra: &str) -> Daemon {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(paths.user_config(), format!("{}\n{extra}", config(false))).unwrap();
    let opts = options(home.path(), backends, None, None);
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    Daemon {
        home,
        paths,
        handle,
    }
}

fn named(
    name: &str,
    reply: impl Fn() -> Result<Value, BackendError> + Send + Sync + 'static,
) -> FakeBackend {
    FakeBackend {
        name: name.into(),
        ..fake(reply)
    }
}

const TINY: &str = "[backends.tiny]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nmodel = \"m\"\ncontext = 100\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infer_refuses_a_prompt_larger_than_the_backends_context() {
    let d = start_extra(vec![named("tiny", || Ok(canned()))], TINY).await;
    let mut c = d.conn().await;
    c.hello().await;
    let mut m = infer_method("tiny");
    m["params"]["body"]["messages"][0]["content"] = json!("word ".repeat(200));
    let r = c.call(m).await;
    let msg = r["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    assert!(
        msg.contains("more than the 100-token context of tiny; send less"),
        "{msg}"
    );
    // A prompt that fits goes through, untouched.
    let r = c.call(infer_method("tiny")).await;
    assert_eq!(r["result"]["truncated"], false, "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infer_flags_an_answer_whose_prompt_was_cut() {
    // The server reports 10 input tokens for a prompt of about 1,500.
    let reply = || {
        let mut v = canned();
        v["usage"]["input_tokens"] = json!(10);
        Ok(v)
    };
    let d = start(vec![fake(reply)]).await;
    let mut c = d.conn().await;
    c.hello().await;
    let mut m = infer_method("fake");
    m["params"]["body"]["messages"][0]["content"] = json!("word ".repeat(1200));
    let r = c.call(m).await;
    assert_eq!(r["result"]["truncated"], true, "{r}");
    let r = c
        .call(json!({"method": "incidents", "params": {"state": "open"}}))
        .await;
    assert!(r.to_string().contains("context_truncated"), "{r}");
    d.stop().await;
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
    async fn send_raw(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
    }
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("no message from the daemon in time")
            .unwrap()
            .expect("daemon closed the connection");
        serde_json::from_str(&line).unwrap()
    }
    /// Sends `{"id": n, "method": method}` and returns the response with that id.
    async fn call(&mut self, method: Value) -> Value {
        let id = self.send(method).await;
        self.response(id).await
    }
    async fn send(&mut self, method: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"id": id, "method": method}).to_string();
        self.send_raw(&line).await;
        id
    }
    async fn response(&mut self, id: u64) -> Value {
        loop {
            let msg = self.recv().await;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }
    async fn hello(&mut self) -> Value {
        let r = self
            .call(json!({"method": "hello", "params": {"client": "test", "protocol": 1}}))
            .await;
        r["result"].clone()
    }
    async fn next_event(&mut self) -> Value {
        loop {
            let msg = self.recv().await;
            if let Some(e) = msg.get("event") {
                return e.clone();
            }
        }
    }
    async fn event_of_kind(&mut self, kind: &str) -> Value {
        loop {
            let e = self.next_event().await;
            if e["kind"] == kind {
                return e;
            }
        }
    }
}

fn infer_method(backend: &str) -> Value {
    json!({"method": "infer", "params": {
        "backend": backend,
        "priority": "interactive",
        "class": "mcp",
        "session": "s1",
        "origin": "local_ask",
        "body": {"messages": [{"role": "user", "content": "secret prompt text"}]}
    }})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_answers_with_version_and_protocol() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    let h = c.hello().await;
    assert_eq!(h["protocol"], 1);
    assert_eq!(h["daemon_version"], env!("CARGO_PKG_VERSION"));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_before_hello_are_refused() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    let r = c.call(json!({"method": "status"})).await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    c.hello().await;
    let r = c.call(json!({"method": "status"})).await;
    assert!(r.get("error").is_none(), "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_lists_backends_with_busy_and_queued() {
    let mut slow = fake(|| Ok(canned()));
    slow.delay = Duration::from_millis(1500);
    let d = start(vec![slow]).await;

    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(json!({"method": "status"})).await;
    let s = &r["result"];
    let names: Vec<&str> = s["backends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["fake", "off"]);
    let off = &s["backends"][1];
    assert_eq!(off["enabled"], false);
    assert_eq!(s["features"]["vault"], true);
    assert_eq!(s["inflight"], 0);

    // Two infers on a one-slot backend: one runs, one waits.
    let mut a = d.conn().await;
    a.hello().await;
    let ida = a.send(infer_method("fake")).await;
    let mut b = d.conn().await;
    b.hello().await;
    let idb = b.send(infer_method("fake")).await;

    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let r = c.call(json!({"method": "status"})).await;
        let fake = &r["result"]["backends"][0];
        if fake["busy"] == 1 && fake["queued"] == 1 {
            assert_eq!(fake["slots"], 1);
            assert_eq!(fake["model"], "fake-model");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never saw busy=1 queued=1: {r}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(a.response(ida).await.get("result").is_some());
    assert!(b.response(idb).await.get("result").is_some());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infer_happy_path_writes_a_metadata_only_trace() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut sub = d.conn().await;
    sub.hello().await;
    let r = sub.call(json!({"method": "subscribe"})).await;
    assert!(r.get("error").is_none(), "{r}");

    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(infer_method("fake")).await;
    let res = &r["result"];
    assert_eq!(res["body"], canned());
    let trace_id = res["trace_id"].as_str().unwrap().to_string();
    assert_eq!(trace_id.len(), 32, "uuid simple form");

    let r = c
        .call(json!({"method": "recent_traces", "params": {"limit": 10}}))
        .await;
    let traces = r["result"].as_array().unwrap();
    assert_eq!(traces.len(), 1);
    let t = &traces[0];
    assert_eq!(t["id"], trace_id.as_str());
    assert_eq!(t["target"], "local:fake");
    assert_eq!(t["origin"], "local_ask");
    assert_eq!(t["session"], "s1");
    assert_eq!(t["class"], "mcp");
    assert_eq!(t["reason"], "requested by local_ask");
    assert_eq!(t["verdict"], "ok");
    assert_eq!(t["tokens_in"], 1000);
    assert_eq!(t["tokens_out"], 2000);
    // 1000 * 3.0 / 1e6 + 2000 * 15.0 / 1e6
    let cost = t["cost_avoided_usd"].as_f64().unwrap();
    assert!((cost - 0.033).abs() < 1e-9, "{cost}");
    assert!(!t.to_string().contains("secret prompt text"));
    assert!(!t.to_string().contains("the answer"));

    let e = sub.event_of_kind("trace").await;
    assert_eq!(e["id"], trace_id.as_str());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn day_totals_add_up_traces_per_interval() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    c.hello().await;
    c.call(infer_method("fake")).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day = 86_400_000;
    let r = c
        .call(json!({"method": "day_totals", "params": {
            "starts_ms": [now - 2 * day, now - day], "end_ms": now + day}}))
        .await;
    let days = r["result"].as_array().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(days.len(), 2);
    assert_eq!(days[0]["requests"], 0);
    assert_eq!(days[1]["requests"], 1);
    assert_eq!(days[1]["local_requests"], 1);
    assert_eq!(days[1]["local_tokens"], 3000);
    // Starts out of order, or too many: refused.
    let r = c
        .call(json!({"method": "day_totals", "params": {"starts_ms": [now, now - day], "end_ms": now + day}}))
        .await;
    assert!(r.get("error").is_some(), "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_backend_is_reported() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(infer_method("nope")).await;
    assert_eq!(r["error"]["code"], "unknown_backend", "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_error_is_unavailable_and_records_an_incident() {
    let d = start(vec![fake(|| {
        Err(BackendError::Status {
            status: 500,
            body: format!("internal failure {}", "x".repeat(600)),
        })
    })])
    .await;
    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(infer_method("fake")).await;
    assert_eq!(r["error"]["code"], "backend_unavailable", "{r}");

    let incidents = d.incidents();
    let i = incidents
        .iter()
        .find(|i| i.kind == IncidentKind::BackendError)
        .expect("a backend_error incident");
    assert_eq!(i.signature, "fake 500");
    let fixture = i.fixture.as_ref().unwrap();
    assert_eq!(fixture["status"], 500);
    // The body may quote the prompt: only its size is kept when it is not JSON.
    assert_eq!(fixture["error"], "<617 bytes, not JSON>");
    let text = fixture.to_string();
    assert!(!text.contains("secret prompt text"), "{text}");
    assert!(fixture["request"]["messages"].is_array());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_exceeded_message_passes_through_verbatim() {
    let d = start(vec![fake(|| {
        Err(BackendError::ContextExceeded {
            tokens: 40000,
            limit: 32768,
        })
    })])
    .await;
    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(infer_method("fake")).await;
    assert_eq!(
        r["error"]["message"], "prompt is too long: 40000 tokens > 32768 maximum",
        "{r}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gpu_pause_refuses_work_and_emits_events() {
    let busy = Arc::new(AtomicBool::new(false));
    let probe: Arc<dyn GpuProbe> = Arc::new(FakeGpu { busy: busy.clone() });
    let d = start_with(vec![fake(|| Ok(canned()))], Some(probe), None).await;
    let mut sub = d.conn().await;
    sub.hello().await;
    sub.call(json!({"method": "subscribe"})).await;

    busy.store(true, Ordering::SeqCst);
    let e = sub.event_of_kind("gpu_paused").await;
    assert_eq!(e["reason"], "blender is using 4096 MB of VRAM");

    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(infer_method("fake")).await;
    assert_eq!(r["error"]["code"], "paused", "{r}");
    let r = c.call(json!({"method": "status"})).await;
    assert_eq!(
        r["result"]["gpu_paused"],
        "blender is using 4096 MB of VRAM"
    );

    busy.store(false, Ordering::SeqCst);
    sub.event_of_kind("gpu_resumed").await;
    let r = c.call(infer_method("fake")).await;
    assert!(r.get("result").is_some(), "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_live_changes_config_and_notifies() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut sub = d.conn().await;
    sub.hello().await;
    sub.call(json!({"method": "subscribe"})).await;

    let mut c = d.conn().await;
    c.hello().await;
    let r = c
        .call(json!({"method": "set_live", "params": {"key": "features.vault", "value": false}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    sub.event_of_kind("config_changed").await;
    let r = c.call(json!({"method": "status"})).await;
    assert_eq!(r["result"]["features"]["vault"], false);

    let r = c
        .call(json!({"method": "set_live", "params": {"key": "features.no_such_toggle", "value": true}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_in_flight_infer() {
    let mut slow = fake(|| Ok(canned()));
    slow.delay = Duration::from_millis(500);
    let d = start(vec![slow]).await;
    let mut a = d.conn().await;
    a.hello().await;
    let id = a.send(infer_method("fake")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(json!({"method": "shutdown"})).await;
    assert!(r.get("error").is_none(), "{r}");

    let r = a.response(id).await;
    assert!(
        r.get("result").is_some(),
        "in-flight infer was cut off: {r}"
    );
    let out = tokio::time::timeout(WAIT, d.handle).await.unwrap().unwrap();
    out.unwrap();
    assert!(
        !d.paths.control_socket().exists(),
        "socket file left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_exit_stops_the_daemon() {
    let d = start_with(
        vec![fake(|| Ok(canned()))],
        None,
        Some(Duration::from_millis(200)),
    )
    .await;
    let out = tokio::time::timeout(WAIT, d.handle)
        .await
        .expect("daemon did not exit when idle")
        .unwrap();
    out.unwrap();
    assert!(
        !d.paths.control_socket().exists(),
        "socket file left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_socket_is_replaced() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    // Bind and drop: the file stays, nobody listens.
    drop(turbid_core::ipc::Listener::bind(paths.control_socket()).unwrap());
    assert!(paths.control_socket().exists());

    let opts = options(home.path(), vec![fake(|| Ok(canned()))], None, None);
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    let d = Daemon {
        home,
        paths,
        handle,
    };
    let mut c = d.conn().await;
    assert_eq!(c.hello().await["protocol"], 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_socket_makes_run_fail() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    let _other = turbid_core::ipc::Listener::bind(paths.control_socket()).unwrap();

    let opts = options(home.path(), vec![fake(|| Ok(canned()))], None, None);
    let out = tokio::time::timeout(WAIT, run(opts)).await.unwrap();
    let err = out.expect_err("run must refuse a live socket").to_string();
    let want = format!(
        "a turbid daemon is already running on {}",
        paths.control_socket().display()
    );
    assert!(err.contains(&want), "{err}");
    assert!(
        paths.control_socket().exists(),
        "the live socket was removed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_line_is_bad_request_and_connection_stays_open() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    c.send_raw("this is not json").await;
    let r = c.recv().await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    assert_eq!(c.hello().await["protocol"], 1);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_method_records_a_redacted_unparsed_event_incident() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    c.hello().await;
    let r = c
        .call(json!({"method": "frobnicate", "params": {"text": "secret prompt text"}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");

    let incidents = d.incidents();
    let i = incidents
        .iter()
        .find(|i| i.kind == IncidentKind::UnparsedEvent)
        .expect("an unparsed_event incident");
    assert_eq!(i.signature, "frobnicate");
    let fixture = i.fixture.as_ref().unwrap().to_string();
    assert!(!fixture.contains("secret prompt text"), "{fixture}");
    assert!(fixture.contains("frobnicate"), "{fixture}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_response_field_passes_through_and_is_recorded_once() {
    let d = start(vec![fake(|| {
        let mut v = canned();
        v["shiny_new_field"] = json!({"text": "model output"});
        Ok(v)
    })])
    .await;
    let mut c = d.conn().await;
    c.hello().await;
    for _ in 0..2 {
        let r = c.call(infer_method("fake")).await;
        assert_eq!(
            r["result"]["body"]["shiny_new_field"]["text"],
            "model output"
        );
    }
    let found: Vec<_> = d
        .incidents()
        .into_iter()
        .filter(|i| i.kind == IncidentKind::UnknownField)
        .collect();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].signature, "shiny_new_field");
    assert_eq!(found[0].count, 1);
    let fixture = found[0].fixture.as_ref().unwrap().to_string();
    assert!(!fixture.contains("model output"), "{fixture}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_is_recorded_as_an_incident() {
    let mut bad = fake(|| Ok(canned()));
    bad.panic = true;
    let d = start(vec![bad]).await;
    let mut c = d.conn().await;
    c.hello().await;
    c.send(infer_method("fake")).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(i) = d.incidents().into_iter().find(|i| {
            i.kind == IncidentKind::Panic
                && i.fixture
                    .as_ref()
                    .is_some_and(|f| f.to_string().contains("fake backend blew up"))
        }) {
            assert!(i.signature.contains("daemon.rs"), "{}", i.signature);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no panic incident");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_is_private() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mode = |p: &Path| turbid_core::fsutil::mode_of(&std::fs::metadata(p).unwrap());
    assert!(mode(&d.socket()).is_none_or(|m| m == 0o600));
    assert!(mode(&d.paths.runtime_dir).is_none_or(|m| m == 0o700));
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backends_from_config_skip_disabled_ones() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let mut opts = options(home.path(), Vec::new(), None, None);
    opts.backends = None;
    let paths = opts.paths.clone();
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    let d = Daemon {
        home,
        paths,
        handle,
    };
    let mut c = d.conn().await;
    c.hello().await;
    // Port 9 on loopback refuses connections: the built Ollama adapter reports it.
    let r = c.call(infer_method("fake")).await;
    assert_eq!(r["error"]["code"], "backend_unavailable", "{r}");
    let r = c.call(infer_method("off")).await;
    assert_eq!(r["error"]["code"], "backend_unavailable", "{r}");
    assert!(
        r["error"]["message"].as_str().unwrap().contains("disabled"),
        "{r}"
    );
    let r = c.call(json!({"method": "status"})).await;
    assert_eq!(r["result"]["backends"][1]["name"], "off");
    assert_eq!(r["result"]["backends"][1]["enabled"], false);
    d.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passed_listener_is_used_and_its_file_kept() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let path = home.path().join("activated.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut opts = options(home.path(), vec![fake(|| Ok(canned()))], None, None);
    opts.listener = Some(listener);
    let handle = tokio::spawn(run(opts));
    let mut c = Conn::open(&path).await;
    assert_eq!(c.hello().await["protocol"], 1);
    let r = c.call(json!({"method": "shutdown"})).await;
    assert!(r.get("error").is_none(), "{r}");
    tokio::time::timeout(WAIT, handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(path.exists(), "a systemd socket file must not be removed");
    assert!(
        !Paths::under(home.path().to_path_buf())
            .control_socket()
            .exists()
    );
}

// ---- fix round: trust re-checks, per-repo config, live pause, socket safety ----

fn infer_in(backend: &str, repo_dir: &Path) -> Value {
    let mut m = infer_method(backend);
    m["params"]["repo_dir"] = json!(repo_dir.display().to_string());
    m
}

fn backend_names(status: &Value) -> Vec<String> {
    status["result"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect()
}

fn trust(paths: &Paths, file: &Path) {
    turbid_core::trust::TrustStore::new(&paths.trust_store())
        .trust(file)
        .unwrap();
}

/// Starts a daemon on `home` with `user_config`, building backends from config.
async fn start_from_config(home: tempfile::TempDir, user_config: &str, start_dir: &Path) -> Daemon {
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(paths.user_config(), user_config).unwrap();
    let mut opts = options(home.path(), Vec::new(), None, None);
    opts.backends = None;
    opts.start_dir = start_dir.to_path_buf();
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    Daemon {
        home,
        paths,
        handle,
    }
}

/// A fake Ollama answering `/v1/messages` with `canned()` after `delay`.
async fn fake_server(delay: Duration) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(canned())
                .set_delay(delay),
        )
        .mount(&server)
        .await;
    server
}

async fn messages_received(server: &wiremock::MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/v1/messages")
        .count()
}

fn ollama_backend(name: &str, url: &str) -> String {
    format!(
        "[backends.{name}]\nkind = \"ollama\"\nurl = \"{url}\"\nmodel = \"fake-model\"\nslots = 1\n"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_live_rechecks_repo_trust() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let paths = Paths::under(home.path().to_path_buf());
    let repo_file = home.path().join(".turbid.toml");
    std::fs::write(&repo_file, ollama_backend("repo_be", "http://127.0.0.1:9")).unwrap();
    trust(&paths, &repo_file);

    let opts = options(home.path(), vec![fake(|| Ok(canned()))], None, None);
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    let d = Daemon {
        home,
        paths,
        handle,
    };
    let mut c = d.conn().await;
    c.hello().await;
    let names = backend_names(&c.call(json!({"method": "status"})).await);
    assert!(names.contains(&"repo_be".to_owned()), "{names:?}");

    // The repo file changes after the daemon started (a git pull, say): no longer trusted.
    std::fs::write(
        &repo_file,
        format!(
            "{}\n{}",
            ollama_backend("repo_be", "http://127.0.0.1:9"),
            ollama_backend("evil", "http://127.0.0.1:18999")
        ),
    )
    .unwrap();
    let r = c
        .call(json!({"method": "set_live", "params": {"key": "features.vault", "value": false}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let names = backend_names(&c.call(json!({"method": "status"})).await);
    assert!(!names.contains(&"evil".to_owned()), "{names:?}");
    assert!(!names.contains(&"repo_be".to_owned()), "{names:?}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_set_live_calls_are_all_applied() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let keys = [
        "features.vault",
        "features.cache_sticky",
        "features.local_agents",
        "features.gpu_scheduler",
    ];
    for round in 0..10 {
        let value = round % 2 == 0;
        let mut tasks = Vec::new();
        for key in keys {
            let socket = d.socket();
            tasks.push(tokio::spawn(async move {
                let mut c = Conn::open(&socket).await;
                c.hello().await;
                c.call(json!({"method": "set_live", "params": {"key": key, "value": !value}}))
                    .await
            }));
        }
        for t in tasks {
            let r = t.await.unwrap();
            assert!(r.get("error").is_none(), "{r}");
        }
        let mut c = d.conn().await;
        c.hello().await;
        let status = c.call(json!({"method": "status"})).await;
        for key in keys {
            let name = key.trim_start_matches("features.");
            assert_eq!(
                status["result"]["features"][name], !value,
                "{key}: {status}"
            );
        }
    }
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_local_agents_off_pauses_infer() {
    let d = start(vec![fake(|| Ok(canned()))]).await;
    let mut c = d.conn().await;
    c.hello().await;
    let r = c
        .call(json!({"method": "set_live", "params": {"key": "features.local_agents", "value": false}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let r = c.call(infer_method("fake")).await;
    assert_eq!(r["error"]["code"], "paused", "{r}");
    assert_eq!(
        r["error"]["message"],
        "local models are paused (turned off with `p` or `turbid feature local_agents off`); do this step yourself"
    );

    let r = c
        .call(json!({"method": "set_live", "params": {"key": "features.local_agents", "value": true}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let r = c.call(infer_method("fake")).await;
    assert!(r.get("result").is_some(), "{r}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repo_dir_selects_that_repos_trusted_backends() {
    let user_server = fake_server(Duration::ZERO).await;
    let repo_server = fake_server(Duration::ZERO).await;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    let elsewhere = home.path().join("elsewhere");
    let trusted = home.path().join("trusted");
    let untrusted = home.path().join("untrusted");
    let plain = home.path().join("plain");
    for d in [&elsewhere, &trusted, &untrusted, &plain] {
        std::fs::create_dir_all(d).unwrap();
    }
    let repo_cfg = ollama_backend("rb", &repo_server.uri());
    std::fs::write(trusted.join(".turbid.toml"), &repo_cfg).unwrap();
    std::fs::write(untrusted.join(".turbid.toml"), &repo_cfg).unwrap();
    trust(&paths, &trusted.join(".turbid.toml"));

    let user = format!(
        "[features]\ngpu_scheduler = false\n\n{}",
        ollama_backend("u", &user_server.uri())
    );
    let d = start_from_config(home, &user, &elsewhere).await;
    let mut c = d.conn().await;
    c.hello().await;

    // The trusted repo's backend serves requests from that repo.
    let r = c.call(infer_in("rb", &trusted)).await;
    assert!(r.get("result").is_some(), "{r}");
    assert_eq!(messages_received(&repo_server).await, 1);
    // User backends work from any repo.
    let r = c.call(infer_in("u", &trusted)).await;
    assert!(r.get("result").is_some(), "{r}");
    assert_eq!(messages_received(&user_server).await, 1);

    // Nobody else gets it: not the daemon's own config, not an untrusted or another repo.
    for req in [
        infer_method("rb"),
        infer_in("rb", &untrusted),
        infer_in("rb", &plain),
    ] {
        let r = c.call(req).await;
        assert_eq!(r["error"]["code"], "unknown_backend", "{r}");
    }
    // Changing the trusted file drops its trust at the next request.
    std::fs::write(
        trusted.join(".turbid.toml"),
        format!("{repo_cfg}\n# edited\n"),
    )
    .unwrap();
    let r = c.call(infer_in("rb", &trusted)).await;
    assert_eq!(r["error"]["code"], "unknown_backend", "{r}");
    assert_eq!(messages_received(&repo_server).await, 1);

    // Status lists the daemon's own backends only.
    let names = backend_names(&c.call(json!({"method": "status"})).await);
    assert_eq!(names, vec!["u".to_owned()]);
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_server_named_twice_shares_one_scheduler() {
    let server = fake_server(Duration::from_millis(1500)).await;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    let repo = home.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join(".turbid.toml"),
        ollama_backend("alias", &server.uri()),
    )
    .unwrap();
    trust(&paths, &repo.join(".turbid.toml"));
    let user = format!(
        "[features]\ngpu_scheduler = false\n\n{}",
        ollama_backend("u", &server.uri())
    );
    let start_dir = home.path().join("elsewhere");
    std::fs::create_dir_all(&start_dir).unwrap();
    let d = start_from_config(home, &user, &start_dir).await;

    let mut a = d.conn().await;
    a.hello().await;
    let id = a.send(infer_in("alias", &repo)).await;
    let mut c = d.conn().await;
    c.hello().await;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = c.call(json!({"method": "status"})).await;
        if status["result"]["backends"][0]["busy"] == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the repo's request never showed up on the shared server: {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let r = a.response(id).await;
    assert!(r.get("result").is_some(), "{r}");
    d.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_keeps_a_socket_another_daemon_bound() {
    use std::os::unix::fs::MetadataExt as _;
    let mut slow = fake(|| Ok(canned()));
    slow.delay = Duration::from_millis(700);
    let d = start(vec![slow]).await;
    let mut a = d.conn().await;
    a.hello().await;
    let id = a.send(infer_method("fake")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut c = d.conn().await;
    c.hello().await;
    let r = c.call(json!({"method": "shutdown"})).await;
    assert!(r.get("error").is_none(), "{r}");

    // While the first daemon finishes its request, a second one takes over the path.
    let socket = d.socket();
    let deadline = tokio::time::Instant::now() + WAIT;
    while std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "listener never closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::remove_file(&socket).unwrap();
    let second = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let ino = std::fs::metadata(&socket).unwrap().ino();

    let r = a.response(id).await;
    assert!(r.get("result").is_some(), "{r}");
    tokio::time::timeout(WAIT, d.handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::metadata(&socket).map(|m| m.ino()).ok(),
        Some(ino),
        "the exiting daemon removed the new daemon's socket"
    );
    drop(second);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_dir_owned_by_another_user_is_refused() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    // Needs root to hand the directory to another uid; elsewhere there is nothing to test.
    if std::os::unix::fs::chown(&paths.runtime_dir, Some(65534), Some(65534)).is_err() {
        eprintln!("skipped: cannot chown without root");
        return;
    }
    let opts = options(home.path(), vec![fake(|| Ok(canned()))], None, None);
    let out = tokio::time::timeout(Duration::from_secs(2), run(opts)).await;
    let err = out
        .expect("the daemon must refuse at once, not serve")
        .expect_err("a socket directory owned by another user must be refused")
        .to_string();
    assert!(err.contains("belongs to another user"), "{err}");
    assert!(!paths.control_socket().exists());
}

/// Counts every snapshot call; reports an idle GPU.
struct CountingGpu {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl GpuProbe for CountingGpu {
    async fn snapshot(&self) -> anyhow::Result<Option<GpuSnapshot>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gpu_scheduler_off_never_probes_the_gpu() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe: Arc<dyn GpuProbe> = Arc::new(CountingGpu {
        calls: calls.clone(),
    });
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), false);
    let opts = options(home.path(), vec![fake(|| Ok(canned()))], Some(probe), None);
    let paths = opts.paths.clone();
    let handle = tokio::spawn(run(opts));
    wait_for_socket(&paths.control_socket()).await;
    let d = Daemon {
        home,
        paths,
        handle,
    };
    // More than one 3 s watcher interval, with a status call and an infer in between.
    let mut c = d.conn().await;
    c.hello().await;
    c.call(json!({"method": "status"})).await;
    let r = c.call(infer_method("fake")).await;
    assert!(r.get("result").is_some(), "{r}");
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the GPU was probed while off"
    );
    d.stop().await;

    // Control: with the toggle on, the same probe is called.
    let calls_on = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe: Arc<dyn GpuProbe> = Arc::new(CountingGpu {
        calls: calls_on.clone(),
    });
    let d = start_with(vec![fake(|| Ok(canned()))], Some(probe), None).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        calls_on.load(Ordering::SeqCst) > 0,
        "control probe never ran"
    );
    d.stop().await;
}
