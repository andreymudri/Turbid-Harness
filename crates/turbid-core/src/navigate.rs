//! Turbid Navigate: the steps of the `browse` tool, and the page text it answers with.
//!
//! What keeps it cheap is here: an outline instead of a page tree, only the difference after
//! an action, and a character budget on both. A cut answer always says what it left out.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

/// Characters of an outline, of a difference and of a `read`.
pub const OUTLINE_BUDGET: usize = 4000;
pub const DIFF_BUDGET: usize = 2000;
pub const READ_BUDGET: usize = 6000;
/// Bytes of all steps together: with JSON escapes they still fit Chrome's 1 MB per message.
const MAX_BYTES: usize = 100_000;
/// Controls offered when `find` has no exact match.
const ALIKE_LINES: usize = 8;
/// The most steps one `browse` call may hold.
pub const MAX_STEPS: usize = 30;

/// Seconds one `wait` may take, and how often one `press` or `scroll` may repeat.
const MAX_PAUSE: u32 = 10;
const MAX_TIMES: u32 = 100;

const USAGE: &str = "open <url> | back | click <target> | fill <target> '<text>' | select <target> '<option>' | press <key> | scroll up|down | wait '<text>' | see | find '<text>' | read [target] | shot [target] | tabs; a target is a ref like e5 or a quoted visible name; `help` lists the rest";

/// What `help <topic>` answers. The tool's description names the topics only: every session
/// pays for that text, and few need these.
const HELP: [(&str, &str); 5] = [
    (
        "mouse",
        "hover T | rightclick T | doubleclick T | tripleclick T | click T with ctrl+shift | drag T to T\n\
         scroll up|down|left|right [times] | scroll to T | type 'text' (at the focus, keeps what is there) | press <key> x3\n\
         T may also be a point in the last shot's pixels: @120,340. For canvases and maps; prefer refs.\n\
         forward | wait 3 (seconds) | shot 10,20,300,200 (x,y,width,height of the last shot, enlarged)\n\
         close (this tab) | window 900x700 | browsers | use 'browser name'",
    ),
    (
        "files",
        "upload T 'path' ['path'...] (T is the file field; do not click it) | upload T shot (the last shot) | drop T 'path' (onto a drop area)\n\
         save shot ['name'] | pdf ['name'] | download T (a link)\n\
         Uploads come from the project or the temp folder, and the user is asked each time. Saved files' paths are in the answer.",
    ),
    (
        "dev",
        "console ['text'] [errors] | network ['text'] ('a|b' for either) | response <n> (the body of request n of the network list) | js <code>\n\
         Console and network are recorded from the first time you use them on a tab: use them, then reload or act.\n\
         js runs in the page, `await` works, and the last expression is the answer. The user allows js and response per site.",
    ),
    (
        "record",
        "record start | record stop | record save ['name']\n\
         A frame before each click and after each action, the last 50 of this tab, saved as a GIF with the clicks marked.",
    ),
    (
        "device",
        "phone (390x844, touch, a phone's user agent) | phone 360x740 | phone off\n\
         Reload after switching: many sites choose their layout when they load.",
    ),
];

/// The answer to `help`, or to `help <topic>`.
pub fn help(topic: Option<&str>) -> String {
    let all = || {
        HELP.iter()
            .map(|(n, t)| format!("[{n}]\n{t}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    topic
        .and_then(|t| HELP.iter().find(|(n, _)| *n == t))
        .map_or_else(all, |(_, t)| (*t).to_owned())
}

/// The element a step acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ref(u32),
    /// A visible name, which must match exactly one control.
    Name(String),
    /// A point in the pixels of the tab's last `shot`.
    Point(u32, u32),
}

/// How a click differs from a plain one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Click {
    pub right: bool,
    /// 0 stands for 1.
    pub count: u8,
    /// Keys held meanwhile, such as `ctrl+shift`.
    pub with: String,
}

/// What a `shot` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Area {
    Of(Target),
    /// x, y, width and height, in the last `shot`'s pixels.
    Region([u32; 4]),
}

/// What an `upload` or a `drop` sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Files {
    Paths(Vec<String>),
    LastShot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Start,
    Stop,
    Save(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Open(String),
    Back,
    Forward,
    Click(Target, Click),
    Hover(Target),
    Drag(Target, Target),
    Fill(Target, String),
    Type(String),
    Select(Target, String),
    Press(String, u32),
    Scroll {
        to: &'static str,
        times: u32,
    },
    ScrollTo(Target),
    Wait(String),
    Pause(u32),
    See,
    Find(String),
    Read(Option<Target>),
    Shot(Option<Area>),
    Tabs,
    Close,
    Window(u32, u32),
    Browsers,
    Use(String),
    Upload {
        to: Target,
        files: Files,
        /// Dropped onto the target instead of set on a file field.
        drop: bool,
    },
    SaveShot(Option<String>),
    Pdf(Option<String>),
    Download(Target),
    Console {
        text: Option<String>,
        errors: bool,
    },
    Network(Option<String>),
    Response(u32),
    Js(String),
    Record(Record),
    /// `None` goes back to the browser's own size.
    Phone(Option<(u32, u32)>),
    Help(Option<String>),
}

