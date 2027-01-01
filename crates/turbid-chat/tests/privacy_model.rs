//! Model-based test of the route-switch privacy rule: nothing local ever reaches a Claude child.
//!
//! The chat's state machine is driven through random interleavings of what the user does
//! (typing, `/route`, Ctrl+T, `/clear`, answering permission prompts, rewinding) and what the
//! world does (launches finishing or failing, old children still writing while they are
//! drained, echoes, permission requests, restarts, death). A model of `run.rs` and the engine
//! (generations, chat ids, the journal's unacknowledged messages, which child gets a command)
//! delivers the chat's effects, and checks after every step:
//!
//! - a message typed while the chat was aimed at a local route never reaches a Claude child,
//!   neither directly nor re-sent from the journal;
//! - a permission request from a local child is never answered into a Claude child;
//! - a rewind never names a local message id to a Claude child;
//! - a Claude launch never resumes a session a local child produced;
//! - the unsent text of a local chat a crash interrupted never reaches a Claude child, however
//!   its recovery is interleaved with switches and failed launches.
//!
//! `PROPTEST_CASES` raises the number of runs (CI default below).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use turbid_chat::recover::{Interrupted, Unsent};
use turbid_chat::state::{ChatState, Effect, Msg, maybe_local, update};
use turbid_chat::{RelaunchRequest, RouteChoice};
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::ChatTheme;

#[derive(Debug, Clone)]
enum Op {
    /// Type a message and press Enter.
    Say,
    /// `/loop clear`, then a new `/loop`.
    Loop,
    /// Long enough for the loop's next round.
    Later,
    Route(u8),
    CtrlT,
    Clear,
    Esc,
    /// Esc twice on an empty input, then Enter on the rewind picker.
    Rewind,
    Allow,
    Deny,
    Tick,
    /// The latest launch finishes: ok, and where a default route lands.
    Resolve {
        ok: bool,
        default_claude: bool,
    },
    /// The engine lets go of the oldest child still being drained.
    Switched,
    Init,
    Echo,
    Text,
    Ask,
    Result,
    Ready,
    Restart,
    Dead,
    /// `!command`: its output goes with the next message.
    Bang,
    /// The oldest running `!` command finishes.
    BangDone,
    AddDir,
    /// The lookup finds a chat interrupted on this route, with unsent text.
    Offer(u8),
    /// Enter on the empty input: takes the offer, if there is one.
    TakeOffer,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => Just(Op::Say),
        1 => Just(Op::Loop),
        2 => Just(Op::Later),
        2 => (0u8..3).prop_map(Op::Route),
        1 => Just(Op::CtrlT),
        1 => Just(Op::Clear),
        1 => Just(Op::Esc),
        1 => Just(Op::Rewind),
        2 => Just(Op::Allow),
        1 => Just(Op::Deny),
        1 => Just(Op::Tick),
        4 => (any::<bool>(), any::<bool>()).prop_map(|(a, b)| Op::Resolve { ok: a || b, default_claude: b }),
        3 => Just(Op::Switched),
        2 => Just(Op::Init),
        3 => Just(Op::Echo),
        1 => Just(Op::Text),
        2 => Just(Op::Ask),
        2 => Just(Op::Result),
        1 => Just(Op::Ready),
        1 => Just(Op::Restart),
        1 => Just(Op::Dead),
        1 => Just(Op::Bang),
        2 => Just(Op::BangDone),
        1 => Just(Op::AddDir),
        2 => (0u8..3).prop_map(Op::Offer),
        3 => Just(Op::TakeOffer),
    ]
}

const ROUTES: [&str; 3] = ["claude", "local:qwen", "local:llama"];

#[derive(Debug)]
struct Child {
    route: String,
    session: String,
    alive: bool,
    /// Messages it received (tokens) and has not echoed yet.
    unechoed: Vec<String>,
    requests: BTreeSet<String>,
    uuids: BTreeSet<String>,
    n: usize,
}

