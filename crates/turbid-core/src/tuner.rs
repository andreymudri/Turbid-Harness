//! The Tuner: turns traces and scorecards into proposals, each a reviewable diff of a
//! `.turbid.toml` or `config.toml` with the evidence behind it. Proposals are never applied
//! live; approving one writes its `new_toml` to the file (done by the daemon).
//!
//! Three heuristics, each needing at least [`MIN_EVIDENCE`] traces from the last
//! [`WINDOW_DAYS`] days:
//!
//! - a class that went to Claude while a local target has a passing, fresh scorecard for it
//!   and fails under 2% of its other requests, and whose newest shadow replay of that class
//!   is under [`WINDOW_DAYS`] old and meets `shadow.min_agreement` and `shadow.min_samples`
//!   (always, whatever `probes.required` says): route that class to the local target first;
//! - a local target that failed or escalated at least 10% of a class: remove it from that
//!   class's route;
//! - a class whose every request was pinned to the same target: make the pin a rule.

use crate::config::{Config, Route, RouteMatch};
use crate::probe::Scorecard;
use crate::protocol::{ShadowRun, TraceRecord, Verdict};
use crate::types::{RequestClass, Target, TargetKind};
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Traces a heuristic needs before it proposes anything.
pub const MIN_EVIDENCE: usize = 20;
/// How far back the heuristics look.
pub const WINDOW_DAYS: i64 = 7;
/// Most trace ids kept as evidence on one proposal.
const MAX_EVIDENCE_IDS: usize = 50;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// A proposed config change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    /// `p-` and 12 hex digits, derived from the base file and the change.
    pub id: String,
    pub created_ms: i64,
    pub title: String,
    pub rationale: String,
    /// Trace ids the proposal is based on.
    pub evidence: Vec<String>,
    pub target_file: ProposalTarget,
    /// Unified diff from the current file text to `new_toml`.
    pub diff: String,
    /// The whole file as it would be written on approval.
    pub new_toml: String,
    /// sha256 (hex) of the file text the proposal was built from (see [`toml_hash`]).
    #[serde(default)]
    pub base_hash: String,
    pub state: ProposalState,
}

impl Proposal {
    /// Whether the file has changed since the proposal was built.
    pub fn is_stale_against(&self, current_toml: &str) -> bool {
        self.base_hash != toml_hash(current_toml)
    }
}

/// Which file a proposal edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalTarget {
    /// The user's `config.toml`.
    #[default]
    User,
    /// The repo's `.turbid.toml`.
    Repo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalState {
    Open,
    Approved,
    Rejected,
    /// The file changed after the proposal was built; it can no longer be approved.
    Stale,
}

