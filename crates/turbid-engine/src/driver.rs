//! Runs Claude Code headless and turns its stdout into [`EngineEvent`]s.
//!
//! One tokio task owns the child process. The chat talks to it through an [`EngineHandle`]
//! (cheap to clone, never blocks) and reads events from a channel. The task also owns the
//! [`Journal`]: user messages are journaled before they are written, acknowledged when Claude
//! Code echoes them, and re-sent after a crash. A child that dies on its own is restarted with
//! `--resume` (see [`crate::supervisor`]); after three failed restarts in a row the engine
//! reports [`EngineEvent::Dead`] and waits for a relaunch or shutdown.

use crate::journal::Journal;
use crate::protocol::{ControlIn, ControlOut, Inbound, InitInfo, PermissionAnswer, out};
use crate::supervisor::{Backoff, with_resume_fork};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child as Proc, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use turbid_core::platform::DetachExt as _;

/// The flags that make `claude` speak stream-json both ways and send permission prompts to the
/// host. Verified with claude 2.1.346: without `--permission-prompt-tool stdio` a tool that
/// needs permission is denied with no `can_use_tool` request.
pub const HEADLESS_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--replay-user-messages",
    "--permission-prompt-tool",
    "stdio",
];

/// How long a child gets to exit after its stdin closes before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// Lines of stderr kept for error banners.
const STDERR_LINES: usize = 40;

/// How to start Claude Code for one route. `args` are the extra arguments (model, settings,
/// plugin dirs, …); [`HEADLESS_ARGS`] are added in front.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
    pub env_remove: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    /// The route name shown and journaled (`claude`, `local:qwen3-8b`, …).
    pub route: String,
    /// Resume into a new session (`--fork-session`). Cleared once the child reports a session,
    /// so a restart resumes the fork instead of forking again.
    pub fork: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// A child started; `resumed` names the session it resumed.
    Spawned { resumed: Option<String> },
    /// The `initialize` answer: commands, models, agents, permission mode.
    Ready(Box<InitInfo>),
    /// Any line from Claude Code the engine did not consume itself.
    Line(Box<Inbound>),
    /// A stdout line that was not JSON.
    Garbage(String),
    /// The child died on its own; the engine restarts it after `wait`.
    Restarting {
        attempt: usize,
        wait: Duration,
        stderr_tail: String,
    },
    /// Restarts failed; nothing runs until a relaunch.
    Dead { stderr_tail: String },
    /// The engine stopped because the host asked.
    Exited,
    /// A relaunch let go of the old child: every line it wrote came before this event, and
    /// everything after it is the new child's. Sent before the new child is spawned.
    Switched,
}

enum Cmd {
    User {
        uuid: String,
        body: Value,
        text: String,
    },
    Permission {
        request_id: String,
        answer: PermissionAnswer,
    },
    Request {
        req: ControlOut,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Withdraw {
        uuid: String,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Relaunch {
        spec: Box<LaunchSpec>,
        resume: Option<String>,
        chat: String,
    },
    Shutdown,
}

/// The chat's side of the engine.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl EngineHandle {
    /// Send a user message. Returns its uuid at once; it is journaled before it is written.
    pub fn send_user(&self, content: Vec<Value>, text: &str) -> String {
        let uuid = uuid::Uuid::new_v4().to_string();
        self.send_user_as(&uuid, content, text);
        uuid
    }

    /// Send a user message under a new `uuid` of the host's, for a later [`Self::withdraw`].
    pub fn send_user_as(&self, uuid: &str, content: Vec<Value>, text: &str) {
        let _ = self.tx.send(Cmd::User {
            uuid: uuid.to_owned(),
            body: out::user(uuid, content),
            text: text.to_owned(),
        });
    }

    /// Take back a message sent before. The answer's `cancelled` is true when Claude never got
    /// it and never will, a restart included; false when Claude Code already took it.
    pub fn withdraw(&self, uuid: &str) -> oneshot::Receiver<Result<Value, String>> {
        let (reply, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Cmd::Withdraw { reply, .. })) =
            self.tx.send(Cmd::Withdraw {
                uuid: uuid.to_owned(),
                reply,
            })
        {
            let _ = reply.send(Err("engine stopped".to_owned()));
        }
        rx
    }