impl Step {
    /// The step's kind: what traces record, since the rest may be private.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Open(_) => "open",
            Self::Back => "back",
            Self::Forward => "forward",
            Self::Click(_, c) => match (c.right, c.count) {
                (true, _) => "rightclick",
                (_, 2) => "doubleclick",
                (_, 3) => "tripleclick",
                _ => "click",
            },
            Self::Hover(_) => "hover",
            Self::Drag(..) => "drag",
            Self::Fill(..) => "fill",
            Self::Type(_) => "type",
            Self::Select(..) => "select",
            Self::Press(..) => "press",
            Self::Scroll { .. } | Self::ScrollTo(_) => "scroll",
            Self::Wait(_) | Self::Pause(_) => "wait",
            Self::See => "see",
            Self::Find(_) => "find",
            Self::Read(_) => "read",
            Self::Shot(_) => "shot",
            Self::Tabs => "tabs",
            Self::Close => "close",
            Self::Window(..) => "window",
            Self::Browsers => "browsers",
            Self::Use(_) => "use",
            Self::Upload { drop: false, .. } => "upload",
            Self::Upload { drop: true, .. } => "drop",
            Self::SaveShot(_) => "save",
            Self::Pdf(_) => "pdf",
            Self::Download(_) => "download",
            Self::Console { .. } => "console",
            Self::Network(_) => "network",
            Self::Response(_) => "response",
            Self::Js(_) => "js",
            Self::Record(_) => "record",
            Self::Phone(_) => "phone",
            Self::Help(_) => "help",
        }
    }

    /// Whether running it twice could do something twice.
    pub fn acts(&self) -> bool {
        matches!(
            self,
            Self::Open(_)
                | Self::Back
                | Self::Forward
                | Self::Click(..)
                | Self::Hover(_)
                | Self::Drag(..)
                | Self::Fill(..)
                | Self::Type(_)
                | Self::Select(..)
                | Self::Press(..)
                | Self::Close
                | Self::Upload { .. }
                | Self::Download(_)
                | Self::Js(_)
        )
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let (verb, rest) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(v, r)| (v, r.trim()));
        let bare = |step: Self| {
            if rest.is_empty() {
                Ok(step)
            } else {
                Err(format!("`{verb}` takes nothing after it"))
            }
        };
        match verb {
            "open" => web_url(rest).map(Self::Open),
            "back" => bare(Self::Back),
            "forward" => bare(Self::Forward),
            "see" => bare(Self::See),
            "tabs" => bare(Self::Tabs),
            "close" => bare(Self::Close),
            "browsers" => bare(Self::Browsers),
            "use" => some_text(verb, rest).map(Self::Use),
            "click" | "rightclick" | "doubleclick" | "tripleclick" => {
                let (t, rest) = target(rest)?;
                let with = match rest.split_once(char::is_whitespace) {
                    _ if rest.is_empty() => String::new(),
                    Some(("with", keys)) => modifiers(keys)?,
                    _ => return Err(format!("unexpected `{rest}` after the target")),
                };
                let count = match verb {
                    "doubleclick" => 2,
                    "tripleclick" => 3,
                    _ => 0,
                };
                let right = verb == "rightclick";
                Ok(Self::Click(t, Click { right, count, with }))
            }
            "hover" => only_target(rest).map(Self::Hover),
            "drag" => {
                let (from, rest) = target(rest)?;
                let to = rest
                    .strip_prefix("to ")
                    .ok_or("`drag` takes two targets: drag e1 to e2")?;
                Ok(Self::Drag(from, only_target(to.trim())?))
            }
            "fill" => target_and_text(rest).map(|(t, s)| Self::Fill(t, s)),
            "type" => match quote_of(rest).and_then(|q| rest.strip_prefix(q)?.strip_suffix(q)) {
                Some("") | None => Err("`type` needs a quoted text".to_owned()),
                Some(t) => Ok(Self::Type(t.to_owned())),
            },
            "select" => target_and_text(rest).map(|(t, s)| Self::Select(t, s)),
            "press" => {
                let (key, times) = match rest.rsplit_once(char::is_whitespace) {
                    Some((k, n)) => {
                        let n = n.strip_prefix('x').and_then(|n| n.parse().ok());
                        (
                            k.trim(),
                            n.ok_or("`press` takes one key, and x3 to repeat it")?,
                        )
                    }
                    None => (rest, 1),
                };
                if key.is_empty() {
                    return Err("`press` needs a key, such as Enter".to_owned());
                }
                Ok(Self::Press(unquote(key).to_owned(), some_times(times)?))
            }
            "scroll" => {
                if let Some(t) = rest.strip_prefix("to ") {
                    return only_target(t.trim()).map(Self::ScrollTo);
                }
                let (way, n) = rest.split_once(char::is_whitespace).unwrap_or((rest, "1"));
                let to = match way {
                    "down" | "" => "down",
                    "up" => "up",
                    "left" => "left",
                    "right" => "right",
                    _ => return Err("`scroll` takes up, down, left, right or `to T`".to_owned()),
                };
                let times = n
                    .trim()
                    .parse()
                    .map_err(|_| "`scroll` takes a number of times")?;
                let times = some_times(times)?;
                Ok(Self::Scroll { to, times })
            }
            "wait" => match rest.parse::<u32>() {
                Ok(n) if (1..=MAX_PAUSE).contains(&n) => Ok(Self::Pause(n)),
                Ok(_) => Err(format!(
                    "`wait` takes 1 to {MAX_PAUSE} seconds, or a quoted text"
                )),
                Err(_) => some_text(verb, rest).map(Self::Wait),
            },
            "find" => some_text(verb, rest).map(Self::Find),
            "read" if rest.is_empty() => Ok(Self::Read(None)),
            "read" => only_target(rest).map(|t| Self::Read(Some(t))),
            "shot" if rest.is_empty() => Ok(Self::Shot(None)),
            "shot" => region(rest)
                .map(Area::Region)
                .map_or_else(|| only_target(rest).map(Area::Of), Ok)
                .map(|a| Self::Shot(Some(a))),
            "window" => size(rest)
                .map(|(w, h)| Self::Window(w, h))
                .ok_or_else(|| "`window` takes a size such as 900x700".to_owned()),
            "upload" | "drop" => {
                let (to, rest) = target(rest)?;
                let files = if rest == "shot" {
                    Files::LastShot
                } else {
                    Files::Paths(paths(rest)?)
                };
                let drop = verb == "drop";
                Ok(Self::Upload { to, files, drop })
            }
            "save" => match rest.strip_prefix("shot") {
                Some(name) => file_name(name.trim()).map(Self::SaveShot),
                None => Err("`save` takes shot and an optional name".to_owned()),
            },
            "pdf" => file_name(rest).map(Self::Pdf),
            "download" => only_target(rest).map(Self::Download),
            "console" => {
                let (text, errors) = match rest.strip_suffix("errors") {
                    Some(t) if t.is_empty() || t.ends_with(char::is_whitespace) => (t.trim(), true),
                    _ => (rest, false),
                };
                let text = some_text(verb, text).ok();
                Ok(Self::Console { text, errors })
            }
            "network" => Ok(Self::Network(some_text(verb, rest).ok())),
            "response" => rest
                .parse()
                .map(Self::Response)
                .map_err(|_| "`response` takes a number from the network list".to_owned()),
            "js" if !rest.is_empty() => Ok(Self::Js(rest.to_owned())),
            "js" => Err("`js` needs code".to_owned()),
            "record" => match rest.split_once(char::is_whitespace).unwrap_or((rest, "")) {
                ("start", "") => Ok(Self::Record(Record::Start)),
                ("stop", "") => Ok(Self::Record(Record::Stop)),
                ("save", name) => file_name(name.trim()).map(|n| Self::Record(Record::Save(n))),
                _ => Err("`record` takes start, stop or save ['name']".to_owned()),
            },
            "phone" => match rest {
                "" => Ok(Self::Phone(Some((390, 844)))),
                "off" => Ok(Self::Phone(None)),
                _ => size(rest)
                    .map(|s| Self::Phone(Some(s)))
                    .ok_or_else(|| "`phone` takes a size such as 390x844, or off".to_owned()),
            },
            "help" => match unquote(rest) {
                "" => Ok(Self::Help(None)),
                t if HELP.iter().any(|(n, _)| *n == t) => Ok(Self::Help(Some(t.to_owned()))),
                _ => {
                    let names: Vec<&str> = HELP.iter().map(|(n, _)| *n).collect();
                    Err(format!("`help` takes one of {}", names.join(", ")))
                }
            },
            _ => Err(format!("unknown step `{verb}`; use {USAGE}")),
        }
    }
}

