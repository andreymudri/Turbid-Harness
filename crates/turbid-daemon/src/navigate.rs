//! Turbid Navigate's hub: runs the steps of a `browse` call through the extension and answers
//! with as little page text as will do.
//!
//! The extension reaches the daemon through its native host, which attaches with
//! `browser_attach` and then exchanges one JSON object per line. What the user must approve and
//! which tabs are in reach is decided in the extension, not here.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader, Lines};
use tokio::sync::{mpsc, oneshot};
use turbid_core::ipc::{ReadHalf, WriteHalf};
use turbid_core::navigate::{
    Area, Files, READ_BUDGET, Record, Snapshot, Step, Target, cut, help, parse_steps,
};
use turbid_core::protocol::{BrowseReply, BrowseRequest};

use crate::state::lock;

/// Longer than two approvals, the page's own wait and its load together.
const REPLY_LIMIT: Duration = Duration::from_secs(200);
/// Lines of `find` from the outline.
const FOUND_LINES: usize = 20;
/// Pages remembered for differences; past it a page costs an outline again.
const MAX_SEEN: usize = 200;
/// More than anyone has open; it bounds what a broken extension can pile up.
const MAX_BROWSERS: usize = 8;

const NOT_CONNECTED: &str = "no browser is connected; ask the user to open Chrome with the Turbid Navigate extension (`turbid navigate install` sets it up)";

#[derive(Default)]
pub(crate) struct Hub {
    links: Mutex<Vec<Attached>>,
    next: AtomicU64,
    /// The extension works on one request at a time, and so do batches.
    batch: tokio::sync::Mutex<()>,
    clients: Mutex<Clients>,
}

#[derive(Default)]
struct Clients {
    /// What each client last saw of each browser's tabs: differences are against this.
    seen: HashMap<(String, u64, i64), Snapshot>,
    /// The tab each client used last in each browser.
    tab: HashMap<(String, u64), i64>,
    /// The browser each client asked for with `use`, by [`Attached::who`].
    chosen: HashMap<String, String>,
}

/// One browser. Another connection of the same one gets a new `key`.
#[derive(Clone)]
struct Attached {
    key: u64,
    /// The extension's own, the same each time it connects.
    id: String,
    name: String,
    link: Arc<Link>,
}

impl Attached {
    /// The same for a browser each time it connects.
    fn who(&self) -> String {
        if self.id.is_empty() {
            format!("#{}", self.key)
        } else {
            self.id.clone()
        }
    }
}

/// The extension's first message.
#[derive(Deserialize)]
struct Hello {
    id: String,
    name: String,
}

struct Link {
    tx: mpsc::UnboundedSender<String>,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
    next: AtomicU64,
}

/// The extension's answer to one operation.
#[derive(Debug, Default, Deserialize)]
struct Answer {
    id: u64,
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    may_have_run: bool,
    tab: Option<i64>,
    snap: Option<Snapshot>,
    text: Option<String>,
    found: Option<Found>,
    image: Option<String>,
    tabs: Option<Vec<Tab>>,
    #[serde(default)]
    notes: Vec<String>,
    #[serde(default)]
    opened: Vec<i64>,
}

#[derive(Debug, Deserialize)]
struct Found {
    total: usize,
    hits: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Tab {
    id: i64,
    title: String,
    url: String,
}

struct Failure {
    message: String,
    may_have_run: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            may_have_run: false,
        }
    }
}

impl Link {
    async fn call(&self, op: Value, acts: bool) -> Result<Answer, Failure> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut op = op;
        op["id"] = json!(id);
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id, tx);
        if self.tx.send(op.to_string()).is_err() {
            lock(&self.waiting).remove(&id);
            return Err(NOT_CONNECTED.to_owned().into());
        }
        // From here on the operation may have reached the page.
        let lost = |what: &str| Failure {
            message: what.to_owned(),
            may_have_run: acts,
        };
        let answer = match tokio::time::timeout(REPLY_LIMIT, rx).await {
            Ok(Ok(a)) => a,
            Ok(Err(_)) => return Err(lost("the browser disconnected")),
            Err(_) => {
                lock(&self.waiting).remove(&id);
                return Err(lost("the browser did not answer in time"));
            }
        };
        if answer.ok {
            Ok(answer)
        } else {
            Err(Failure {
                message: answer.error,
                may_have_run: answer.may_have_run,
            })
        }
    }
}