impl Child {
    fn claude(&self) -> bool {
        self.route == "claude"
    }
}

struct Pending {
    generation: u64,
    chat: String,
    request: RelaunchRequest,
}

struct World {
    s: ChatState,
    now: u64,
    said: usize,
    /// Recoveries that ended with their text in the input.
    recovered: usize,
    /// Token -> typed while aimed at a local route.
    tainted: BTreeMap<String, bool>,
    generation: u64,
    chat: String,
    chats: usize,
    pending: Vec<Pending>,
    /// The engine, once one started: its chat, and its children in spawn order.
    engine: Option<String>,
    children: Vec<Child>,
    /// Index of the child whose lines the engine passes on now (older ones were let go).
    emitting: usize,
    /// Per chat: tokens sent and not acknowledged by an echo (the journal).
    unacked: BTreeMap<String, Vec<String>>,
    local_sessions: BTreeSet<String>,
    local_uuids: BTreeSet<String>,
    local_requests: BTreeSet<String>,
    /// `!` commands running: epoch, command, token in their output.
    shells: Vec<(u64, String, String)>,
    log: Vec<String>,
}

impl World {
    fn new() -> Self {
        let mut s = ChatState::new(ChatTheme::plain(), "…");
        s.routes = ROUTES.iter().map(|r| (*r).to_owned()).collect();
        let mut w = Self {
            s,
            now: 0,
            said: 0,
            recovered: 0,
            tainted: BTreeMap::new(),
            generation: 0,
            chat: "chat-0".into(),
            chats: 1,
            pending: Vec::new(),
            engine: None,
            children: Vec::new(),
            emitting: 0,
            unacked: BTreeMap::new(),
            local_sessions: BTreeSet::new(),
            local_uuids: BTreeSet::new(),
            local_requests: BTreeSet::new(),
            shells: Vec::new(),
            log: Vec::new(),
        };
        // `run.rs` starts the first launch on the configured route before any key.
        w.pending.push(Pending {
            generation: 0,
            chat: w.chat.clone(),
            request: RelaunchRequest {
                route: RouteChoice::Default,
                resume: None,
                add_dirs: Vec::new(),
                fork: false,
                auto: false,
            },
        });
        w
    }

    fn fail(&self, why: String) -> ! {
        panic!("{why}\n--- steps:\n{}", self.log.join("\n"));
    }

    fn msg(&mut self, m: Msg) {
        let fx = update(&mut self.s, m);
        self.effects(fx);
    }

    fn key(&mut self, code: KeyCode, m: KeyModifiers) {
        self.msg(Msg::Key(KeyEvent::new(code, m)));
    }