fn some_times(n: u32) -> Result<u32, String> {
    if (1..=MAX_TIMES).contains(&n) {
        Ok(n)
    } else {
        Err(format!("repeat 1 to {MAX_TIMES} times"))
    }
}

/// `900x700`, within what a window can be.
fn size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    let ok = |n: &str| n.parse().ok().filter(|n| (100..=8000).contains(n));
    Some((ok(w)?, ok(h)?))
}

/// `10,20,300,200`.
fn region(s: &str) -> Option<[u32; 4]> {
    let n: Vec<u32> = s
        .split(',')
        .map(|n| n.trim().parse().ok())
        .collect::<Option<_>>()?;
    let area: [u32; 4] = n.try_into().ok()?;
    (area[2] > 0 && area[3] > 0).then_some(area)
}

/// `ctrl+shift`, in the names the extension knows.
fn modifiers(s: &str) -> Result<String, String> {
    let names = s
        .split('+')
        .map(|m| match m.trim().to_lowercase().as_str() {
            "ctrl" | "control" => Ok("Ctrl"),
            "shift" => Ok("Shift"),
            "alt" => Ok("Alt"),
            "meta" | "cmd" => Ok("Meta"),
            _ => Err("hold ctrl, shift, alt or meta, such as `with ctrl+shift`".to_owned()),
        });
    Ok(names.collect::<Result<Vec<_>, _>>()?.join("+"))
}