/// sha256 (hex) of a config file's text.
pub fn toml_hash(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Build proposals from `traces`, `cards`, shadow runs `shadows` and the text of the file to
/// edit, `current_toml`.
/// Routes are taken from that file (from the effective `cfg` when it has none; arrays
/// replace whole across layers), and only the file's `routes` array is rewritten: its
/// comments and other keys stay as they are. Proposals target [`ProposalTarget::User`];
/// a caller passing the repo file's text sets `target_file` to `Repo`. Returns nothing when
/// `current_toml` does not parse.
pub fn propose(
    traces: &[TraceRecord],
    cards: &[Scorecard],
    shadows: &[ShadowRun],
    current_toml: &str,
    cfg: &Config,
) -> Vec<Proposal> {
    propose_at(
        traces,
        cards,
        shadows,
        current_toml,
        cfg,
        crate::probe::now_ms(),
    )
}

/// [`propose`] as of `now_ms`.
pub fn propose_at(
    traces: &[TraceRecord],
    cards: &[Scorecard],
    shadows: &[ShadowRun],
    current_toml: &str,
    cfg: &Config,
    now_ms: i64,
) -> Vec<Proposal> {
    let Ok(table) = current_toml.parse::<toml::Table>() else {
        return Vec::new();
    };
    // Routes come from the file being edited (the user may have changed it since the
    // config was loaded); the effective ones only when that file has none.
    let file_cfg;
    let cfg = match table.get("routes") {
        Some(routes) => {
            let Ok(routes) = routes.clone().try_into::<Vec<Route>>() else {
                return Vec::new();
            };
            let mut c = cfg.clone();
            c.routes = routes;
            file_cfg = c;
            &file_cfg
        }
        None => cfg,
    };
    let since = now_ms - WINDOW_DAYS * DAY_MS;
    let recent: Vec<&TraceRecord> = traces.iter().filter(|t| t.ts_ms >= since).collect();

    let mut changes: Vec<Change> = Vec::new();
    for class in CLASSES {
        changes.extend(local_first(&recent, cards, shadows, cfg, class, now_ms));
        changes.extend(drop_failing(&recent, cfg, class));
        changes.extend(pin_to_rule(&recent, cfg, class));
    }

    let base_hash = toml_hash(current_toml);
    let mut out: Vec<Proposal> = Vec::new();
    for change in changes {
        let Some(new_toml) = with_routes(current_toml, &change.routes) else {
            continue;
        };
        if new_toml == current_toml {
            continue;
        }
        let id = format!(
            "p-{}",
            &toml_hash(&format!("{base_hash}\n{new_toml}"))[..12]
        );
        if out.iter().any(|p| p.id == id) {
            continue;
        }
        out.push(Proposal {
            id,
            created_ms: now_ms,
            title: change.title,
            rationale: change.rationale,
            evidence: change.evidence,
            target_file: ProposalTarget::User,
            diff: unified_diff(current_toml, &new_toml),
            new_toml,
            base_hash: base_hash.clone(),
            state: ProposalState::Open,
        });
    }
    out
}

const CLASSES: [RequestClass; 6] = [
    RequestClass::Main,
    RequestClass::Subagent,
    RequestClass::Workflow,
    RequestClass::Compaction,
    RequestClass::Auxiliary,
    RequestClass::Mcp,
];

struct Change {
    title: String,
    rationale: String,
    evidence: Vec<String>,
    routes: Vec<Route>,
}

fn class_name(class: RequestClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{class:?}"))
}

fn is_failure(v: Verdict) -> bool {
    matches!(v, Verdict::Failed | Verdict::Escalated)
}

fn evidence(traces: &[&TraceRecord]) -> Vec<String> {
    traces
        .iter()
        .take(MAX_EVIDENCE_IDS)
        .map(|t| t.id.clone())
        .collect()
}

/// Heuristic (a).
fn local_first(
    recent: &[&TraceRecord],
    cards: &[Scorecard],
    shadows: &[ShadowRun],
    cfg: &Config,
    class: RequestClass,
    now_ms: i64,
) -> Option<Change> {
    let to_claude: Vec<&TraceRecord> = recent
        .iter()
        .copied()
        .filter(|t| t.class == class && t.target.starts_with("claude:"))
        .collect();
    if to_claude.len() < MIN_EVIDENCE {
        return None;
    }
    let (local, failed, total, shadow) =
        cfg.backends
            .iter()
            .filter(|(_, b)| b.enabled)
            .find_map(|(name, _)| {
                let target = Target {
                    kind: TargetKind::Local,
                    name: name.clone(),
                };
                let card = cards.iter().find(|c| c.target == target)?;
                if !(card.passes(class) && card.is_fresh(cfg.probes.max_age_days, now_ms)) {
                    return None;
                }
                // A promotion to local always needs a shadow replay (ADR: promotions to
                // local are backed by replaying real requests), whatever probes.required says.
                let shadow = passing_shadow(shadows, &target, class, cfg, now_ms)?;
                let label = target.to_string();
                let elsewhere: Vec<&&TraceRecord> = recent
                    .iter()
                    .filter(|t| t.target == label && t.class != class)
                    .collect();
                let failed = elsewhere.iter().filter(|t| is_failure(t.verdict)).count();
                // Under 2% failures; no other traffic counts as none failed.
                (failed * 50 < elsewhere.len() || failed == 0).then_some((
                    target,
                    failed,
                    elsewhere.len(),
                    shadow,
                ))
            })?;

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for t in &to_claude {
        *counts.entry(t.target.as_str()).or_default() += 1;
    }
    let claude: Option<Target> = counts
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
        .and_then(|(t, _)| t.parse().ok());

    let name = class_name(class);
    let routes = rewrite_class_route(&cfg.routes, class, |current| {
        let mut to = vec![local.clone()];
        to.extend(current.iter().filter(|t| **t != local).cloned());
        if let Some(c) = &claude
            && !to.iter().any(|t| t.kind == TargetKind::Claude)
        {
            to.push(c.clone());
        }
        to
    })?;
    let mut rationale = format!(
        "{} {name} requests went to Claude in the last {WINDOW_DAYS} days; {local} passed \
         its {name} probes and failed {failed} of its {total} other requests",
        to_claude.len()
    );
    let mut ids = evidence(&to_claude);
    rationale.push_str(&format!(
        "; shadow replay matched Claude on {} of {} captured requests (run {}).",
        shadow.agreed, shadow.samples, shadow.id
    ));
    ids.push(shadow.id.clone());
    Some(Change {
        title: format!("Send {name} to {local} first"),
        rationale,
        evidence: ids,
        routes,
    })
}

/// The newest shadow run of `target` on `class`, when it is under [`WINDOW_DAYS`] old and
/// meets `shadow.min_agreement` and `shadow.min_samples`.
fn passing_shadow<'a>(
    shadows: &'a [ShadowRun],
    target: &Target,
    class: RequestClass,
    cfg: &Config,
    now_ms: i64,
) -> Option<&'a ShadowRun> {
    let newest = shadows
        .iter()
        .filter(|r| &r.target == target && r.class == class)
        .max_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then_with(|| a.id.cmp(&b.id)))?;
    let passes = newest.ts_ms >= now_ms - WINDOW_DAYS * DAY_MS
        && newest.samples >= cfg.shadow.min_samples
        && newest.agreement >= cfg.shadow.min_agreement;
    passes.then_some(newest)
}