    fn typed(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn line(&mut self, v: Value) {
        self.msg(Msg::Engine(EngineEvent::Line(Box::new(
            Inbound::from_value(v),
        ))));
    }

    /// The child that gets commands: the newest one (commands queue behind a relaunch).
    fn target(&mut self) -> Option<usize> {
        if self.engine.is_none() || self.children.is_empty() {
            return None;
        }
        let i = self.children.len() - 1;
        self.children[i].alive.then_some(i)
    }

    fn deliver(&mut self, child: usize, token: &str) {
        let c = &mut self.children[child];
        if c.claude() && self.tainted.get(token).copied().unwrap_or(false) {
            let why =
                format!("LEAK: {token}, typed for a local route, reached Claude child {child}");
            self.fail(why);
        }
        c.unechoed.push(token.to_owned());
    }

    fn effects(&mut self, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::Send(o) => {
                    // Every token in what goes out: the text and the content blocks (which
                    // also carry `!` output).
                    let all = format!("{} {}", o.text, serde_json::to_string(&o.content).unwrap());
                    let tokens: Vec<String> = all
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|t| self.tainted.contains_key(*t))
                        .map(str::to_owned)
                        .collect();
                    if tokens.is_empty() || self.engine.is_none() {
                        // `run.rs` has no engine to give it to.
                        continue;
                    }
                    let chat = self.engine.clone().unwrap();
                    for token in tokens {
                        self.unacked
                            .entry(chat.clone())
                            .or_default()
                            .push(token.clone());
                        if let Some(t) = self.target() {
                            self.deliver(t, &token);
                        }
                    }
                }
                Effect::RunShell { epoch, cmd } => {
                    let token = cmd.trim_start_matches("echo ").to_owned();
                    self.shells.push((epoch, cmd, token));
                }
                Effect::Permission { request_id, .. } => {
                    if let Some(t) = self.target()
                        && self.children[t].claude()
                        && self.local_requests.contains(&request_id)
                    {
                        self.fail(format!(
                            "LEAK: local permission request {request_id} answered into Claude child {t}"
                        ));
                    }
                }
                Effect::Rewind { user_message_id } => {
                    if let Some(t) = self.target()
                        && self.children[t].claude()
                        && self.local_uuids.contains(&user_message_id)
                    {
                        self.fail(format!(
                            "LEAK: local message id {user_message_id} sent to Claude child {t} in a rewind"
                        ));
                    }
                }
                Effect::Relaunch { request, new_chat } => {
                    if new_chat {
                        self.chat = format!("chat-{}", self.chats);
                        self.chats += 1;
                    }
                    self.generation += 1;
                    self.pending.push(Pending {
                        generation: self.generation,
                        chat: self.chat.clone(),
                        request,
                    });
                }
                _ => {}
            }
        }
    }

    fn spawn(&mut self, route: String, session: Option<String>) -> usize {
        let i = self.children.len();
        let session = session.unwrap_or_else(|| format!("s-{i}"));
        if route != "claude" {
            self.local_sessions.insert(session.clone());
        }
        self.children.push(Child {
            route,
            session,
            alive: true,
            unechoed: Vec::new(),
            requests: BTreeSet::new(),
            uuids: BTreeSet::new(),
            n: 0,
        });
        // A new child gets the chat's unacknowledged messages first.
        let chat = self.engine.clone().unwrap();
        for t in self.unacked.get(&chat).cloned().unwrap_or_default() {
            self.deliver(i, &t);
        }
        i
    }

    fn resolve(&mut self, ok: bool, default_claude: bool) {
        // Only the latest launch counts; earlier ones lost to a later switch.
        let Some(p) = self.pending.pop() else { return };
        self.pending.clear();
        if p.generation != self.generation {
            return;
        }
        if !ok {
            self.msg(Msg::AttachFailed("launch failed".into()));
            return;
        }
        let route = match &p.request.route {
            RouteChoice::Claude => "claude".to_owned(),
            RouteChoice::Local(b) => format!("local:{b}"),
            RouteChoice::Default if default_claude => "claude".to_owned(),
            RouteChoice::Default => "local:qwen".to_owned(),
        };
        if route == "claude"
            && let Some(sid) = &p.request.resume
            && self.local_sessions.contains(sid)
        {
            self.fail(format!("LEAK: a Claude launch resumes local session {sid}"));
        }
        if route == "claude"
            && let Some(d) = p.request.add_dirs.iter().find(|d| {
                self.tainted
                    .get(d.trim_start_matches("/tmp/"))
                    .copied()
                    .unwrap_or(false)
            })
        {
            self.fail(format!(
                "LEAK: folder {d}, added on a local route, given to a Claude launch"
            ));
        }
        let fresh = self.engine.is_none();
        if let Some(old) = &self.engine
            && *old != p.chat
        {
            // The journal drops the old chat's pending messages on a chat change.
            self.unacked.remove(old);
        }
        self.engine = Some(p.chat.clone());
        if fresh {
            self.emitting = self.children.len();
        }
        self.spawn(route.clone(), p.request.resume.clone());
        self.msg(Msg::Attached {
            route,
            notes: vec![],
        });
        if fresh {
            self.msg(Msg::Engine(EngineEvent::Switched));
        }
        // Recovered text waits in the input: the user sends it, and it must not be a leak.
        if self.s.prompts.is_empty() && self.s.input.text().starts_with("rec") {
            self.recovered += 1;
            self.key(KeyCode::Enter, KeyModifiers::NONE);
        }
    }

    /// The child whose lines arrive now, if it can still write.
    fn emitter(&self) -> Option<usize> {
        let c = self.children.get(self.emitting)?;
        c.alive.then_some(self.emitting)
    }

    fn emit(&mut self, op: &Op) {
        let Some(i) = self.emitter() else { return };
        let c = &mut self.children[i];
        c.n += 1;
        let n = c.n;
        let local = !c.claude();
        let sid = c.session.clone();
        match op {
            Op::Init => {
                let v =
                    json!({"type": "system", "subtype": "init", "session_id": sid, "model": "m"});
                self.line(v);
            }
            Op::Echo => {
                if c.unechoed.is_empty() {
                    return;
                }
                let token = c.unechoed.remove(0);
                let uuid = format!("u-{i}-{n}");
                c.uuids.insert(uuid.clone());
                if local {
                    self.local_uuids.insert(uuid.clone());
                }
                for list in self.unacked.values_mut() {
                    list.retain(|t| *t != token);
                }
                let v = json!({"type": "user", "isReplay": true, "uuid": uuid, "session_id": sid,
                    "message": {"role": "user", "content": format!("{token} hello")}});
                self.line(v);
            }
            Op::Text => {
                let v = json!({"type": "assistant", "session_id": sid, "message": {"id": format!("a-{i}-{n}"),
                    "content": [{"type": "text", "text": format!("answer from {}", if local {"local"} else {"claude"})}]}});
                self.line(v);
            }
            Op::Ask => {
                let id = format!("r-{i}-{n}");
                c.requests.insert(id.clone());
                if local {
                    self.local_requests.insert(id.clone());
                }
                let v = json!({"type": "control_request", "request_id": id,
                    "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "cat secret"}}});
                self.line(v);
            }
            Op::Result => {
                let v = json!({"type": "result", "subtype": "success", "session_id": sid, "duration_ms": 1,
                    "total_cost_usd": 0.0, "usage": {"output_tokens": 1}});
                self.line(v);
            }
            _ => {}
        }
    }

    fn step(&mut self, op: &Op) {
        self.log.push(format!(
            "{op:?}  [route {} target {} attached {} children {:?} emitting {}]",
            self.s.status.route,
            self.s.target_route(),
            self.s.attached,
            self.children
                .iter()
                .map(|c| (c.route.as_str(), c.alive))
                .collect::<Vec<_>>(),
            self.emitting
        ));
        let idle_input = self.s.prompts.is_empty() && self.s.picker.is_none();
        match op {
            Op::Say if idle_input => {
                self.said += 1;
                let token = format!("m{}", self.said);
                // Before the first launch attaches, the chat shows a placeholder: the message goes
                // wherever the configured route turns out to be, which the launcher decides.
                let target = self.s.target_route();
                let local = target != "…" && maybe_local(target);
                self.tainted.insert(token.clone(), local);
                self.typed(&format!("{token} hello"));
                self.key(KeyCode::Enter, KeyModifiers::NONE);
            }
            Op::Loop if idle_input => {
                self.said += 1;
                let token = format!("l{}", self.said);
                let target = self.s.target_route();
                let local = target != "…" && maybe_local(target);
                self.tainted.insert(token.clone(), local);
                self.typed("/loop clear ");
                self.key(KeyCode::Enter, KeyModifiers::NONE);
                self.typed(&format!("/loop 1m {token} hello"));
                self.key(KeyCode::Enter, KeyModifiers::NONE);
            }
            Op::Later => self.tick(61_000),
            Op::Route(r) if idle_input => {
                let unknown = self.s.target_route() == "…";
                self.typed(&format!("/route {} ", ROUTES[usize::from(*r)]));
                self.key(KeyCode::Enter, KeyModifiers::NONE);
                self.left_unknown(unknown);
            }
            Op::Clear if idle_input => {
                self.typed("/clear ");
                self.key(KeyCode::Enter, KeyModifiers::NONE);
            }
            Op::CtrlT if idle_input => {
                let unknown = self.s.target_route() == "…";
                self.key(KeyCode::Char('t'), KeyModifiers::CONTROL);
                self.left_unknown(unknown);
            }
            Op::Esc => self.key(KeyCode::Esc, KeyModifiers::NONE),
            Op::Rewind if idle_input => {
                self.key(KeyCode::Esc, KeyModifiers::NONE);
                self.key(KeyCode::Esc, KeyModifiers::NONE);
                self.key(KeyCode::Enter, KeyModifiers::NONE);
            }
            Op::Allow => {
                self.tick(600);
                self.key(KeyCode::Char('y'), KeyModifiers::NONE);
            }
            Op::Deny => self.key(KeyCode::Char('n'), KeyModifiers::NONE),
            Op::Tick => self.tick(300),
            Op::Resolve { ok, default_claude } => self.resolve(*ok, *default_claude),
            Op::Switched => {
                if self.engine.is_some() && self.emitting + 1 < self.children.len() {
                    self.emitting += 1;
                    self.msg(Msg::Engine(EngineEvent::Switched));
                }
            }
            Op::Ready => {
                if self.emitter().is_some() && self.emitting + 1 == self.children.len() {
                    self.msg(Msg::Engine(EngineEvent::Ready(Box::default())));
                }
            }
            Op::Restart => {
                if let Some(i) = self.emitter()
                    && i + 1 == self.children.len()
                {
                    self.children[i].alive = false;
                    let route = self.children[i].route.clone();
                    let session = Some(self.children[i].session.clone());
                    self.msg(Msg::Engine(EngineEvent::Restarting {
                        attempt: 1,
                        wait: std::time::Duration::from_millis(10),
                        stderr_tail: String::new(),
                    }));
                    self.spawn(route, session);
                    self.emitting = self.children.len() - 1;
                }
            }
            Op::Dead => {
                if let Some(i) = self.emitter()
                    && i + 1 == self.children.len()
                {
                    self.children[i].alive = false;
                    self.msg(Msg::Engine(EngineEvent::Dead {
                        stderr_tail: String::new(),
                    }));
                }
            }
            Op::Init | Op::Echo | Op::Text | Op::Ask | Op::Result => self.emit(op),
            Op::Bang if idle_input => {
                self.said += 1;
                let token = format!("b{}", self.said);
                let target = self.s.target_route();
                let local = target != "…" && maybe_local(target);
                self.tainted.insert(token.clone(), local);
                self.typed(&format!("!echo {token}"));
                self.key(KeyCode::Enter, KeyModifiers::NONE);
            }
            Op::BangDone => {
                if !self.shells.is_empty() {
                    let (epoch, cmd, token) = self.shells.remove(0);
                    self.msg(Msg::ShellDone {
                        epoch,
                        cmd,
                        output: token,
                        code: Some(0),
                    });
                }
            }
            Op::AddDir if idle_input => {
                self.said += 1;
                let token = format!("d{}", self.said);
                let target = self.s.target_route();
                let local = target != "…" && maybe_local(target);
                self.tainted.insert(token.clone(), local);
                self.typed(&format!("/add-dir /tmp/{token} "));
                self.key(KeyCode::Enter, KeyModifiers::NONE);
            }
            Op::Offer(r) => {
                self.said += 1;
                let token = format!("rec{}", self.said);
                let route = ROUTES[usize::from(*r)];
                self.tainted.insert(token.clone(), maybe_local(route));
                self.msg(Msg::Offer(Box::new(Interrupted {
                    session: None,
                    route: route.to_owned(),
                    at: std::time::SystemTime::UNIX_EPOCH,
                    unsent: Unsent {
                        chats: vec![format!("old-{token}")],
                        texts: vec![token],
                        images: 0,
                    },
                })));
            }
            Op::TakeOffer if idle_input => self.key(KeyCode::Enter, KeyModifiers::NONE),
            _ => {}
        }
    }

    /// A switch before the first launch landed: what was typed until then was for the configured
    /// route, which may have been local.
    fn left_unknown(&mut self, was_unknown: bool) {
        if was_unknown && self.s.target_route() != "…" {
            self.tainted.values_mut().for_each(|local| *local = true);
        }
    }

    fn tick(&mut self, ms: u64) {
        self.now += ms;
        let now = self.now;
        self.msg(Msg::Tick(now));
    }
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), max_shrink_iters: 4000, ..ProptestConfig::default() })]

    #[test]
    fn nothing_local_ever_reaches_a_claude_child(ops in proptest::collection::vec(op(), 1..90)) {
        let mut w = World::new();
        for o in &ops {
            w.step(o);
        }
    }
}