/// An optional name for a file made here: a name, never a path.
fn file_name(s: &str) -> Result<Option<String>, String> {
    let name = unquote(s).trim();
    if name.is_empty() {
        return Ok(None);
    }
    let fine = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.');
    if name.chars().count() > 80 || name.starts_with('.') || !name.chars().all(fine) {
        return Err("a file's name takes letters, digits, spaces, `-`, `_` and `.`".to_owned());
    }
    Ok(Some(name.to_owned()))
}

/// One or more quoted paths.
fn paths(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let (Target::Name(p), after) = target(rest)? else {
            return Err("the files must be quoted paths".to_owned());
        };
        out.push(p);
        rest = after;
    }
    if out.is_empty() {
        return Err("name the files to send, as quoted paths".to_owned());
    }
    Ok(out)
}

/// Every step, or an error naming the bad one: nothing runs when one does not parse.
pub fn parse_steps(steps: &[String]) -> Result<Vec<Step>, String> {
    if steps.is_empty() {
        return Err(format!("steps is empty; use {USAGE}"));
    }
    if steps.len() > MAX_STEPS {
        return Err(format!("at most {MAX_STEPS} steps per call"));
    }
    if steps.iter().map(String::len).sum::<usize>() > MAX_BYTES {
        return Err(format!("the steps are over {MAX_BYTES} bytes; split them"));
    }
    steps
        .iter()
        .enumerate()
        .map(|(i, s)| Step::parse(s).map_err(|e| format!("step {}: {e}; nothing ran", i + 1)))
        .collect()
}

fn quote_of(s: &str) -> Option<char> {
    s.chars().next().filter(|c| matches!(c, '\'' | '"'))
}

fn unquote(s: &str) -> &str {
    quote_of(s)
        .and_then(|q| s.strip_prefix(q)?.strip_suffix(q))
        .unwrap_or(s)
}

fn some_text(verb: &str, rest: &str) -> Result<String, String> {
    let text = unquote(rest).trim();
    if text.is_empty() {
        return Err(format!("`{verb}` needs a text"));
    }
    Ok(text.to_owned())
}

/// A target and what follows it. A quote closes only before a space or the end, so
/// `'Don't save'` is one name.
fn target(s: &str) -> Result<(Target, &str), String> {
    let Some(q) = quote_of(s) else {
        let (word, rest) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
        let id = word.strip_prefix('e').and_then(|n| n.parse().ok());
        let point = || {
            let (x, y) = word.strip_prefix('@')?.split_once(',')?;
            Some(Target::Point(x.parse().ok()?, y.parse().ok()?))
        };
        let found = id.map(Target::Ref).or_else(point);
        return found.map(|t| (t, rest.trim())).ok_or_else(|| {
            format!("`{word}` is not a target; use a ref like e5 or a quoted name")
        });
    };
    let body = &s[1..];
    let end = body
        .match_indices(q)
        .find(|(i, _)| body[i + 1..].chars().next().is_none_or(char::is_whitespace))
        .map(|(i, _)| i)
        .ok_or("a quoted name is not closed")?;
    let name = body[..end].trim();
    if name.is_empty() {
        return Err("the target's name is empty".to_owned());
    }
    Ok((Target::Name(name.to_owned()), body[end + 1..].trim()))
}

fn only_target(s: &str) -> Result<Target, String> {
    match target(s)? {
        (t, "") => Ok(t),
        (_, extra) => Err(format!("unexpected `{extra}` after the target")),
    }
}

fn target_and_text(s: &str) -> Result<(Target, String), String> {
    let (t, rest) = target(s)?;
    let quoted = quote_of(rest).and_then(|q| rest.strip_prefix(q)?.strip_suffix(q));
    quoted
        .map(|text| (t, text.to_owned()))
        .ok_or_else(|| "the text after the target must be quoted".to_owned())
}