/// Heuristic (b).
fn drop_failing(recent: &[&TraceRecord], cfg: &Config, class: RequestClass) -> Vec<Change> {
    let mut out = Vec::new();
    for name in cfg.backends.keys() {
        let target = Target {
            kind: TargetKind::Local,
            name: name.clone(),
        };
        let label = target.to_string();
        let mine: Vec<&TraceRecord> = recent
            .iter()
            .copied()
            .filter(|t| t.class == class && t.target == label)
            .collect();
        if mine.len() < MIN_EVIDENCE {
            continue;
        }
        let failed: Vec<&TraceRecord> = mine
            .iter()
            .copied()
            .filter(|t| is_failure(t.verdict))
            .collect();
        // At least 10%.
        if failed.len() * 10 < mine.len() {
            continue;
        }
        let Some(routes) = rewrite_class_route(&cfg.routes, class, |current| {
            current.iter().filter(|t| **t != target).cloned().collect()
        }) else {
            continue;
        };
        let cname = class_name(class);
        out.push(Change {
            title: format!("Stop sending {cname} to {target}"),
            rationale: format!(
                "{target} failed or escalated {} of {} {cname} requests ({}%) in the last \
                 {WINDOW_DAYS} days.",
                failed.len(),
                mine.len(),
                failed.len() * 100 / mine.len()
            ),
            evidence: evidence(&failed),
            routes,
        });
    }
    out
}

/// Heuristic (c).
fn pin_to_rule(recent: &[&TraceRecord], cfg: &Config, class: RequestClass) -> Option<Change> {
    let of_class: Vec<&TraceRecord> = recent
        .iter()
        .copied()
        .filter(|t| t.class == class)
        .collect();
    if of_class.len() < MIN_EVIDENCE {
        return None;
    }
    let first = of_class.first()?;
    let all_pinned = of_class
        .iter()
        .all(|t| t.rule.as_deref() == Some("pin") && t.target == first.target);
    if !all_pinned {
        return None;
    }
    let pinned: Target = first.target.parse().ok()?;
    let routes = rewrite_class_route(&cfg.routes, class, |current| {
        let mut to = vec![pinned.clone()];
        to.extend(current.iter().filter(|t| **t != pinned).cloned());
        to
    })?;
    let name = class_name(class);
    Some(Change {
        title: format!("Make the pin to {pinned} a rule for {name}"),
        rationale: format!(
            "All {} {name} requests in the last {WINDOW_DAYS} days were pinned to {pinned}.",
            of_class.len()
        ),
        evidence: evidence(&of_class),
        routes,
    })
}

/// Apply `f` to the targets of the general route for `class` (the first one matching it
/// with no `agent_type`). A route for that class alone is edited in place; a route shared
/// with other classes is left alone and a route for `class` alone is inserted before it; no
/// route at all appends one. `None` when nothing would change or the result is empty.
fn rewrite_class_route(
    routes: &[Route],
    class: RequestClass,
    f: impl FnOnce(&[Target]) -> Vec<Target>,
) -> Option<Vec<Route>> {
    let at = routes
        .iter()
        .position(|r| r.matcher.agent_type.is_none() && r.matcher.class.contains(&class));
    let current: &[Target] = at.map_or(&[], |i| routes[i].to.as_slice());
    let to = f(current);
    if to.is_empty() || to == current {
        return None;
    }
    let mut out = routes.to_vec();
    let own = Route {
        matcher: RouteMatch {
            class: vec![class],
            agent_type: None,
        },
        to,
    };
    match at {
        Some(i) if routes[i].matcher.class == [class] => out[i] = own,
        Some(i) => out.insert(i, own),
        None => out.push(own),
    }
    Some(out)
}

/// `current` with only its `routes` replaced: comments, layout and every other key are kept
/// as they are. The new routes take the old ones' place, or go at the end when there were
/// none.
fn with_routes(current: &str, routes: &[Route]) -> Option<String> {
    use toml_edit::DocumentMut;

    #[derive(serde::Serialize)]
    struct Routes<'a> {
        routes: &'a [Route],
    }
    let mut doc: DocumentMut = current.parse().ok()?;
    let fresh: DocumentMut = toml::to_string(&Routes { routes }).ok()?.parse().ok()?;
    let mut item = fresh.get("routes")?.clone();

    // Table positions order the output. Spread the existing ones out so the new route
    // tables fit where the old ones started (or after everything).
    const SPREAD: isize = 1 << 16;
    let mut positions = Vec::new();
    collect_positions(doc.as_item(), &mut positions);
    let old_start = match doc.get("routes") {
        Some(old) => {
            let mut p = Vec::new();
            collect_positions(old, &mut p);
            p.into_iter().min()
        }
        None => None,
    };
    let base = match old_start {
        Some(p) => p.saturating_mul(SPREAD),
        None => positions
            .iter()
            .max()
            .map_or(0, |m| m.saturating_add(1).saturating_mul(SPREAD)),
    };
    shift_positions(doc.as_item_mut(), |p| p.saturating_mul(SPREAD));
    let mut fresh_positions = Vec::new();
    collect_positions(&item, &mut fresh_positions);
    let first = fresh_positions.iter().min().copied().unwrap_or(0);
    shift_positions(&mut item, |p| base.saturating_add(p - first));
    doc.insert("routes", item);
    Some(doc.to_string())
}

/// Positions of every table under `item` (itself included).
fn collect_positions(item: &toml_edit::Item, out: &mut Vec<isize>) {
    match item {
        toml_edit::Item::Table(t) => {
            if let Some(p) = t.position() {
                out.push(p);
            }
            for (_, child) in t.iter() {
                collect_positions(child, out);
            }
        }
        toml_edit::Item::ArrayOfTables(a) => {
            for t in a.iter() {
                if let Some(p) = t.position() {
                    out.push(p);
                }
                for (_, child) in t.iter() {
                    collect_positions(child, out);
                }
            }
        }
        _ => {}
    }
}

