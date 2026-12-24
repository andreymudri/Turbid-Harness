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
use turbid_core::navigate::{READ_BUDGET, Snapshot, Step, Target, cut, parse_steps};
use turbid_core::protocol::{BrowseReply, BrowseRequest};

use crate::state::lock;

/// Longer than two approvals, the page's own wait and its load together.
const REPLY_LIMIT: Duration = Duration::from_secs(200);
/// Lines of `find` from the outline.
const FOUND_LINES: usize = 20;
/// Pages remembered for differences; past it a page costs an outline again.
const MAX_SEEN: usize = 200;

const NOT_CONNECTED: &str = "no browser is connected; ask the user to open Chrome with the Turbid Navigate extension (`turbid navigate install` sets it up)";

#[derive(Default)]
pub(crate) struct Hub {
    link: Mutex<Option<Arc<Link>>>,
    /// The extension works on one request at a time, and so do batches.
    batch: tokio::sync::Mutex<()>,
    clients: Mutex<Clients>,
}

#[derive(Default)]
struct Clients {
    /// What each client last saw of each tab: differences are against this.
    seen: HashMap<(String, i64), Snapshot>,
    /// The tab each client used last.
    tab: HashMap<String, i64>,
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
}

impl Hub {
    /// Serves the native host on this connection until it closes. False when another browser
    /// is attached already.
    pub async fn attach(&self, mut lines: Lines<BufReader<ReadHalf>>, mut w: WriteHalf) {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let link = Arc::new(Link {
            tx,
            waiting: Mutex::default(),
            next: AtomicU64::new(1),
        });
        {
            let mut slot = lock(&self.link);
            if slot.is_some() {
                return;
            }
            *slot = Some(link.clone());
        }
        // Another browser numbers its tabs anew.
        *lock(&self.clients) = Clients::default();
        let _detach = Detach {
            hub: self,
            link: &link,
        };
        tracing::info!("browser attached");
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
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

    pub fn attached(&self) -> bool {
        lock(&self.link).is_some()
    }

    pub async fn browse(&self, req: BrowseRequest) -> Result<BrowseReply, String> {
        let steps = parse_steps(&req.steps)?;
        let link = lock(&self.link).clone().ok_or(NOT_CONNECTED)?;
        let _turn = self.batch.lock().await;
        let known = lock(&self.clients).tab.get(&req.client).copied();
        let mut b = Batch {
            // 0 asks for a new tab.
            tab: req.tab.or(known).filter(|t| *t != 0),
            ..Batch::default()
        };
        let mut failed = None;
        for (i, step) in steps.iter().enumerate() {
            if let Err(f) = run(&link, &mut b, step).await {
                b.show |= f.may_have_run;
                failed = Some((i, f));
                break;
            }
        }
        // What the page looks like after an action nobody heard back from.
        if failed.as_ref().is_some_and(|(_, f)| f.may_have_run)
            && let Some(tab) = b.tab
            && let Ok(a) = link.call(json!({"op": "see", "tab": tab}), false).await
        {
            b.page = a.snap;
        }
        let url = b.page.as_ref().map(|p| p.url.clone());
        let text = self.render(&req.client, known, &steps, &mut b, failed);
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
        let mut clients = lock(&self.clients);
        if let Some(tab) = b.tab {
            if known != Some(tab) {
                let _ = write!(head, "{}tab {tab}", if head.is_empty() { "" } else { "\n" });
            }
            clients.tab.insert(client.to_owned(), tab);
            if b.show
                && let Some(page) = b.page.take()
            {
                let key = (client.to_owned(), tab);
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

/// Frees the slot however `attach` ends, and fails whoever still waits.
struct Detach<'a> {
    hub: &'a Hub,
    link: &'a Link,
}

impl Drop for Detach<'_> {
    fn drop(&mut self) {
        *lock(&self.hub.link) = None;
        lock(&self.link.waiting).clear();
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
        Step::Open(url) => json!({"op": "open", "url": url}),
        Step::Tabs => json!({"op": "tabs"}),
        Step::Back => json!({"op": "back"}),
        Step::See => json!({"op": "see"}),
        Step::Press(key) => json!({"op": "press", "key": key}),
        Step::Scroll { down } => json!({"op": "scroll", "down": down}),
        Step::Wait(text) => json!({"op": "wait", "text": text}),
        Step::Find(text) => json!({"op": "find", "text": text}),
        Step::Click(_) => json!({"op": "click"}),
        Step::Fill(_, text) => json!({"op": "fill", "text": text}),
        Step::Select(_, text) => json!({"op": "select", "text": text}),
        Step::Read(_) => json!({"op": "text"}),
        Step::Shot(_) => json!({"op": "shot"}),
    };
    if !matches!(step, Step::Open(_) | Step::Tabs) {
        need_tab()?;
    }
    if !matches!(step, Step::Tabs) {
        op["tab"] = json!(tab);
    }
    let target = match step {
        Step::Click(t) | Step::Fill(t, _) | Step::Select(t, _) => Some(t),
        Step::Read(t) | Step::Shot(t) => t.as_ref(),
        _ => None,
    };
    match target {
        Some(Target::Ref(r)) => op["ref"] = json!(r),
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
            op["ref"] = json!(page.by_name(name)?);
        }
        None => {}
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
        Step::Read(_) => b.out.push(cut(&a.text.unwrap_or_default(), READ_BUDGET)),
        Step::Shot(_) => b.images.extend(a.image),
        Step::Find(text) => {
            let lines = b.page.as_ref().map(|p| p.find(text)).unwrap_or_default();
            b.out.push(found(text, &lines, a.found.as_ref()));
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