/// `s` as an http(s) URL; https is assumed, or http for this machine.
fn web_url(s: &str) -> Result<String, String> {
    let s = unquote(s).trim();
    if s.is_empty() || s.contains(char::is_whitespace) {
        return Err("`open` needs one URL".to_owned());
    }
    if let Some((scheme, _)) = s.split_once("://") {
        return if matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
            Ok(s.to_owned())
        } else {
            Err("only http and https pages can be opened".to_owned())
        };
    }
    let host = s.split(['/', '?', '#']).next().unwrap_or(s);
    let (name, port) = host
        .split_once(':')
        .map_or((host, None), |(n, p)| (n, Some(p)));
    if name.is_empty() || port.is_some_and(|p| p.parse::<u16>().is_err()) {
        return Err("only http and https pages can be opened".to_owned());
    }
    let local = name == "localhost" || name == "127.0.0.1";
    Ok(format!("{}://{s}", if local { "http" } else { "https" }))
}

/// One line of a page, as the extension's `snapshot.js` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// Ref number.
    pub r: u32,
    /// Role: `button`, `link`, `textbox`, `heading`, `alert`…
    pub k: String,
    #[serde(default)]
    pub n: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub s: Vec<String>,
    /// Page region: `dialog`, `main`, `aside`, `nav` or `footer`.
    pub z: String,
}

impl Node {
    fn is_control(&self) -> bool {
        !matches!(self.k.as_str(), "heading" | "alert" | "frame")
    }

    /// The line without its ref: what tells whether a re-rendered element is the same one.
    fn content(&self) -> String {
        let mut out = if self.k == "heading" {
            format!("# {}", self.n)
        } else {
            format!("{} \"{}\"", self.k, self.n)
        };
        if let Some(v) = &self.v {
            let _ = write!(out, " = \"{v}\"");
        }
        if !self.s.is_empty() {
            let _ = write!(out, " [{}]", self.s.join(" "));
        }
        out
    }

    fn line(&self) -> String {
        format!("e{} {}", self.r, self.content())
    }

    /// Dialogs and alerts first: they are what an action most often brings up.
    fn rank(&self) -> u8 {
        match (self.k.as_str(), self.z.as_str()) {
            ("alert", _) => 0,
            (_, "dialog") => 1,
            (_, "main") => 2,
            (_, "aside") => 3,
            (_, "nav") => 4,
            _ => 5,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Identifies the document; another one in the same tab has another value.
    pub doc: String,
    /// The first ref number not used yet.
    #[serde(default)]
    pub next: u32,
    pub url: String,
    #[serde(default)]
    pub title: String,
    pub nodes: Vec<Node>,
    /// Frames that have no site of their own to ask for, such as sandboxed ones.
    #[serde(default)]
    pub frames: u32,
}

impl Snapshot {
    /// The control `name` stands for: the only exact match, else the only partial one.
    pub fn by_name(&self, name: &str) -> Result<u32, String> {
        let want = name.to_lowercase();
        let controls = || self.nodes.iter().filter(|n| n.is_control());
        let mut found: Vec<&Node> = controls().filter(|n| n.n.to_lowercase() == want).collect();
        if found.is_empty() {
            found = controls()
                .filter(|n| n.n.to_lowercase().contains(&want))
                .collect();
        }
        match found.as_slice() {
            [one] => Ok(one.r),
            [] => Err(format!("no control is named \"{name}\"")),
            many => {
                let shown: Vec<String> = many.iter().take(8).map(|n| n.line()).collect();
                let more = many.len().saturating_sub(shown.len());
                let more = if more > 0 {
                    format!("\n… {more} more")
                } else {
                    String::new()
                };
                Err(format!(
                    "\"{name}\" matches {} controls; use a ref:\n{}{more}",
                    many.len(),
                    shown.join("\n")
                ))
            }
        }
    }

    /// Lines whose name or value contains `text`.
    pub fn find(&self, text: &str) -> Vec<String> {
        let want = text.to_lowercase();
        self.nodes
            .iter()
            .filter(|n| {
                n.n.to_lowercase().contains(&want)
                    || n.v
                        .as_ref()
                        .is_some_and(|v| v.to_lowercase().contains(&want))
            })
            .map(Node::line)
            .collect()
    }

    /// The controls that share most words with `text`, for when nothing contains it.
    pub fn alike(&self, text: &str) -> Vec<String> {
        let words = |s: &str| -> Vec<String> {
            s.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.chars().count() > 2)
                .map(str::to_owned)
                .collect()
        };
        let want = words(text);
        let score = |n: &Node| {
            let have = words(&format!("{} {}", n.k, n.n));
            want.iter().filter(|w| have.contains(w)).count()
        };
        let best = self.nodes.iter().map(score).max().unwrap_or(0);
        self.nodes
            .iter()
            .filter(|n| best > 0 && score(n) == best)
            .take(ALIKE_LINES)
            .map(Node::line)
            .collect()
    }

    fn shown(&self) -> Vec<&Node> {
        // A link with no name says nothing; an unnamed button or field may still matter.
        let mut nodes: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| !(n.n.is_empty() && n.k == "link"))
            .collect();
        nodes.sort_by_key(|n| n.rank());
        nodes
    }