/// Maps the position of every table under `item` (itself included) through `f`.
fn shift_positions(item: &mut toml_edit::Item, f: impl Fn(isize) -> isize + Copy) {
    fn table(t: &mut toml_edit::Table, f: impl Fn(isize) -> isize + Copy) {
        if let Some(p) = t.position() {
            t.set_position(Some(f(p)));
        }
        for (_, child) in t.iter_mut() {
            shift_positions(child, f);
        }
    }
    match item {
        toml_edit::Item::Table(t) => table(t, f),
        toml_edit::Item::ArrayOfTables(a) => {
            for t in a.iter_mut() {
                table(t, f);
            }
        }
        _ => {}
    }
}

/// A unified diff (3 lines of context) from `old` to `new`, by longest common subsequence of
/// lines. Empty when they are equal.
pub fn unified_diff(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let ops = line_ops(&a, &b);
    if ops.iter().all(|o| matches!(o, Op::Keep(..))) {
        return String::new();
    }
    const CONTEXT: usize = 3;
    let mut out = String::from("--- current\n+++ proposed\n");
    // Indices into `ops` of changed lines, grouped into hunks.
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, o)| !matches!(o, Op::Keep(..)))
        .map(|(i, _)| i)
        .collect();
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &i in &changed {
        let start = i.saturating_sub(CONTEXT);
        let end = (i + CONTEXT + 1).min(ops.len());
        match groups.last_mut() {
            Some(g) if start <= g.1 => g.1 = end,
            _ => groups.push((start, end)),
        }
    }
    for (start, end) in groups {
        // Line numbers (1-based) at the start of the hunk.
        let (mut a_line, mut b_line) = (1, 1);
        for op in &ops[..start] {
            match op {
                Op::Keep(..) => {
                    a_line += 1;
                    b_line += 1;
                }
                Op::Del(_) => a_line += 1,
                Op::Add(_) => b_line += 1,
            }
        }
        let slice = &ops[start..end];
        let a_count = slice.iter().filter(|o| !matches!(o, Op::Add(_))).count();
        let b_count = slice.iter().filter(|o| !matches!(o, Op::Del(_))).count();
        let a_start = if a_count == 0 { a_line - 1 } else { a_line };
        let b_start = if b_count == 0 { b_line - 1 } else { b_line };
        out.push_str(&format!(
            "@@ -{a_start},{a_count} +{b_start},{b_count} @@\n"
        ));
        for op in slice {
            match op {
                Op::Keep(l) => out.push_str(&format!(" {l}\n")),
                Op::Del(l) => out.push_str(&format!("-{l}\n")),
                Op::Add(l) => out.push_str(&format!("+{l}\n")),
            }
        }
    }
    out
}

enum Op<'a> {
    Keep(&'a str),
    Del(&'a str),
    Add(&'a str),
}

fn line_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<Op<'a>> {
    // lcs[i][j] = length of the LCS of a[i..] and b[j..].
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut ops = Vec::new();
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            ops.push(Op::Keep(a[i]));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            ops.push(Op::Del(a[i]));
            i += 1;
        } else {
            ops.push(Op::Add(b[j]));
            j += 1;
        }
    }
    ops.extend(a[i..].iter().map(|l| Op::Del(l)));
    ops.extend(b[j..].iter().map(|l| Op::Add(l)));
    ops
}

/// Proposals on disk: one JSON file per proposal in `dir` (mode 0600, written atomically).
#[derive(Debug, Clone)]
pub struct ProposalStore {
    pub dir: PathBuf,
}

impl ProposalStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn file(&self, id: &str) -> anyhow::Result<PathBuf> {
        let valid = !id.is_empty()
            && id.len() <= 64
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            anyhow::bail!("\"{id}\" is not a proposal id; list them with turbid proposals");
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    pub fn save(&self, p: &Proposal) -> anyhow::Result<()> {
        let path = self.file(&p.id)?;
        crate::fsutil::create_private_dir(&self.dir)?;
        let bytes = serde_json::to_vec_pretty(p)?;
        crate::fsutil::write_atomic(&path, &bytes, crate::fsutil::PRIVATE_FILE)
    }

    /// Every proposal, newest first.
    pub fn list(&self) -> anyhow::Result<Vec<Proposal>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "could not read the proposals folder {}; check its permissions",
                    self.dir.display()
                )));
            }
        };
        let mut out = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let is_json = path.extension().is_some_and(|e| e == "json");
            let hidden = path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if is_json && !hidden {
                out.push(read_proposal(&path)?);
            }
        }
        out.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<Proposal>> {
        let path = self.file(id)?;
        if !path.is_file() {
            return Ok(None);
        }
        read_proposal(&path).map(Some)
    }

    /// Set a proposal's state and return it.
    pub fn set_state(&self, id: &str, state: ProposalState) -> anyhow::Result<Proposal> {
        let mut p = self
            .get(id)?
            .ok_or_else(|| anyhow::anyhow!("no proposal {id}; list them with turbid proposals"))?;
        p.state = state;
        self.save(&p)?;
        Ok(p)
    }

    /// Mark every open proposal for `target` that was built from another version of the
    /// file as [`ProposalState::Stale`]; returns their ids.
    pub fn mark_stale(
        &self,
        target: ProposalTarget,
        current_toml: &str,
    ) -> anyhow::Result<Vec<String>> {
        let mut ids = Vec::new();
        for mut p in self.list()? {
            if p.state == ProposalState::Open
                && p.target_file == target
                && p.is_stale_against(current_toml)
            {
                p.state = ProposalState::Stale;
                self.save(&p)?;
                ids.push(p.id);
            }
        }
        Ok(ids)
    }
}