/// A batch under way.
#[derive(Default)]
struct Batch {
    tab: Option<i64>,
    page: Option<Snapshot>,
    /// Something may have changed, so the page is part of the answer.
    show: bool,
    /// `see`: the whole outline, not the difference.
    whole: bool,
    out: Vec<String>,
    notes: Vec<String>,
    images: Vec<String>,
    /// Turbid's own words, so outside the page's tags.
    help: Vec<String>,
    closed: Option<i64>,
}

impl Hub {
    /// Serves the native host on this connection until it closes.
    pub async fn attach(&self, mut lines: Lines<BufReader<ReadHalf>>, mut w: WriteHalf) {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let link = Arc::new(Link {
            tx,
            waiting: Mutex::default(),
            next: AtomicU64::new(1),
        });
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut links = lock(&self.links);
            if links.len() >= MAX_BROWSERS {
                return;
            }
            let name = free_name(&links, "Chrome");
            links.push(Attached {
                key,
                id: String::new(),
                name,
                link: link.clone(),
            });
        }
        let _detach = Detach { hub: self, key };
        tracing::info!("browser attached");
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    if let Some(hello) = hello(&line) {
                        self.greet(key, hello);
                        continue;
                    }
                    match serde_json::from_str::<Answer>(&line) {
                        Ok(a) => {
                            if let Some(tx) = lock(&link.waiting).remove(&a.id) {
                                let _ = tx.send(a);
                            }
                        }
                        // The error alone: the line holds page text.
                        Err(e) => {
                            tracing::warn!(kind = ?e.classify(), "unreadable answer from the browser extension");
                            let id = serde_json::from_str::<Value>(&line).ok().and_then(|v| v["id"].as_u64());
                            if let Some(tx) = id.and_then(|id| lock(&link.waiting).remove(&id)) {
                                let _ = tx.send(Answer {
                                    error: "the extension's answer does not match this turbid; run `turbid navigate install` and reload the extension".to_owned(),
                                    may_have_run: true,
                                    ..Answer::default()
                                });
                            }
                        }
                    }
                }
                Some(mut op) = rx.recv() => {
                    op.push('\n');
                    if w.write_all(op.as_bytes()).await.is_err() || w.flush().await.is_err() {
                        break;
                    }
                }
            }
        }
        tracing::info!("browser detached");
    }

    pub fn full(&self) -> bool {
        lock(&self.links).len() >= MAX_BROWSERS
    }

    fn greet(&self, key: u64, hello: Hello) {
        let mut links = lock(&self.links);
        // The same browser again, before its old connection is seen to be closed.
        links.retain(|a| a.key == key || hello.id.is_empty() || a.id != hello.id);
        let Some(i) = links.iter().position(|a| a.key == key) else {
            return;
        };
        let mut me = links.remove(i);
        let name: String = hello.name.trim().chars().take(40).collect();
        me.name = free_name(&links, if name.is_empty() { "Chrome" } else { &name });
        me.id = hello.id;
        links.insert(i, me);
    }

    /// The browser `client` works in: the one it chose, or the only one.
    fn browser(&self, client: &str) -> Result<Attached, String> {
        let chosen = lock(&self.clients).chosen.get(client).cloned();
        let links = lock(&self.links);
        if let Some(who) = chosen {
            return links
                .iter()
                .find(|a| a.who() == who)
                .cloned()
                .ok_or_else(|| {
                    "the browser chosen with `use` has disconnected; see browsers".to_owned()
                });
        }
        match links.as_slice() {
            [] => Err(NOT_CONNECTED.to_owned()),
            [one] => Ok(one.clone()),
            many => Err(format!(
                "{} browsers are connected; ask the user which one, then start with use 'name':\n{}",
                many.len(),
                names(many)
            )),
        }
    }

    fn choose(&self, client: &str, name: &str) -> Result<Attached, String> {
        let links = lock(&self.links).clone();
        let found = links
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "no browser is called \"{name}\"; connected:\n{}",
                    names(&links)
                )
            })?;
        lock(&self.clients)
            .chosen
            .insert(client.to_owned(), found.who());
        Ok(found)
    }

    fn known(&self, client: &str, key: u64) -> Option<i64> {
        lock(&self.clients)
            .tab
            .get(&(client.to_owned(), key))
            .copied()
    }

    pub async fn browse(&self, req: BrowseRequest) -> Result<BrowseReply, String> {
        let steps = parse_steps(&req.steps)?;
        // Asked before a browser is connected as much as after.
        let topics: Option<Vec<String>> = steps
            .iter()
            .map(|s| match s {
                Step::Help(t) => Some(help(t.as_deref())),
                _ => None,
            })
            .collect();
        if let Some(topics) = topics {
            return Ok(BrowseReply {
                text: topics.join("\n"),
                url: None,
                images: Vec::new(),
            });
        }
        let _turn = self.batch.lock().await;
        // Asking for the list, or choosing, is how one gets out of having no single browser.
        let mut at = match self.browser(&req.client) {
            Ok(a) => a,
            Err(e) => match steps.first() {
                Some(Step::Browsers | Step::Use(_)) => {
                    let links = lock(&self.links);
                    links.first().cloned().ok_or(NOT_CONNECTED)?
                }
                _ => return Err(e),
            },
        };
        let mut known = self.known(&req.client, at.key);
        let mut b = Batch {
            // 0 asks for a new tab.
            tab: req.tab.or(known).filter(|t| *t != 0),
            ..Batch::default()
        };
        let mut failed = None;
        for (i, step) in steps.iter().enumerate() {
            let done = match step {
                Step::Browsers => {
                    b.help.push(names(&lock(&self.links)));
                    Ok(())
                }
                Step::Use(name) => self
                    .choose(&req.client, name)
                    .map_err(Failure::from)
                    .map(|a| {
                        known = self.known(&req.client, a.key);
                        b.tab = known;
                        b.page = None;
                        b.show = false;
                        at = a;
                    }),
                _ => match self.browser(&req.client) {
                    Ok(_) => run(&at.link, &mut b, step).await,
                    Err(e) => Err(e.into()),
                },
            };
            if let Err(f) = done {
                b.show |= f.may_have_run;
                failed = Some((i, f));
                break;
            }
        }
        // What the page looks like after an action nobody heard back from.
        if failed.as_ref().is_some_and(|(_, f)| f.may_have_run)
            && let Some(tab) = b.tab
            && let Ok(a) = at.link.call(json!({"op": "see", "tab": tab}), false).await
        {
            b.page = a.snap;
        }
        let url = b.page.as_ref().map(|p| p.url.clone());
        let text = self.render(&req.client, at.key, known, &steps, &mut b, failed);
        let kinds: Vec<&str> = steps.iter().map(Step::kind).collect();
        tracing::info!(
            steps = kinds.join(","),
            chars = text.chars().count(),
            images = b.images.len(),
            "browse"
        );
        Ok(BrowseReply {
            text,
            url,
            images: b.images,
        })
    }

    fn render(
        &self,
        client: &str,
        browser: u64,
        known: Option<i64>,
        steps: &[Step],
        b: &mut Batch,
        failed: Option<(usize, Failure)>,
    ) -> String {
        let mut head = String::new();
        if let Some((i, f)) = &failed {
            let _ = write!(
                head,
                "step {} ({}) failed: {}",
                i + 1,
                steps[*i].kind(),
                f.message
            );
            if f.may_have_run {
                head.push_str("\nit may have run: check before doing it again");
            }
            if *i > 0 {
                let _ = write!(head, "\nsteps before it ran: {i}");
            }
            if i + 1 < steps.len() {
                let _ = write!(
                    head,
                    "\nsteps after it did not run: {}",
                    steps.len() - i - 1
                );
            }
        }
        for h in &b.help {
            let _ = write!(head, "{}{h}", if head.is_empty() { "" } else { "\n" });
        }
        let mut clients = lock(&self.clients);
        if let Some(tab) = b.tab {
            if known != Some(tab) {
                let _ = write!(head, "{}tab {tab}", if head.is_empty() { "" } else { "\n" });
            }
            clients.tab.insert((client.to_owned(), browser), tab);
            if b.show
                && let Some(page) = b.page.take()
            {
                let key = (client.to_owned(), browser, tab);
                let text = match clients.seen.get(&key) {
                    Some(old) if !b.whole => page.since(old),
                    _ => page.outline(),
                };
                b.out.push(text);
                if clients.seen.len() >= MAX_SEEN && !clients.seen.contains_key(&key) {
                    clients.seen.clear();
                }
                clients.seen.insert(key, page);
            }
        } else if let Some(tab) = b.closed {
            clients.tab.remove(&(client.to_owned(), browser));
            clients.seen.remove(&(client.to_owned(), browser, tab));
            let _ = write!(
                head,
                "{}closed tab {tab}",
                if head.is_empty() { "" } else { "\n" }
            );
        }
        let mut body = std::mem::take(&mut b.notes);
        body.append(&mut b.out);
        if body.is_empty() {
            return if head.is_empty() {
                "done".to_owned()
            } else {
                head
            };
        }
        // Everything between the tags was written by the page.
        let body = body.join("\n").replace("</page", "<\\/page");
        let sep = if head.is_empty() { "" } else { "\n" };
        format!("{head}{sep}<page>\n{body}\n</page>")
    }
}