    /// The page's address, title and lines, within [`OUTLINE_BUDGET`].
    pub fn outline(&self) -> String {
        let mut out = format!("{} \"{}\"", self.url, self.title);
        let nodes = self.shown();
        if nodes.is_empty() {
            out.push_str("\n(no controls or headings; try read)");
        }
        let mut zone = "main";
        let mut used = 0;
        let mut left: BTreeMap<&str, usize> = BTreeMap::new();
        for n in nodes {
            let mut line = String::new();
            if n.z != zone && n.k != "alert" {
                let _ = write!(line, "\n[{}]", n.z);
            }
            let _ = write!(line, "\n{}", n.line());
            let size = line.chars().count();
            if !left.is_empty() || used + size > OUTLINE_BUDGET {
                *left.entry(n.z.as_str()).or_default() += 1;
                continue;
            }
            if n.k != "alert" {
                zone = &n.z;
            }
            used += size;
            out.push_str(&line);
        }
        if !left.is_empty() {
            let parts: Vec<String> = left.iter().map(|(z, n)| format!("{n} {z}")).collect();
            let _ = write!(out, "\n… not shown: {}; use find or read", parts.join(", "));
        }
        if self.nodes.iter().any(|n| n.k == "frame" && !n.s.is_empty()) {
            out.push_str("\n(read a frame's ref to ask the user for its site)");
        }
        if self.frames > 0 {
            let _ = write!(out, "\n({} frames cannot be read)", self.frames);
        }
        out
    }

    /// What changed since `old`, within [`DIFF_BUDGET`]; a new outline for another document.
    pub fn since(&self, old: &Self) -> String {
        if self.doc != old.doc {
            return self.outline();
        }
        let before: HashMap<u32, &Node> = old.nodes.iter().map(|n| (n.r, n)).collect();
        let after: HashMap<u32, &Node> = self.nodes.iter().map(|n| (n.r, n)).collect();
        let mut gone: Vec<&Node> = old
            .nodes
            .iter()
            .filter(|n| !after.contains_key(&n.r))
            .collect();

        let mut renumbered = Vec::new();
        let mut lines = Vec::new();
        for n in self.shown() {
            match before.get(&n.r) {
                Some(b) if b.content() == n.content() => {}
                Some(_) => lines.push(format!("~ {}", n.line())),
                None => {
                    // Frameworks replace elements with equal ones: a new number says it all.
                    let same = |g: &&Node| g.z == n.z && g.content() == n.content();
                    if let Some(i) = gone.iter().position(same) {
                        renumbered.push(format!("e{}→e{}", gone.remove(i).r, n.r));
                    } else {
                        lines.push(format!("+ {}", n.line()));
                    }
                }
            }
        }

        let mut out = String::new();
        if self.url != old.url {
            let _ = write!(out, "{} \"{}\"", self.url, self.title);
        } else if self.title != old.title {
            let _ = write!(out, "title: \"{}\"", self.title);
        }
        let mut left = 0;
        let mut used = 0;
        let mut push = |out: &mut String, line: &str| {
            let size = line.chars().count() + 1;
            if left > 0 || used + size > DIFF_BUDGET {
                left += 1;
                return;
            }
            used += size;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        };
        for line in &lines {
            push(&mut out, line);
        }
        if !gone.is_empty() {
            push(
                &mut out,
                &format!("- {}", ranges(gone.iter().map(|n| n.r).collect())),
            );
        }
        if !renumbered.is_empty() {
            push(&mut out, &format!("renumbered {}", renumbered.join(" ")));
        }
        if left > 0 {
            let _ = write!(out, "\n… {left} more changes not shown; use see or find");
        }
        if out.is_empty() {
            out.push_str("no visible change");
        }
        out
    }
}