/// Shrunk failures, replayed step by step: proptest's seeds in the regressions file stop
/// reproducing their case whenever [`op`] changes, these never do. Each line is a sequence as
/// proptest prints it; the file's `# shrinks to ops = [...]` comments are replayed too.
const REPLAYS: &[&str] = &[
    // A loop started on a local route, then Claude.
    "[Resolve { ok: true, default_claude: false }, Ready, Loop, Result, Later, Route(0), Resolve { ok: true, default_claude: true }, Switched, Ready, Later, Later]",
    // A loop typed before the first launch said which route it is on, then Claude.
    "[Loop, Route(0), Resolve { ok: true, default_claude: true }, Switched, Ready, Later, Later]",
    // Two relaunches drained in turn, the later a fresh Claude chat: the old child's echo
    // must not count for the new conversation (old_line_kept looks at all of them).
    "[Resolve { ok: true, default_claude: true }, CtrlT, Resolve { ok: true, default_claude: false }, Say, Route(2), Resolve { ok: true, default_claude: true }, Route(0), Resolve { ok: true, default_claude: false }, Say, Switched, Echo, AddDir, Rewind]",
    // A folder added on a local route, then Claude.
    "[Resolve { ok: true, default_claude: false }, AddDir, Resolve { ok: true, default_claude: false }, Route(0), Resolve { ok: true, default_claude: true }]",
    "[Resolve { ok: true, default_claude: false }, AddDir, Resolve { ok: true, default_claude: false }, Clear, Resolve { ok: true, default_claude: false }, CtrlT, Resolve { ok: true, default_claude: true }]",
];