/// `name`, or with a number when another browser has it.
fn free_name(links: &[Attached], name: &str) -> String {
    let taken = |n: &str| links.iter().any(|a| a.name.eq_ignore_ascii_case(n));
    if !taken(name) {
        return name.to_owned();
    }
    (2..=MAX_BROWSERS + 1)
        .map(|i| format!("{name} {i}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| name.to_owned())
}

fn names(links: &[Attached]) -> String {
    let lines: Vec<String> = links
        .iter()
        .map(|a| format!("browser \"{}\"", a.name))
        .collect();
    lines.join("\n")
}

fn hello(line: &str) -> Option<Hello> {
    #[derive(Deserialize)]
    struct First {
        hello: Hello,
    }
    // Answers can be large; only a greeting starts this way.
    line.starts_with("{\"hello\"")
        .then(|| serde_json::from_str::<First>(line).ok())
        .flatten()
        .map(|f| f.hello)
}

/// Frees the browser's place however `attach` ends, and fails whoever still waits.
struct Detach<'a> {
    hub: &'a Hub,
    key: u64,
}

impl Drop for Detach<'_> {
    fn drop(&mut self) {
        let gone = {
            let mut links = lock(&self.hub.links);
            let i = links.iter().position(|a| a.key == self.key);
            i.map(|i| links.remove(i))
        };
        if let Some(a) = gone {
            lock(&a.link.waiting).clear();
        }
        // Another connection numbers its tabs anew.
        let mut clients = lock(&self.hub.clients);
        clients.seen.retain(|(_, key, _), _| *key != self.key);
        clients.tab.retain(|(_, key), _| *key != self.key);
    }
}

