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
/// The most steps one `browse` call may hold.
pub const MAX_STEPS: usize = 30;

const USAGE: &str = "open <url> | back | click <target> | fill <target> '<text>' | select <target> '<option>' | press <key> | scroll up|down | wait '<text>' | see | find '<text>' | read [target] | shot [target] | tabs; a target is a ref like e5 or a quoted visible name";

/// The element a step acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Ref(u32),
    /// A visible name, which must match exactly one control.
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Open(String),
    Back,
    Click(Target),
    Fill(Target, String),
    Select(Target, String),
    Press(String),
    Scroll { down: bool },
    Wait(String),
    See,
    Find(String),
    Read(Option<Target>),
    Shot(Option<Target>),
    Tabs,
}

impl Step {
    /// The step's kind: what traces record, since the rest may be private.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Open(_) => "open",
            Self::Back => "back",
            Self::Click(_) => "click",
            Self::Fill(..) => "fill",
            Self::Select(..) => "select",
            Self::Press(_) => "press",
            Self::Scroll { .. } => "scroll",
            Self::Wait(_) => "wait",
            Self::See => "see",
            Self::Find(_) => "find",
            Self::Read(_) => "read",
            Self::Shot(_) => "shot",
            Self::Tabs => "tabs",
        }
    }

    /// Whether running it twice could do something twice.
    pub fn acts(&self) -> bool {
        matches!(
            self,
            Self::Open(_)
                | Self::Back
                | Self::Click(_)
                | Self::Fill(..)
                | Self::Select(..)
                | Self::Press(_)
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
            "see" => bare(Self::See),
            "tabs" => bare(Self::Tabs),
            "click" => only_target(rest).map(Self::Click),
            "fill" => target_and_text(rest).map(|(t, s)| Self::Fill(t, s)),
            "select" => target_and_text(rest).map(|(t, s)| Self::Select(t, s)),
            "press" if !rest.is_empty() => Ok(Self::Press(unquote(rest).to_owned())),
            "press" => Err("`press` needs a key, such as Enter".to_owned()),
            "scroll" => match rest {
                "down" | "" => Ok(Self::Scroll { down: true }),
                "up" => Ok(Self::Scroll { down: false }),
                _ => Err("`scroll` takes up or down".to_owned()),
            },
            "wait" => some_text(verb, rest).map(Self::Wait),
            "find" => some_text(verb, rest).map(Self::Find),
            "read" if rest.is_empty() => Ok(Self::Read(None)),
            "read" => only_target(rest).map(|t| Self::Read(Some(t))),
            "shot" if rest.is_empty() => Ok(Self::Shot(None)),
            "shot" => only_target(rest).map(|t| Self::Shot(Some(t))),
            _ => Err(format!("unknown step `{verb}`; use {USAGE}")),
        }
    }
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
        return id.map(|id| (Target::Ref(id), rest.trim())).ok_or_else(|| {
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
        self.k != "heading" && self.k != "alert"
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
    /// Frames of other sites, which are not read.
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
        if self.frames > 0 {
            let _ = write!(out, "\n({} frames of other sites not read)", self.frames);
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
        "{head}\n… {} more characters; read a narrower target or use find",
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
            ("click e12", Step::Click(Target::Ref(12))),
            ("click 'Don't save'", Step::Click(name("Don't save"))),
            (
                "fill e3 'it's the dogs' bed'",
                Step::Fill(Target::Ref(3), "it's the dogs' bed".into()),
            ),
            (
                r#"fill "E-mail" 'C:\new'"#,
                Step::Fill(name("E-mail"), r"C:\new".into()),
            ),
            ("fill e3 ''", Step::Fill(Target::Ref(3), String::new())),
            ("scroll", Step::Scroll { down: true }),
            ("find São Paulo", Step::Find("São Paulo".into())),
            ("read", Step::Read(None)),
            (" shot e2 ", Step::Shot(Some(Target::Ref(2)))),
        ] {
            assert_eq!(Step::parse(text), Ok(want), "{text}");
        }
    }

    #[test]
    fn bad_steps_are_refused() {
        for text in [
            "",
            "hover e1",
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
            "scroll left",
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