    pub fn answer_permission(&self, request_id: &str, answer: PermissionAnswer) {
        let _ = self.tx.send(Cmd::Permission {
            request_id: request_id.to_owned(),
            answer,
        });
    }

    /// Send a control request; the receiver gets Claude Code's answer, or an error if the child
    /// restarts first.
    pub fn request(&self, req: ControlOut) -> oneshot::Receiver<Result<Value, String>> {
        let (reply, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Cmd::Request { reply, .. })) =
            self.tx.send(Cmd::Request { req, reply })
        {
            let _ = reply.send(Err("engine stopped".to_owned()));
        }
        rx
    }

    pub fn interrupt(&self) {
        drop(self.request(ControlOut::Interrupt));
    }

    /// Stop the current child and start `spec`. With a new `chat`, anything still pending in
    /// the old chat is dropped, never re-sent: this is how a local → Claude switch keeps local
    /// messages off Claude.
    pub fn relaunch(&self, spec: LaunchSpec, resume: Option<String>, chat: &str) {
        let _ = self.tx.send(Cmd::Relaunch {
            spec: Box::new(spec),
            resume,
            chat: chat.to_owned(),
        });
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(Cmd::Shutdown);
    }
}

pub struct EngineConfig {
    pub spec: LaunchSpec,
    /// Turbid's id for this conversation (the journal key).
    pub chat: String,
    pub journal: Journal,
    pub resume: Option<String>,
}

/// Start the engine task. Events arrive on the returned receiver until `Exited`.
pub fn start(cfg: EngineConfig) -> (EngineHandle, mpsc::UnboundedReceiver<EngineEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    tokio::spawn(Engine::new(cfg, ev_tx).run(rx));
    (EngineHandle { tx }, ev_rx)
}

struct Child {
    proc: Proc,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    init_id: String,
}

impl Child {
    fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|q| q.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

struct Engine {
    spec: LaunchSpec,
    chat: String,
    journal: Journal,
    events: mpsc::UnboundedSender<EngineEvent>,
    session: Option<String>,
    pending: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    /// The message each `cancel_async_message` sent is about, by request id.
    withdrawing: HashMap<String, String>,
    backoff: Backoff,
    next_id: u64,
    /// Shutdown arrived while waiting to restart.
    stopping: bool,
}

impl Engine {
    fn new(cfg: EngineConfig, events: mpsc::UnboundedSender<EngineEvent>) -> Self {
        Self {
            spec: cfg.spec,
            chat: cfg.chat,
            journal: cfg.journal,
            events,
            session: cfg.resume,
            pending: HashMap::new(),
            withdrawing: HashMap::new(),
            backoff: Backoff::default(),
            next_id: 0,
            stopping: false,
        }
    }

    fn emit(&self, e: EngineEvent) {
        let _ = self.events.send(e);
    }

    fn request_id(&mut self) -> String {
        self.next_id += 1;
        format!("turbid-{}", self.next_id)
    }