async fn run(link: &Link, b: &mut Batch, step: &Step) -> Result<(), Failure> {
    let tab = b.tab;
    let need_tab = || {
        tab.ok_or_else(|| {
            Failure::from(
                "no tab yet; start with `open <url>` or pass a tab from `tabs`".to_owned(),
            )
        })
    };
    let mut op = match step {
        Step::Help(t) => {
            b.help.push(help(t.as_deref()));
            return Ok(());
        }
        Step::Open(url) => json!({"op": "open", "url": url}),
        Step::Tabs => json!({"op": "tabs"}),
        Step::Back => json!({"op": "back"}),
        Step::Forward => json!({"op": "forward"}),
        Step::See => json!({"op": "see"}),
        Step::Press(key, times) => json!({"op": "press", "key": key, "times": times}),
        Step::Type(text) => json!({"op": "type", "text": text}),
        Step::Scroll { to, times } => json!({"op": "scroll", "to": to, "times": times}),
        Step::ScrollTo(_) => json!({"op": "scroll", "to": "ref"}),
        Step::Wait(text) => json!({"op": "wait", "text": text}),
        Step::Pause(s) => json!({"op": "pause", "seconds": s}),
        Step::Find(text) => json!({"op": "find", "text": text}),
        Step::Click(_, c) => {
            json!({"op": "click", "right": c.right, "count": c.count.max(1), "with": c.with})
        }
        Step::Hover(_) => json!({"op": "hover"}),
        Step::Drag(..) => json!({"op": "drag"}),
        Step::Fill(_, text) => json!({"op": "fill", "text": text}),
        Step::Select(_, text) => json!({"op": "select", "text": text}),
        Step::Read(_) => json!({"op": "text"}),
        Step::Shot(Some(Area::Region(r))) => json!({"op": "shot", "region": r}),
        Step::Shot(_) => json!({"op": "shot"}),
        Step::Close => json!({"op": "close"}),
        Step::Window(w, h) => json!({"op": "window", "width": w, "height": h}),
        Step::Upload { files, drop, .. } => match files {
            Files::Paths(p) => json!({"op": "upload", "files": p, "drop": drop}),
            Files::LastShot => json!({"op": "upload", "shot": true, "drop": drop}),
        },
        Step::Download(_) => json!({"op": "download"}),
        Step::Console { text, errors } => {
            json!({"op": "console", "text": text, "errors": errors})
        }
        Step::Network(text) => json!({"op": "network", "text": text}),
        Step::Response(n) => json!({"op": "response", "n": n}),
        Step::Js(code) => json!({"op": "js", "code": code}),
        Step::Phone(size) => json!({"op": "phone", "size": size}),
        Step::Record(Record::Start) => json!({"op": "record", "on": true}),
        Step::Record(Record::Stop) => json!({"op": "record", "on": false}),
        // The hub's own.
        Step::Browsers | Step::Use(_) => return Ok(()),
        Step::SaveShot(_) | Step::Pdf(_) | Step::Record(Record::Save(_)) => {
            return Err(format!("`{}` is not available yet", step.kind()).into());
        }
    };
    if !matches!(step, Step::Open(_) | Step::Tabs) {
        need_tab()?;
    }
    if !matches!(step, Step::Tabs) {
        op["tab"] = json!(tab);
    }
    let targets: [(&str, Option<&Target>); 2] = match step {
        Step::Drag(from, to) => [("ref", Some(from)), ("onto", Some(to))],
        Step::Click(t, _)
        | Step::Hover(t)
        | Step::Fill(t, _)
        | Step::Select(t, _)
        | Step::ScrollTo(t)
        | Step::Upload { to: t, .. }
        | Step::Download(t)
        | Step::Shot(Some(Area::Of(t))) => [("ref", Some(t)), ("", None)],
        Step::Read(t) => [("ref", t.as_ref()), ("", None)],
        _ => [("", None); 2],
    };
    for (field, target) in targets {
        match target {
            Some(Target::Ref(r)) => op[field] = json!(r),
            // The extension finds the element there.
            Some(Target::Point(x, y)) => op[field] = json!({"x": x, "y": y}),
            Some(Target::Name(name)) => {
                if b.page.is_none() {
                    b.page = link
                        .call(json!({"op": "see", "tab": tab}), false)
                        .await?
                        .snap;
                }
                let page = b
                    .page
                    .as_ref()
                    .ok_or_else(|| "the page could not be read".to_owned())?;
                op[field] = json!(page.by_name(name)?);
            }
            None => {}
        }
    }

    let a = link.call(op, step.acts()).await?;
    if a.tab.is_some() {
        b.tab = a.tab;
    }
    b.notes.extend(a.notes);
    b.notes
        .extend(a.opened.iter().map(|t| format!("opened tab {t}")));
    if let Some(snap) = a.snap {
        b.page = Some(snap);
    }
    match step {
        Step::Tabs => {
            let tabs = a.tabs.unwrap_or_default();
            b.out.push(if tabs.is_empty() {
                "no tabs in reach".to_owned()
            } else {
                tabs.iter()
                    .map(|t| format!("tab {} {} \"{}\"", t.id, t.url, t.title))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Step::Close => {
            b.tab = None;
            b.page = None;
            b.closed = tab;
        }
        Step::Console { .. } | Step::Network(_) | Step::Response(_) | Step::Js(_) => {
            b.out.push(cut(&a.text.unwrap_or_default(), READ_BUDGET));
        }
        Step::Read(_) => b.out.push(cut(&a.text.unwrap_or_default(), READ_BUDGET)),
        Step::Shot(_) => b.images.extend(a.image),
        Step::Find(text) => {
            let lines = b.page.as_ref().map(|p| p.find(text)).unwrap_or_default();
            let none = lines.is_empty() && a.found.as_ref().is_none_or(|f| f.hits.is_empty());
            let alike = b.page.as_ref().filter(|_| none).map(|p| p.alike(text));
            b.out.push(match alike {
                Some(alike) if !alike.is_empty() => format!(
                    "\"{text}\" is not on the page; closest controls:\n{}",
                    alike.join("\n")
                ),
                _ => found(text, &lines, a.found.as_ref()),
            });
        }
        Step::See => {
            b.show = true;
            b.whole = true;
        }
        _ => b.show = true,
    }
    Ok(())
}

fn found(query: &str, lines: &[String], text: Option<&Found>) -> String {
    let mut out: Vec<String> = lines.iter().take(FOUND_LINES).cloned().collect();
    if lines.len() > FOUND_LINES {
        out.push(format!("… {} more controls", lines.len() - FOUND_LINES));
    }
    if let Some(f) = text {
        out.extend(f.hits.iter().map(|h| format!("…{h}…")));
        if f.total > f.hits.len() && !f.hits.is_empty() {
            out.push(format!("({} matches in the text)", f.total));
        }
    }
    if out.is_empty() {
        out.push(format!("\"{query}\" is not on the page"));
    }
    out.join("\n")
}