fn read_proposal(path: &std::path::Path) -> anyhow::Result<Proposal> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}; check its permissions", path.display()))?;
    serde_json::from_str(&text).with_context(|| {
        format!(
            "the proposal {} is damaged; move it aside and run turbid tune again",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BackendConfig;
    use crate::probe::ProbeResult;
    use std::os::unix::fs::PermissionsExt as _;

    const NOW: i64 = 1_000 * DAY_MS;

    fn trace(
        n: usize,
        class: RequestClass,
        target: &str,
        rule: Option<&str>,
        verdict: Verdict,
    ) -> TraceRecord {
        TraceRecord {
            id: format!("{target}-{class:?}-{n}"),
            ts_ms: NOW - 1000 - n as i64,
            session: None,
            class,
            agent_type: None,
            origin: None,
            target: target.into(),
            rule: rule.map(str::to_owned),
            reason: String::new(),
            tokens_in: 10,
            tokens_out: 5,
            ttft_ms: None,
            duration_ms: 100,
            verdict,
            detail: None,
            escalated_to: None,
            cost_avoided_usd: 0.0,
            guard: None,
            signals: Default::default(),
        }
    }

    fn many(
        count: usize,
        class: RequestClass,
        target: &str,
        rule: Option<&str>,
        verdict: Verdict,
    ) -> Vec<TraceRecord> {
        (0..count)
            .map(|n| trace(n, class, target, rule, verdict))
            .collect()
    }

    fn card(target: &str, passed: Vec<RequestClass>) -> Scorecard {
        Scorecard {
            target: target.parse().unwrap(),
            model: None,
            ts_ms: NOW - DAY_MS,
            results: vec![ProbeResult {
                name: "echo".into(),
                class: RequestClass::Auxiliary,
                passed: true,
                detail: String::new(),
                ms: 1,
            }],
            passed_classes: passed,
        }
    }

    const FILE: &str = r#"mode = "auto"

[backends.qwen8b]
kind = "ollama"
url = "http://127.0.0.1:11434"

[[routes]]
to = ["claude:haiku"]

[routes.match]
class = ["auxiliary"]
"#;

    fn cfg() -> Config {
        let mut c: Config = toml::from_str(FILE).unwrap();
        c.backends.insert(
            "qwen8b".into(),
            BackendConfig {
                kind: crate::config::BackendKind::Ollama,
                url: "http://127.0.0.1:11434".into(),
                model: None,
                context: None,
                slots: 1,
                enabled: true,
                api_key_env: None,
                trusted_remote: false,
                ssh: None,
            },
        );
        c
    }

    fn shadow(id: &str, samples: u32, agreed: u32, ts_ms: i64) -> ShadowRun {
        ShadowRun {
            id: id.into(),
            target: "local:qwen8b".parse().unwrap(),
            class: RequestClass::Auxiliary,
            ts_ms,
            samples,
            agreed,
            agreement: f64::from(agreed) / f64::from(samples.max(1)),
            details: Vec::new(),
        }
    }

    /// A passing shadow run for local:qwen8b on auxiliary, a day old.
    fn shadows() -> Vec<ShadowRun> {
        vec![shadow("s-pass", 20, 19, NOW - DAY_MS)]
    }

    fn routes_of(p: &Proposal) -> Vec<Route> {
        let c: Config = toml::from_str(&p.new_toml).unwrap();
        c.routes
    }

    #[test]
    fn claude_traffic_with_a_passing_local_target_proposes_local_first() {
        let traces = many(
            20,
            RequestClass::Auxiliary,
            "claude:haiku",
            Some("routes[0]"),
            Verdict::Ok,
        );
        let cards = [card("local:qwen8b", vec![RequestClass::Auxiliary])];
        let ps = propose_at(&traces, &cards, &shadows(), FILE, &cfg(), NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        let p = &ps[0];
        assert_eq!(p.title, "Send auxiliary to local:qwen8b first");
        assert!(
            p.rationale.contains("20 auxiliary requests"),
            "{}",
            p.rationale
        );
        // The 20 traces and the shadow run behind the proposal.
        assert_eq!(p.evidence.len(), 21);
        assert_eq!(p.evidence[20], "s-pass");
        assert_eq!(p.state, ProposalState::Open);
        assert_eq!(p.target_file, ProposalTarget::User);
        assert_eq!(p.created_ms, NOW);
        assert!(p.id.starts_with("p-") && p.id.len() == 14, "{}", p.id);
        assert_eq!(p.base_hash, toml_hash(FILE));
        let routes = routes_of(p);
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0].to,
            vec![
                "local:qwen8b".parse().unwrap(),
                "claude:haiku".parse().unwrap()
            ]
        );
        assert!(
            p.diff.starts_with("--- current\n+++ proposed\n@@ "),
            "{}",
            p.diff
        );
        assert!(p.diff.contains("-to = [\"claude:haiku\"]"), "{}", p.diff);
        assert!(
            p.diff
                .contains("+to = [\"local:qwen8b\", \"claude:haiku\"]"),
            "{}",
            p.diff
        );
        // Unrelated keys survive the round trip.
        let back: toml::Table = p.new_toml.parse().unwrap();
        assert_eq!(back["mode"].as_str(), Some("auto"));
    }

    #[test]
    fn a_proposal_keeps_the_comments_and_layout_of_the_file() {
        let file = r#"# my turbid config
mode = "auto" # chosen by hand

[backends.qwen8b]
# the GPU box
kind = "ollama"
url = "http://127.0.0.1:11434"

[[routes]]
to = ["claude:haiku"]

[routes.match]
class = ["auxiliary"]

[features]
# keep the vault off here
vault = false
"#;
        let traces = many(
            20,
            RequestClass::Auxiliary,
            "claude:haiku",
            Some("routes[0]"),
            Verdict::Ok,
        );
        let cards = [card("local:qwen8b", vec![RequestClass::Auxiliary])];
        let ps = propose_at(&traces, &cards, &shadows(), file, &cfg(), NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        let new = &ps[0].new_toml;
        for kept in [
            "# my turbid config\n",
            "mode = \"auto\" # chosen by hand\n",
            "# the GPU box\n",
            "# keep the vault off here\n",
        ] {
            assert!(new.contains(kept), "lost {kept:?}:\n{new}");
        }
        // Only the routes changed, in place: backends before them, features after.
        let backends = new.find("[backends.qwen8b]").unwrap();
        let routes = new.find("[[routes]]").unwrap();
        let features = new.find("[features]").unwrap();
        assert!(backends < routes && routes < features, "{new}");
        assert_eq!(
            routes_of(&ps[0])[0].to,
            vec![
                "local:qwen8b".parse().unwrap(),
                "claude:haiku".parse().unwrap()
            ]
        );
    }

    #[test]
    fn routes_come_from_the_file_being_edited() {
        // The file gained a main route by hand; the effective config has not seen it yet.
        let file = format!(
            "{FILE}\n[[routes]]\nto = [\"claude:opus\"]\n\n[routes.match]\nclass = [\"main\"]\n"
        );
        let traces = many(
            20,
            RequestClass::Auxiliary,
            "claude:haiku",
            Some("routes[0]"),
            Verdict::Ok,
        );
        let cards = [card("local:qwen8b", vec![RequestClass::Auxiliary])];
        let ps = propose_at(&traces, &cards, &shadows(), &file, &cfg(), NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        let routes = routes_of(&ps[0]);
        assert_eq!(routes.len(), 2, "{}", ps[0].new_toml);
        assert_eq!(routes[1].matcher.class, vec![RequestClass::Main]);
        assert_eq!(routes[1].to, vec!["claude:opus".parse().unwrap()]);

        // A file without routes takes the effective ones.
        let mut effective = cfg();
        effective.routes[0].to = vec!["claude:sonnet".parse().unwrap()];
        let bare = "mode = \"auto\"\n";
        let ps = propose_at(&traces, &cards, &shadows(), bare, &effective, NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        assert_eq!(
            routes_of(&ps[0])[0].to,
            vec![
                "local:qwen8b".parse().unwrap(),
                "claude:sonnet".parse().unwrap()
            ]
        );
    }

    #[test]
    fn local_first_needs_evidence_a_fresh_passing_card_and_few_failures() {
        let cards = [card("local:qwen8b", vec![RequestClass::Auxiliary])];
        let few = many(
            19,
            RequestClass::Auxiliary,
            "claude:haiku",
            None,
            Verdict::Ok,
        );
        assert!(propose_at(&few, &cards, &shadows(), FILE, &cfg(), NOW).is_empty());

        let traces = many(
            20,
            RequestClass::Auxiliary,
            "claude:haiku",
            None,
            Verdict::Ok,
        );
        let failing = [card("local:qwen8b", vec![RequestClass::Compaction])];
        assert!(propose_at(&traces, &failing, &shadows(), FILE, &cfg(), NOW).is_empty());
        assert!(propose_at(&traces, &[], &shadows(), FILE, &cfg(), NOW).is_empty());
        let mut stale = card("local:qwen8b", vec![RequestClass::Auxiliary]);
        stale.ts_ms = NOW - 15 * DAY_MS;
        assert!(propose_at(&traces, &[stale], &shadows(), FILE, &cfg(), NOW).is_empty());

        // Old traces are outside the 7-day window.
        let mut old = traces.clone();
        for t in &mut old {
            t.ts_ms = NOW - 8 * DAY_MS;
        }
        assert!(propose_at(&old, &cards, &shadows(), FILE, &cfg(), NOW).is_empty());

        // 1 failure in 50 other requests is 2%, not under it; 1 in 51 is.
        let mut with_other = traces.clone();
        with_other.extend(many(
            49,
            RequestClass::Compaction,
            "local:qwen8b",
            None,
            Verdict::Ok,
        ));
        with_other.push(trace(
            99,
            RequestClass::Compaction,
            "local:qwen8b",
            None,
            Verdict::Failed,
        ));
        assert!(propose_at(&with_other, &cards, &shadows(), FILE, &cfg(), NOW).is_empty());
        with_other.push(trace(
            98,
            RequestClass::Compaction,
            "local:qwen8b",
            None,
            Verdict::Ok,
        ));
        let ps = propose_at(&with_other, &cards, &shadows(), FILE, &cfg(), NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        assert!(
            ps[0].rationale.contains("failed 1 of its 51"),
            "{}",
            ps[0].rationale
        );
    }

    #[test]
    fn local_first_always_needs_a_recent_passing_shadow_run() {
        let cards = [card("local:qwen8b", vec![RequestClass::Auxiliary])];
        let traces = many(
            20,
            RequestClass::Auxiliary,
            "claude:haiku",
            None,
            Verdict::Ok,
        );
        // No run, a run for another class or target, too few samples, too little
        // agreement, or an old run: no proposal.
        assert!(propose_at(&traces, &cards, &[], FILE, &cfg(), NOW).is_empty());
        let mut other_class = shadow("s-1", 20, 20, NOW - DAY_MS);
        other_class.class = RequestClass::Compaction;
        let mut other_target = shadow("s-2", 20, 20, NOW - DAY_MS);
        other_target.target = "local:other".parse().unwrap();
        assert!(
            propose_at(
                &traces,
                &cards,
                &[other_class, other_target],
                FILE,
                &cfg(),
                NOW
            )
            .is_empty()
        );
        let few = [shadow("s-3", 19, 19, NOW - DAY_MS)];
        assert!(propose_at(&traces, &cards, &few, FILE, &cfg(), NOW).is_empty());
        let disagreeing = [shadow("s-4", 20, 17, NOW - DAY_MS)];
        assert!(propose_at(&traces, &cards, &disagreeing, FILE, &cfg(), NOW).is_empty());
        let old = [shadow("s-5", 20, 20, NOW - 8 * DAY_MS)];
        assert!(propose_at(&traces, &cards, &old, FILE, &cfg(), NOW).is_empty());
        // The newest run decides: a failing run after a passing one blocks the proposal.
        let newer_failing = [
            shadow("s-6", 20, 20, NOW - 2 * DAY_MS),
            shadow("s-7", 20, 10, NOW - DAY_MS),
        ];
        assert!(propose_at(&traces, &cards, &newer_failing, FILE, &cfg(), NOW).is_empty());

        // A passing run is cited in the rationale and the evidence.
        let passing = [shadow("s-8", 20, 18, NOW - DAY_MS)];
        let ps = propose_at(&traces, &cards, &passing, FILE, &cfg(), NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        assert!(
            ps[0]
                .rationale
                .contains("shadow replay matched Claude on 18 of 20 captured requests"),
            "{}",
            ps[0].rationale
        );
        assert!(
            ps[0].evidence.contains(&"s-8".to_owned()),
            "{:?}",
            ps[0].evidence
        );

        // Promotions to local always need a shadow replay, `probes.required` or not.
        let mut lax = cfg();
        lax.probes.required = false;
        assert!(propose_at(&traces, &cards, &[], FILE, &lax, NOW).is_empty());
        let ps = propose_at(&traces, &cards, &passing, FILE, &lax, NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        assert!(
            ps[0].rationale.contains("shadow replay"),
            "{}",
            ps[0].rationale
        );
    }

    #[test]
    fn a_failing_local_target_is_proposed_out_of_its_route() {
        let file = FILE.replace(
            "to = [\"claude:haiku\"]",
            "to = [\"local:qwen8b\", \"claude:haiku\"]",
        );
        let c: Config = {
            let mut c = cfg();
            c.routes = toml::from_str::<Config>(&file).unwrap().routes;
            c
        };
        let mut traces = many(
            18,
            RequestClass::Auxiliary,
            "local:qwen8b",
            None,
            Verdict::Ok,
        );
        traces.push(trace(
            50,
            RequestClass::Auxiliary,
            "local:qwen8b",
            None,
            Verdict::Failed,
        ));
        // 1 failure in 19 traces: not enough evidence.
        assert!(propose_at(&traces, &[], &shadows(), &file, &c, NOW).is_empty());
        traces.push(trace(
            51,
            RequestClass::Auxiliary,
            "local:qwen8b",
            None,
            Verdict::Escalated,
        ));
        // 2 in 20 = 10%.
        let ps = propose_at(&traces, &[], &shadows(), &file, &c, NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        assert_eq!(ps[0].title, "Stop sending auxiliary to local:qwen8b");
        assert!(ps[0].rationale.contains("2 of 20"), "{}", ps[0].rationale);
        assert_eq!(ps[0].evidence.len(), 2);
        assert_eq!(
            routes_of(&ps[0])[0].to,
            vec!["claude:haiku".parse().unwrap()]
        );
    }

    #[test]
    fn a_class_always_pinned_becomes_a_rule() {
        let traces = many(
            20,
            RequestClass::Compaction,
            "claude:sonnet",
            Some("pin"),
            Verdict::Ok,
        );
        let ps = propose_at(&traces, &[], &shadows(), FILE, &cfg(), NOW);
        assert_eq!(ps.len(), 1, "{ps:#?}");
        assert_eq!(
            ps[0].title,
            "Make the pin to claude:sonnet a rule for compaction"
        );
        let routes = routes_of(&ps[0]);
        assert_eq!(routes.len(), 2, "appended after the auxiliary route");
        assert_eq!(routes[1].matcher.class, vec![RequestClass::Compaction]);
        assert_eq!(routes[1].to, vec!["claude:sonnet".parse().unwrap()]);

        // One request not pinned: no proposal.
        let mut mixed = traces.clone();
        mixed.push(trace(
            60,
            RequestClass::Compaction,
            "claude:sonnet",
            Some("routes[0]"),
            Verdict::Ok,
        ));
        assert!(propose_at(&mixed, &[], &shadows(), FILE, &cfg(), NOW).is_empty());
    }

    #[test]
    fn a_shared_route_gets_a_class_specific_rule_inserted_before_it() {
        let routes = vec![Route {
            matcher: RouteMatch {
                class: vec![RequestClass::Auxiliary, RequestClass::Compaction],
                agent_type: None,
            },
            to: vec!["claude:haiku".parse().unwrap()],
        }];
        let out = rewrite_class_route(&routes, RequestClass::Compaction, |cur| {
            let mut v = vec!["local:a".parse().unwrap()];
            v.extend_from_slice(cur);
            v
        })
        .unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].matcher.class, vec![RequestClass::Compaction]);
        assert_eq!(out[1], routes[0]);
        assert!(
            rewrite_class_route(&routes, RequestClass::Compaction, <[Target]>::to_vec).is_none()
        );
        assert!(rewrite_class_route(&routes, RequestClass::Compaction, |_| vec![]).is_none());
    }

    #[test]
    fn unparsable_file_gives_no_proposals() {
        let traces = many(
            20,
            RequestClass::Compaction,
            "claude:sonnet",
            Some("pin"),
            Verdict::Ok,
        );
        assert!(propose_at(&traces, &[], &shadows(), "[nope", &cfg(), NOW).is_empty());
    }

    #[test]
    fn unified_diff_has_hunks_with_context() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let new = "a\nb\nc\nd\nE\nf\ng\nh\ni\nj\nk\n";
        let d = unified_diff(old, new);
        assert_eq!(
            d,
            "--- current\n+++ proposed\n@@ -2,9 +2,10 @@\n b\n c\n d\n-e\n+E\n f\n g\n h\n i\n j\n+k\n"
        );
        let far = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n";
        let d = unified_diff(
            far,
            &far.replace("2\n", "two\n").replace("11\n", "eleven\n"),
        );
        assert_eq!(d.matches("@@ -").count(), 2, "{d}");
        assert!(d.contains("@@ -1,5 +1,5 @@"), "{d}");
        assert!(d.contains("@@ -8,5 +8,5 @@"), "{d}");
        assert_eq!(unified_diff("x\n", "x\n"), "");
        assert_eq!(
            unified_diff("", "x\n"),
            "--- current\n+++ proposed\n@@ -0,0 +1,1 @@\n+x\n"
        );
    }

    fn proposal(id: &str, created_ms: i64, base: &str) -> Proposal {
        Proposal {
            id: id.into(),
            created_ms,
            title: "t".into(),
            rationale: "r".into(),
            evidence: vec!["a".into()],
            target_file: ProposalTarget::User,
            diff: String::new(),
            new_toml: String::new(),
            base_hash: toml_hash(base),
            state: ProposalState::Open,
        }
    }

    #[test]
    fn store_saves_lists_gets_and_sets_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProposalStore::new(dir.path().join("proposals"));
        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.get("p-1").unwrap(), None);
        store.save(&proposal("p-1", 1, FILE)).unwrap();
        store.save(&proposal("p-2", 2, FILE)).unwrap();
        let ids: Vec<String> = store.list().unwrap().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["p-2", "p-1"]);
        let p = store.set_state("p-1", ProposalState::Rejected).unwrap();
        assert_eq!(p.state, ProposalState::Rejected);
        assert_eq!(
            store.get("p-1").unwrap().unwrap().state,
            ProposalState::Rejected
        );
        assert!(store.set_state("p-9", ProposalState::Approved).is_err());
        let mode = std::fs::metadata(dir.path().join("proposals").join("p-1.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn store_rejects_ids_that_are_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProposalStore::new(dir.path());
        assert!(store.get("../etc/passwd").is_err());
        assert!(store.get("").is_err());
        assert!(store.save(&proposal("a/b", 1, FILE)).is_err());
    }

    #[test]
    fn proposals_built_from_an_older_file_become_stale() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProposalStore::new(dir.path());
        store.save(&proposal("p-1", 1, FILE)).unwrap();
        let mut repo = proposal("p-2", 2, FILE);
        repo.target_file = ProposalTarget::Repo;
        store.save(&repo).unwrap();
        let mut done = proposal("p-3", 3, FILE);
        done.state = ProposalState::Approved;
        store.save(&done).unwrap();

        assert!(
            store
                .mark_stale(ProposalTarget::User, FILE)
                .unwrap()
                .is_empty()
        );
        let edited = format!("{FILE}\n# edited\n");
        assert!(proposal("p-1", 1, FILE).is_stale_against(&edited));
        assert_eq!(
            store.mark_stale(ProposalTarget::User, &edited).unwrap(),
            ["p-1"]
        );
        assert_eq!(
            store.get("p-1").unwrap().unwrap().state,
            ProposalState::Stale
        );
        assert_eq!(
            store.get("p-2").unwrap().unwrap().state,
            ProposalState::Open
        );
        assert_eq!(
            store.get("p-3").unwrap().unwrap().state,
            ProposalState::Approved
        );
    }
}