    async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
        let mut child = self.spawn_or_dead().await;
        loop {
            let Some(c) = child.as_mut() else {
                // Dead: only a relaunch or shutdown does anything.
                match cmds.recv().await {
                    None | Some(Cmd::Shutdown) => break,
                    Some(Cmd::Relaunch { spec, resume, chat }) => {
                        self.switch(*spec, resume, chat);
                        self.emit(EngineEvent::Switched);
                        child = self.spawn_or_dead().await;
                    }
                    Some(Cmd::Request { reply, .. }) => {
                        let _ = reply.send(Err("Claude Code is not running".to_owned()));
                    }
                    Some(Cmd::Withdraw { uuid, reply }) => {
                        let _ = reply.send(self.withdraw_unsent(&uuid));
                    }
                    Some(Cmd::User { uuid, body, text }) => {
                        // Keep it: the next relaunch of this chat sends it.
                        let _ = self.journal.append(&self.chat, &uuid, &body, &text);
                    }
                    Some(Cmd::Permission { .. }) => {}
                }
                continue;
            };
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    None | Some(Cmd::Shutdown) => {
                        stop(c).await;
                        break;
                    }
                    Some(Cmd::User { uuid, body, text }) => {
                        if let Err(e) = self.journal.append(&self.chat, &uuid, &body, &text) {
                            tracing::warn!("journal append failed: {e}");
                        }
                        write(c, &body).await;
                    }
                    Some(Cmd::Permission { request_id, answer }) => {
                        write(c, &out::permission(&request_id, &answer)).await;
                    }
                    Some(Cmd::Request { req, reply }) => {
                        let id = self.request_id();
                        self.pending.insert(id.clone(), reply);
                        write(c, &out::control_request(&id, &req)).await;
                    }
                    Some(Cmd::Withdraw { uuid, reply }) => {
                        let id = self.request_id();
                        self.pending.insert(id.clone(), reply);
                        self.withdrawing.insert(id.clone(), uuid.clone());
                        let req = ControlOut::CancelAsyncMessage { message_uuid: uuid };
                        write(c, &out::control_request(&id, &req)).await;
                    }
                    Some(Cmd::Relaunch { spec, resume, chat }) => {
                        stop(c).await;
                        // Lines the old child wrote before it stopped still count: an echo
                        // among them acks a message, so the next child does not get it again.
                        while let Ok(Some(line)) =
                            tokio::time::timeout(EXIT_GRACE, c.lines.recv()).await
                        {
                            self.on_line(c, &line).await;
                        }
                        self.fail_pending("Claude Code was relaunched");
                        self.switch(*spec, resume, chat);
                        self.emit(EngineEvent::Switched);
                        child = self.spawn_or_dead().await;
                    }
                },
                line = c.lines.recv() => match line {
                    Some(line) => self.on_line(c, &line).await,
                    None => {
                        // stdout closed: the child is exiting on its own.
                        let tail = c.stderr_tail();
                        let _ = tokio::time::timeout(EXIT_GRACE, c.proc.wait()).await;
                        let _ = c.proc.kill().await;
                        self.fail_pending("Claude Code exited");
                        child = self.restart(tail, &mut cmds).await;
                        if self.stopping {
                            break;
                        }
                    }
                },
            }
        }
        self.fail_pending("engine stopped");
        self.emit(EngineEvent::Exited);
    }

    fn switch(&mut self, spec: LaunchSpec, resume: Option<String>, chat: String) {
        if chat != self.chat {
            let _ = self.journal.drop_pending(&self.chat);
        }
        self.spec = spec;
        self.chat = chat;
        self.session = resume;
        self.backoff.progress();
    }

    /// Take back a message while no child runs: only the journal has it.
    fn withdraw_unsent(&self, uuid: &str) -> Result<Value, String> {
        self.journal
            .withdraw(uuid)
            .map(|taken| json!({"cancelled": taken}))
            .map_err(|e| e.to_string())
    }

    fn fail_pending(&mut self, why: &str) {
        self.withdrawing.clear();
        for (_, reply) in self.pending.drain() {
            let _ = reply.send(Err(why.to_owned()));
        }
    }

    /// Restart after a crash, with backoff. Commands are still served while waiting, so a
    /// shutdown or relaunch never waits out the backoff.
    async fn restart(
        &mut self,
        stderr_tail: String,
        cmds: &mut mpsc::UnboundedReceiver<Cmd>,
    ) -> Option<Child> {
        loop {
            let Some(wait) = self.backoff.next_wait() else {
                self.emit(EngineEvent::Dead { stderr_tail });
                return None;
            };
            self.emit(EngineEvent::Restarting {
                attempt: self.backoff.attempts(),
                wait,
                stderr_tail: stderr_tail.clone(),
            });
            let sleep = tokio::time::sleep(wait);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    cmd = cmds.recv() => match cmd {
                        None | Some(Cmd::Shutdown) => {
                            self.stopping = true;
                            return None;
                        }
                        Some(Cmd::Relaunch { spec, resume, chat }) => {
                            self.switch(*spec, resume, chat);
                            self.emit(EngineEvent::Switched);
                            return self.spawn_or_dead().await;
                        }
                        Some(Cmd::Request { reply, .. }) => {
                            let _ = reply.send(Err("Claude Code is restarting".to_owned()));
                        }
                        Some(Cmd::Withdraw { uuid, reply }) => {
                            let _ = reply.send(self.withdraw_unsent(&uuid));
                        }
                        Some(Cmd::User { uuid, body, text }) => {
                            // Journaled: the restarted child gets it with the other unacked.
                            let _ = self.journal.append(&self.chat, &uuid, &body, &text);
                        }
                        Some(Cmd::Permission { .. }) => {}
                    },
                }
            }
            match self.spawn().await {
                Ok(c) => return Some(c),
                Err(e) => tracing::warn!("restart failed: {e:#}"),
            }
        }
    }

    async fn spawn_or_dead(&mut self) -> Option<Child> {
        match self.spawn().await {
            Ok(c) => Some(c),
            Err(e) => {
                self.emit(EngineEvent::Dead {
                    stderr_tail: format!("{e:#}"),
                });
                None
            }
        }
    }

    async fn spawn(&mut self) -> anyhow::Result<Child> {
        let mut args: Vec<String> = HEADLESS_ARGS.iter().map(|s| (*s).to_owned()).collect();
        args.extend(with_resume_fork(
            &self.spec.args,
            self.session.as_deref(),
            self.spec.fork,
        ));
        let mut cmd = Command::new(&self.spec.program);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Its own process group: a Ctrl+C or Ctrl+Z typed while the chat lends the
            // terminal to an editor must not reach Claude Code.
            .own_group();
        for k in &self.spec.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &self.spec.env {
            cmd.env(k, v);
        }
        if let Some(dir) = &self.spec.cwd {
            cmd.current_dir(dir);
        }
        let mut proc = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("could not start {}: {e}", self.spec.program.display()))?;
        let stdin = proc.stdin.take();
        let stdout = proc
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
        let stderr_pipe = proc.stderr.take();

        let (line_tx, lines) = mpsc::channel(1024);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            while let Some(line) = next_line_lossy(&mut reader, &mut raw).await {
                if line_tx.send(line).await.is_err() {
                    break;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LINES)));
        if let Some(pipe) = stderr_pipe {
            let buf = Arc::clone(&stderr);
            tokio::spawn(async move {
                let mut reader = BufReader::new(pipe);
                let mut raw = Vec::new();
                while let Some(line) = next_line_lossy(&mut reader, &mut raw).await {
                    if let Ok(mut q) = buf.lock() {
                        if q.len() == STDERR_LINES {
                            q.pop_front();
                        }
                        q.push_back(line);
                    }
                }
            });
        }

        let init_id = self.request_id();
        let mut child = Child {
            proc,
            stdin,
            lines,
            stderr,
            init_id,
        };
        self.emit(EngineEvent::Spawned {
            resumed: self.session.clone(),
        });
        let init = out::control_request(&child.init_id, &ControlOut::Initialize);
        write(&mut child, &init).await;
        for (_, body) in self.journal.unacked(&self.chat).unwrap_or_default() {
            write(&mut child, &body).await;
        }
        let _ = self
            .journal
            .set_chat(&self.chat, self.session.as_deref(), &self.spec.route);
        Ok(child)
    }

    async fn on_line(&mut self, c: &mut Child, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let inbound = match Inbound::parse(line) {
            Ok(i) => i,
            Err(_) => {
                self.emit(EngineEvent::Garbage(line.to_owned()));
                return;
            }
        };
        if let Some(s) = inbound.session_id()
            && !s.is_empty()
        {
            // The fork exists now: a restart resumes it.
            self.spec.fork = false;
            if self.session.as_deref() != Some(s) {
                self.session = Some(s.to_owned());
                let _ = self.journal.set_chat(&self.chat, Some(s), &self.spec.route);
            }
        }
        match &inbound {
            Inbound::ControlResponse(r) => {
                let body = &r.response;
                if body.request_id == c.init_id {
                    if let Ok(v) = body.result() {
                        let info: InitInfo = serde_json::from_value(v).unwrap_or_default();
                        self.emit(EngineEvent::Ready(Box::new(info)));
                        return;
                    }
                } else if let Some(reply) = self.pending.remove(&body.request_id) {
                    let answer = body.result();
                    if let Some(uuid) = self.withdrawing.remove(&body.request_id)
                        && answer.as_ref().is_ok_and(|v| v["cancelled"] == true)
                        && let Err(e) = self.journal.withdraw(&uuid)
                    {
                        // A crash before the end of this chat would send it again.
                        tracing::warn!(error = %e, "could not mark a message as taken back in the journal");
                    }
                    let _ = reply.send(answer);
                    return;
                }
            }
            Inbound::User(u) if u.is_replay => {
                if let Some(id) = &u.uuid
                    && let Err(e) = self.journal.ack(id)
                {
                    // It will be sent again after a restart.
                    tracing::warn!(error = %e, "could not mark a message as echoed in the journal");
                }
            }
            Inbound::Result(_) => self.backoff.progress(),
            Inbound::ControlRequest(req) => {
                if let ControlIn::Other { subtype, .. } = &req.request {
                    let msg = format!("turbid does not handle {subtype}");
                    write(c, &out::control_error(&req.request_id, &msg)).await;
                }
            }
            _ => {}
        }
        self.emit(EngineEvent::Line(Box::new(inbound)));
    }
}