/// `e1-e3 e7` for 1, 2, 3 and 7.
fn ranges(mut refs: Vec<u32>) -> String {
    refs.sort_unstable();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for r in refs {
        match runs.last_mut() {
            Some((_, end)) if *end + 1 == r => *end = r,
            _ => runs.push((r, r)),
        }
    }
    runs.iter()
        .map(|(a, b)| {
            if a == b {
                format!("e{a}")
            } else {
                format!("e{a}-e{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first `budget` characters of `text`; a cut says how many more there are.
pub fn cut(text: &str, budget: usize) -> String {
    let total = text.chars().count();
    if total <= budget {
        return text.to_owned();
    }
    let head: String = text.chars().take(budget).collect();
    format!(
        "{head}\n… {} more characters; ask for something narrower",
        total - budget
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(r: u32, k: &str, n: &str, z: &str) -> Node {
        Node {
            r,
            k: k.into(),
            n: n.into(),
            v: None,
            s: vec![],
            z: z.into(),
        }
    }

    fn page(nodes: Vec<Node>) -> Snapshot {
        Snapshot {
            doc: "d1".into(),
            url: "https://a.test/".into(),
            title: "A".into(),
            nodes,
            ..Default::default()
        }
    }

    #[test]
    fn steps_parse() {
        let name = |s: &str| Target::Name(s.into());
        for (text, want) in [
            (
                "open example.com/x?a=b:c",
                Step::Open("https://example.com/x?a=b:c".into()),
            ),
            (
                "open localhost:3000",
                Step::Open("http://localhost:3000".into()),
            ),
            ("click e12", Step::Click(Target::Ref(12), Click::default())),
            (
                "click 'Don't save'",
                Step::Click(name("Don't save"), Click::default()),
            ),
            (
                "fill e3 'it's the dogs' bed'",
                Step::Fill(Target::Ref(3), "it's the dogs' bed".into()),
            ),
            (
                r#"fill "E-mail" 'C:\new'"#,
                Step::Fill(name("E-mail"), r"C:\new".into()),
            ),
            ("fill e3 ''", Step::Fill(Target::Ref(3), String::new())),
            (
                "scroll",
                Step::Scroll {
                    to: "down",
                    times: 1,
                },
            ),
            ("find São Paulo", Step::Find("São Paulo".into())),
            ("read", Step::Read(None)),
            (" shot e2 ", Step::Shot(Some(Area::Of(Target::Ref(2))))),
        ] {
            assert_eq!(Step::parse(text), Ok(want), "{text}");
        }
    }

    #[test]
    fn the_steps_of_help_parse() {
        let e = Target::Ref;
        let click = |right, count, with: &str| Click {
            right,
            count,
            with: with.into(),
        };
        for (text, want) in [
            ("rightclick e1", Step::Click(e(1), click(true, 0, ""))),
            ("doubleclick e1", Step::Click(e(1), click(false, 2, ""))),
            (
                "click @120,340 with ctrl+SHIFT",
                Step::Click(Target::Point(120, 340), click(false, 0, "Ctrl+Shift")),
            ),
            (
                "drag 'Card to do' to e4",
                Step::Drag(Target::Name("Card to do".into()), e(4)),
            ),
            ("type ' and more'", Step::Type(" and more".into())),
            ("press ArrowDown x3", Step::Press("ArrowDown".into(), 3)),
            ("press Ctrl+a", Step::Press("Ctrl+a".into(), 1)),
            (
                "scroll left 2",
                Step::Scroll {
                    to: "left",
                    times: 2,
                },
            ),
            ("scroll to e9", Step::ScrollTo(e(9))),
            ("wait 3", Step::Pause(3)),
            ("wait '3'", Step::Wait("3".into())),
            (
                "shot 1,2,30,40",
                Step::Shot(Some(Area::Region([1, 2, 30, 40]))),
            ),
            ("window 900x700", Step::Window(900, 700)),
            (
                r"upload e1 'C:\a b.txt' 'c.txt'",
                Step::Upload {
                    to: e(1),
                    files: Files::Paths(vec![r"C:\a b.txt".into(), "c.txt".into()]),
                    drop: false,
                },
            ),
            (
                "drop e1 shot",
                Step::Upload {
                    to: e(1),
                    files: Files::LastShot,
                    drop: true,
                },
            ),
            ("save shot 'a b'", Step::SaveShot(Some("a b".into()))),
            ("pdf", Step::Pdf(None)),
            (
                "console errors",
                Step::Console {
                    text: None,
                    errors: true,
                },
            ),
            (
                "console 'my errors'",
                Step::Console {
                    text: Some("my errors".into()),
                    errors: false,
                },
            ),
            ("network /api/", Step::Network(Some("/api/".into()))),
            ("js 'a' + 'b'", Step::Js("'a' + 'b'".into())),
            ("record save", Step::Record(Record::Save(None))),
            ("phone off", Step::Phone(None)),
            ("help dev", Step::Help(Some("dev".into()))),
        ] {
            assert_eq!(Step::parse(text), Ok(want), "{text}");
        }
    }

    /// Each step `help` names is one the parser knows.
    #[test]
    fn help_names_only_steps_that_exist() {
        for (topic, text) in HELP {
            for step in text.lines().flat_map(|l| l.split(" | ")) {
                let verb = step.split_whitespace().next().unwrap();
                if !verb.chars().all(|c| c.is_ascii_lowercase()) {
                    continue;
                }
                let e = Step::parse(verb).err().unwrap_or_default();
                assert!(!e.contains("unknown step"), "{topic}: {step}");
            }
            assert_eq!(help(Some(topic)), text);
        }
        assert!(help(None).contains("[dev]"));
    }

    #[test]
    fn find_offers_what_shares_most_words() {
        let p = page(vec![
            node(1, "button", "Add to shopping cart", "main"),
            node(2, "button", "Open cart", "main"),
            node(3, "link", "Contact", "main"),
        ]);
        assert_eq!(
            p.alike("the add to cart button"),
            ["e1 button \"Add to shopping cart\""]
        );
        assert!(p.alike("weather in the north").is_empty());
    }

    #[test]
    fn bad_steps_are_refused() {
        for text in [
            "",
            "hover",
            "open",
            "open javascript:alert(1)",
            "open file:///etc/passwd",
            "open data:text/html,x",
            "open chrome://settings",
            "click",
            "click Save",
            "click e1 e2",
            "click 'Save",
            "click é1",
            "fill e3 text",
            "fill e3",
            "scroll sideways",
            "scroll down 0",
            "scroll down 101",
            "press Enter Enter",
            "press Enter x0",
            "click e1 with banana",
            "click @1",
            "drag e1 e2",
            "type hello",
            "wait 60",
            "window 5x5",
            "shot 1,2,0,4",
            "upload e1",
            "upload e1 file.txt",
            "save page",
            "pdf '../x'",
            "pdf 'C:x'",
            "pdf '.env'",
            "response x",
            "js",
            "record",
            "phone big",
            "help cooking",
            "see all",
            "press",
            "find ''",
        ] {
            assert!(Step::parse(text).is_err(), "{text}");
        }
        let e = parse_steps(&["see".into(), "nope".into()]).unwrap_err();
        assert!(
            e.starts_with("step 2:") && e.ends_with("nothing ran"),
            "{e}"
        );
        assert!(parse_steps(&[]).is_err());
        assert!(parse_steps(&vec!["see".into(); MAX_STEPS + 1]).is_err());
    }

    #[test]
    fn names_match_one_control_or_list_the_candidates() {
        let p = page(vec![
            node(1, "heading", "Save", "main"),
            node(2, "button", "Save", "main"),
            node(3, "button", "Save as", "main"),
            node(4, "link", "Open file", "main"),
            node(5, "link", "Open folder", "main"),
        ]);
        assert_eq!(p.by_name("save"), Ok(2));
        assert_eq!(p.by_name("folder"), Ok(5));
        assert!(p.by_name("Quit").is_err());
        let e = p.by_name("open").unwrap_err();
        assert!(e.contains("e4 link") && e.contains("e5 link"), "{e}");
    }

    #[test]
    fn outline_puts_dialogs_and_main_before_navigation() {
        let p = page(vec![
            node(1, "link", "Home", "nav"),
            node(2, "link", "", "main"),
            node(3, "heading", "Orders", "main"),
            node(4, "button", "OK", "dialog"),
        ]);
        assert_eq!(
            p.outline(),
            "https://a.test/ \"A\"\n[dialog]\ne4 button \"OK\"\n[main]\ne3 # Orders\n[nav]\ne1 link \"Home\""
        );
    }

    #[test]
    fn a_cut_outline_counts_every_line_it_left_out() {
        let nodes: Vec<Node> = (1..=500)
            .map(|r| node(r, "link", "A page link", "main"))
            .collect();
        let out = page(nodes).outline();
        assert!(out.chars().count() < OUTLINE_BUDGET + 200);
        let shown = out.lines().filter(|l| l.starts_with('e')).count();
        assert!(
            out.contains(&format!("not shown: {} main", 500 - shown)),
            "{out}"
        );
    }

    #[test]
    fn a_difference_has_only_what_changed() {
        let old = page(vec![
            node(1, "button", "Save", "main"),
            node(2, "link", "A", "main"),
            node(3, "link", "B", "main"),
            node(4, "link", "C", "main"),
            node(5, "link", "Same", "main"),
        ]);
        assert_eq!(old.since(&old), "no visible change");
        let mut saved = node(1, "button", "Save", "main");
        saved.s = vec!["disabled".into()];
        let new = page(vec![
            saved,
            node(6, "link", "Same", "main"),
            node(7, "alert", "Saved", "main"),
        ]);
        assert_eq!(
            new.since(&old),
            "+ e7 alert \"Saved\"\n~ e1 button \"Save\" [disabled]\n- e2-e4\nrenumbered e5→e6"
        );
    }

    #[test]
    fn a_difference_is_cut_and_another_document_is_an_outline() {
        let old = page(vec![]);
        let mut new = page(
            (1..=300)
                .map(|r| node(r, "link", "A page link", "main"))
                .collect(),
        );
        let out = new.since(&old);
        assert!(out.chars().count() < DIFF_BUDGET + 200);
        let shown = out.lines().filter(|l| l.starts_with('+')).count();
        assert!(
            out.contains(&format!("… {} more changes", 300 - shown)),
            "{out}"
        );
        new.doc = "d2".into();
        assert_eq!(new.since(&old), new.outline());
    }

    #[test]
    fn cut_says_how_much_is_left() {
        assert_eq!(cut("ação", 4), "ação");
        assert!(cut("ação!", 4).starts_with("ação\n… 1 more"));
    }
}