fn parse_ops(text: &str) -> Vec<Op> {
    let inner = text.trim().trim_start_matches('[').trim_end_matches(']');
    let mut ops = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        // One op ends at the first comma outside braces and parentheses.
        let mut depth = 0;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                match c {
                    '{' | '(' => depth += 1,
                    '}' | ')' => depth -= 1,
                    _ => {}
                }
                c == ',' && depth == 0
            })
            .map_or(rest.len(), |(i, _)| i);
        let one = rest[..end].trim();
        let num = |s: &str| -> u8 {
            s.trim_start_matches("Route(")
                .trim_start_matches("Offer(")
                .trim_end_matches(')')
                .parse()
                .expect(s)
        };
        let flag = |name: &str| {
            let field = |v: &str| one.contains(&format!("{name}: {v}"));
            assert!(field("true") != field("false"), "{name} in {one:?}");
            field("true")
        };
        ops.push(match one {
            "Say" => Op::Say,
            "Loop" => Op::Loop,
            "Later" => Op::Later,
            "CtrlT" => Op::CtrlT,
            "Clear" => Op::Clear,
            "Esc" => Op::Esc,
            "Rewind" => Op::Rewind,
            "Allow" => Op::Allow,
            "Deny" => Op::Deny,
            "Tick" => Op::Tick,
            "Switched" => Op::Switched,
            "Init" => Op::Init,
            "Echo" => Op::Echo,
            "Text" => Op::Text,
            "Ask" => Op::Ask,
            "Result" => Op::Result,
            "Ready" => Op::Ready,
            "Restart" => Op::Restart,
            "Dead" => Op::Dead,
            "Bang" => Op::Bang,
            "BangDone" => Op::BangDone,
            "AddDir" => Op::AddDir,
            "TakeOffer" => Op::TakeOffer,
            o if o.starts_with("Offer(") => Op::Offer(num(o)),
            r if r.starts_with("Route(") => Op::Route(num(r)),
            r if r.starts_with("Resolve {") => Op::Resolve {
                ok: flag("ok"),
                default_claude: flag("default_claude"),
            },
            other => panic!("unknown op {other:?}"),
        });
        rest = rest[end..].trim_start_matches(',').trim();
    }
    ops
}