async fn write(c: &mut Child, v: &Value) {
    let Some(stdin) = c.stdin.as_mut() else {
        return;
    };
    let mut line = v.to_string();
    line.push('\n');
    if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
        // The child is gone; its exit is noticed when stdout closes.
        c.stdin = None;
    }
}

/// Close stdin, give the child a moment to finish, then kill it.
async fn stop(c: &mut Child) {
    c.stdin = None;
    if tokio::time::timeout(EXIT_GRACE, c.proc.wait())
        .await
        .is_err()
    {
        let _ = c.proc.kill().await;
    }
}

/// The next line of `r`, with invalid UTF-8 replaced instead of ending the stream (as
/// `Lines::next_line` does). `None` only at EOF or on an I/O error.
pub async fn next_line_lossy(
    r: &mut (impl tokio::io::AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
) -> Option<String> {
    buf.clear();
    match r.read_until(b'\n', buf).await {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            if buf.last() == Some(&b'\n') {
                buf.pop();
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
            }
            Some(String::from_utf8_lossy(buf).into_owned())
        }
    }
}

#[cfg(test)]
mod line_tests {
    use super::next_line_lossy;

    #[tokio::test]
    async fn invalid_utf8_does_not_end_the_stream() {
        let mut r = tokio::io::BufReader::new(&b"ok\n\xff\xfe bad\r\nafter\nlast"[..]);
        let mut buf = Vec::new();
        assert_eq!(
            next_line_lossy(&mut r, &mut buf).await.as_deref(),
            Some("ok")
        );
        assert_eq!(
            next_line_lossy(&mut r, &mut buf).await.as_deref(),
            Some("\u{fffd}\u{fffd} bad")
        );
        assert_eq!(
            next_line_lossy(&mut r, &mut buf).await.as_deref(),
            Some("after")
        );
        assert_eq!(
            next_line_lossy(&mut r, &mut buf).await.as_deref(),
            Some("last")
        );
        assert_eq!(next_line_lossy(&mut r, &mut buf).await, None);
    }
}