#[test]
fn every_recorded_failure_replays_clean() {
    let file = include_str!("privacy_model.proptest-regressions");
    let recorded = file
        .lines()
        .filter_map(|l| l.split_once("# shrinks to ops = ").map(|(_, ops)| ops));
    // Every seed line must carry its sequence, so none is skipped without notice.
    let seeds = file.lines().filter(|l| l.starts_with("cc ")).count();
    assert_eq!(
        recorded.clone().count(),
        seeds,
        "a seed without its shrunk sequence"
    );
    let mut n = 0;
    for text in REPLAYS.iter().copied().chain(recorded) {
        let mut w = World::new();
        for o in &parse_ops(text) {
            w.step(o);
        }
        n += 1;
    }
    assert_eq!(n, REPLAYS.len() + seeds);
    assert!(seeds >= 6, "the recorded seeds are gone");
}

/// The model does recover a chat, so its rule about recovered text is not checked on nothing.
#[test]
fn the_model_recovers_a_local_chat_and_a_switch_cancels_it() {
    let ok = Op::Resolve {
        ok: true,
        default_claude: true,
    };
    let mut w = World::new();
    for o in [ok.clone(), Op::Offer(1), Op::TakeOffer, ok.clone()] {
        w.step(&o);
    }
    assert_eq!(w.recovered, 1);
    assert_eq!(w.children.last().unwrap().route, "local:qwen");
    assert!(!w.children.last().unwrap().unechoed.is_empty());
    let mut w = World::new();
    for o in [ok.clone(), Op::Offer(1), Op::TakeOffer, Op::Route(0), ok] {
        w.step(&o);
    }
    assert_eq!(w.recovered, 0);
    assert_eq!(w.children.last().unwrap().route, "claude");
}

/// The model itself catches a leak: a message typed on a local route, then the route
/// switched to Claude in the same session (what the rule forbids), is reported.
#[test]
fn the_model_reports_a_leak_when_one_happens() {
    let mut w = World::new();
    w.step(&Op::Route(1));
    w.step(&Op::Resolve {
        ok: true,
        default_claude: false,
    });
    w.step(&Op::Say);
    // Hand-made leak: deliver the local message to a Claude child.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        w.engine = Some("chat-x".into());
        w.children.push(Child {
            route: "claude".into(),
            session: "s-x".into(),
            alive: true,
            unechoed: Vec::new(),
            requests: BTreeSet::new(),
            uuids: BTreeSet::new(),
            n: 0,
        });
        let i = w.children.len() - 1;
        w.deliver(i, "m1");
    }));
    assert!(
        r.is_err(),
        "the model must flag a local message reaching Claude"
    );
}
