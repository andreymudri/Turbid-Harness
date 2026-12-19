//! Pure TUI state. Nothing here does I/O: [`crate::run`] feeds it daemon events and keys,
//! and acts on the [`Action`] a key returns.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use turbid_core::claude_plugins::{ClaudePlugin, Inventory, PluginList};
use turbid_core::config::ClaudePluginsConfig;
use turbid_core::incident::{Incident, IncidentKind, IncidentState};
use turbid_core::probe::Scorecard;
use turbid_core::protocol::{
    Event, IncidentSummary, ShadowRun, StatusReport, TraceRecord, Verdict,
};
use turbid_core::tuner::{Proposal, ProposalState};
use turbid_core::types::{RequestClass, Target, TargetKind};

/// How many lines PageUp and PageDown scroll the incident detail.
pub const DETAIL_PAGE: u16 = 10;

/// How many traces the TUI keeps in memory.
pub const TRACE_CAP: usize = 500;

/// The classes the admission suite probes, in the order the Probes screen shows them.
pub const PROBE_CLASSES: [RequestClass; 3] = [
    RequestClass::Auxiliary,
    RequestClass::Compaction,
    RequestClass::Subagent,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Overview,
    Traffic,
    Probes,
    Proposals,
    Incidents,
    Plugins,
}

impl Screen {
    const ORDER: [Screen; 6] = [
        Screen::Overview,
        Screen::Traffic,
        Screen::Probes,
        Screen::Proposals,
        Screen::Incidents,
        Screen::Plugins,
    ];

    fn step(self, forward: bool) -> Screen {
        let i = Self::ORDER.iter().position(|s| *s == self).unwrap_or(0);
        let n = Self::ORDER.len();
        Self::ORDER[if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        }]
    }
}

/// A decision on a proposal waiting for `y`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    pub id: String,
    pub approve: bool,
}

/// What [`crate::run`] should do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    /// Stop sending work to local models (`features.local_agents = false`, live layer).
    Pause,
    /// Undo [`Action::Pause`].
    Resume,
    /// Fetch status and traces again now.
    Refresh,
    /// Run the admission suite against this target (`Probe` RPC).
    Probe(Target),
    /// Approve or reject a proposal (`DecideProposal` RPC), after the user confirmed.
    DecideProposal {
        id: String,
        approve: bool,
    },
    /// Set this incident's state to `dismissed` (`SetIncidentState` RPC), after the user
    /// confirmed.
    DismissIncident(String),
    /// Put a Claude Code plugin on a `[claude_plugins]` list of the user config, or take it
    /// off. No daemon call: `turbid run` reads it at the next start.
    SetPlugin {
        list: PluginList,
        name: String,
        present: bool,
    },
}

/// The latest `Escalated` event: a session's class moved from a local model to Claude.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Escalation {
    pub session: Option<String>,
    pub class: RequestClass,
    pub from: Target,
    pub to: Target,
    pub reason: String,
}

/// Figures for the "Today" panel, from the traces this TUI has seen since local midnight.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Totals {
    pub requests: u64,
    /// Requests a local model answered (`ok` or `repaired`).
    pub kept_local: u64,
    /// Input plus output tokens of the requests kept local.
    pub tokens_local: u64,
    pub cost_avoided_usd: f64,
}

impl Totals {
    fn add(&mut self, t: &TraceRecord) {
        self.requests += 1;
        if is_kept_local(t) {
            self.kept_local += 1;
            self.tokens_local += u64::from(t.tokens_in) + u64::from(t.tokens_out);
            self.cost_avoided_usd += t.cost_avoided_usd;
        }
    }
}

/// A trace whose answer came from a local model.
pub fn is_kept_local(t: &TraceRecord) -> bool {
    t.target.starts_with("local:") && matches!(t.verdict, Verdict::Ok | Verdict::Repaired)
}

#[derive(Debug, Clone, Default)]
pub struct App {
    pub screen: Screen,
    /// `None` while no daemon answers; the view then shows onboarding.
    pub status: Option<StatusReport>,
    /// Newest first, at most [`TRACE_CAP`].
    pub traces: VecDeque<TraceRecord>,
    pub totals: Totals,
    /// Index into [`App::visible_traces`] on the Traffic screen.
    pub selected: usize,
    /// Case-insensitive text every visible trace must contain (in any column).
    pub filter: String,
    /// Typing into the filter after `/`.
    pub filter_editing: bool,
    pub show_help: bool,
    /// One-sentence failure to show in red until the next successful action.
    pub error: Option<String>,
    pub compact: bool,
    pub no_color: bool,
    /// Control socket path, shown on the onboarding screen.
    pub socket: String,
    /// Whether the user config file exists, when known; drives the `turbid init` step.
    pub config_present: Option<bool>,
    /// Local time offset from UTC, for clock times.
    pub utc_offset_s: i32,
    /// Unix ms of local midnight; traces before it do not count in [`App::totals`].
    pub day_start_ms: i64,
    pub last_incident: Option<IncidentSummary>,
    /// Today's quality gates, `"<tasks> · <n>% first try"`; `None` when the gates left no
    /// event today.
    pub gates: Option<String>,
    /// The gates' `events.jsonl`, read on each refresh.
    pub gates_events: Option<std::path::PathBuf>,
    /// Latest scorecard of each target.
    pub scorecards: Vec<Scorecard>,
    /// Index into [`App::probe_targets`] on the Probes screen.
    pub probe_selected: usize,
    /// Targets with a probe run in flight.
    pub probing: Vec<Target>,
    /// Newest first.
    pub proposals: Vec<Proposal>,
    /// Index into [`App::proposals`] on the Proposals screen.
    pub proposal_selected: usize,
    /// A decision waiting for `y`.
    pub confirm: Option<Confirm>,
    /// Unix ms of the last tick, for ages on the Probes and Proposals screens.
    pub now_ms: i64,
    /// Newest (by last seen) first.
    pub incidents: Vec<Incident>,
    /// Index into [`App::incidents`] on the Incidents screen.
    pub incident_selected: usize,
    /// First line of the incident detail shown (PageUp / PageDown).
    pub incident_scroll: u16,
    /// An incident id whose dismissal waits for `y`.
    pub confirm_dismiss: Option<String>,
    /// The `turbid improve` command `i` shows until the next key. The TUI never runs it.
    pub improve_hint: Option<String>,
    /// Newest first.
    pub shadow_runs: Vec<ShadowRun>,
    pub last_escalation: Option<Escalation>,
    /// Claude Code plugins on this machine, read from disk (no daemon needed).
    pub plugins: Inventory,
    /// `[claude_plugins]` as the user config sets it.
    pub plugin_config: ClaudePluginsConfig,
    /// Index into [`Inventory::plugins`] on the Plugins screen.
    pub plugin_selected: usize,
    /// The local window to measure plugins against: the smallest configured `context` of
    /// an enabled local backend.
    pub local_window: Option<u32>,
}

impl App {
    pub fn new(no_color: bool) -> Self {
        Self {
            no_color,
            ..Self::default()
        }
    }

    /// Replace the status; `None` means the daemon went away.
    pub fn set_status(&mut self, status: Option<StatusReport>) {
        self.status = status;
    }

    /// Replace all traces (newest first), for example after `recent_traces` on connect.
    pub fn set_traces(&mut self, traces: Vec<TraceRecord>) {
        self.traces = traces.into_iter().take(TRACE_CAP).collect();
        self.recount();
        self.clamp_selection();
    }

    /// Set local midnight; recounts the totals when the day changed.
    pub fn set_day_start(&mut self, day_start_ms: i64) {
        if day_start_ms != self.day_start_ms {
            self.day_start_ms = day_start_ms;
            self.recount();
        }
    }

    fn recount(&mut self) {
        let mut totals = Totals::default();
        for t in self.traces.iter().filter(|t| t.ts_ms >= self.day_start_ms) {
            totals.add(t);
        }
        self.totals = totals;
    }

    /// Replace the scorecards (the `Scorecards` RPC answer).
    pub fn set_scorecards(&mut self, cards: Vec<Scorecard>) {
        self.scorecards = Vec::new();
        for card in cards {
            self.upsert_scorecard(card);
        }
    }

    /// Keep `card` as its target's latest scorecard, unless a newer one is already held.
    pub fn upsert_scorecard(&mut self, card: Scorecard) {
        self.probing.retain(|t| *t != card.target);
        match self.scorecards.iter_mut().find(|c| c.target == card.target) {
            Some(slot) if slot.ts_ms <= card.ts_ms => *slot = card,
            Some(_) => {}
            None => self.scorecards.push(card),
        }
        self.clamp_probe_selection();
    }

    /// Every target the Probes screen lists: local backends from the status first, then
    /// any other target with a scorecard, each with its latest scorecard.
    pub fn probe_targets(&self) -> Vec<(Target, Option<&Scorecard>)> {
        let mut targets: Vec<Target> = self
            .status
            .iter()
            .flat_map(|s| &s.backends)
            .map(|b| Target {
                kind: TargetKind::Local,
                name: b.name.clone(),
            })
            .collect();
        for card in &self.scorecards {
            if !targets.contains(&card.target) {
                targets.push(card.target.clone());
            }
        }
        targets
            .into_iter()
            .map(|t| {
                let card = self.scorecards.iter().find(|c| c.target == t);
                (t, card)
            })
            .collect()
    }

    /// The target the Probes screen has selected.
    pub fn selected_probe_target(&self) -> Option<(Target, Option<&Scorecard>)> {
        self.probe_targets().into_iter().nth(self.probe_selected)
    }

    pub fn probe_started(&mut self, target: Target) {
        if !self.probing.contains(&target) {
            self.probing.push(target);
        }
    }

    pub fn probe_failed(&mut self, target: &Target, message: String) {
        self.probing.retain(|t| t != target);
        self.error = Some(format!(
            "could not probe {target}: {message}; press r to retry"
        ));
    }

    pub fn is_probing(&self, target: &Target) -> bool {
        self.probing.contains(target)
    }

    fn clamp_probe_selection(&mut self) {
        let n = self.probe_targets().len();
        self.probe_selected = self.probe_selected.min(n.saturating_sub(1));
    }

    /// Replace the proposals (the `Proposals` RPC answer, newest first).
    pub fn set_proposals(&mut self, proposals: Vec<Proposal>) {
        self.proposals = proposals;
        self.clamp_proposal_selection();
    }

    /// Replace the proposal with the same id, or add it as the newest.
    pub fn upsert_proposal(&mut self, proposal: Proposal) {
        match self.proposals.iter_mut().find(|p| p.id == proposal.id) {
            Some(slot) => *slot = proposal,
            None => {
                self.proposals.insert(0, proposal);
                if self.screen == Screen::Proposals && self.proposals.len() > 1 {
                    self.proposal_selected += 1;
                }
            }
        }
        self.clamp_proposal_selection();
    }

    /// The proposal the Proposals screen has selected.
    pub fn selected_proposal(&self) -> Option<&Proposal> {
        self.proposals.get(self.proposal_selected)
    }

    fn clamp_proposal_selection(&mut self) {
        let n = self.proposals.len();
        self.proposal_selected = self.proposal_selected.min(n.saturating_sub(1));
    }

    /// Replace the incidents (the `Incidents` RPC answer).
    pub fn set_incidents(&mut self, incidents: Vec<Incident>) {
        let keep = self.selected_incident().map(|i| i.id.clone());
        self.incidents = incidents;
        self.sort_incidents(keep);
    }

    /// Replace the incident with the same id, or add it.
    pub fn upsert_incident(&mut self, incident: Incident) {
        let keep = self.selected_incident().map(|i| i.id.clone());
        match self.incidents.iter_mut().find(|i| i.id == incident.id) {
            Some(slot) => *slot = incident,
            None => self.incidents.insert(0, incident),
        }
        self.sort_incidents(keep);
    }

    /// Newest last-seen first, keeping `keep` selected when it is still there.
    fn sort_incidents(&mut self, keep: Option<String>) {
        self.incidents
            .sort_by_key(|b| std::cmp::Reverse(b.last_seen_ms));
        if let Some(id) = keep
            && let Some(i) = self.incidents.iter().position(|x| x.id == id)
        {
            self.incident_selected = i;
        }
        let n = self.incidents.len();
        self.incident_selected = self.incident_selected.min(n.saturating_sub(1));
    }

    /// The incident the Incidents screen has selected.
    pub fn selected_incident(&self) -> Option<&Incident> {
        self.incidents.get(self.incident_selected)
    }

    /// Replace the shadow runs (the `ShadowRuns` RPC answer, newest first).
    pub fn set_shadow_runs(&mut self, runs: Vec<ShadowRun>) {
        self.shadow_runs = runs;
    }

    /// Replace the run with the same id, or add it as the newest.
    pub fn upsert_shadow_run(&mut self, run: ShadowRun) {
        match self.shadow_runs.iter_mut().find(|r| r.id == run.id) {
            Some(slot) => *slot = run,
            None => self.shadow_runs.insert(0, run),
        }
    }

    /// The shadow run whose id `p` lists as evidence, when this TUI has it.
    pub fn shadow_run_cited_by(&self, p: &Proposal) -> Option<&ShadowRun> {
        if !cites_shadow_run(p) {
            return None;
        }
        self.shadow_runs.iter().find(|r| p.evidence.contains(&r.id))
    }

    /// Whether the user paused local work (`p`).
    pub fn local_paused(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|s| !s.features.local_agents)
    }

    /// Apply one daemon event.
    pub fn on_event(&mut self, event: Event) {
        match event {
            Event::Trace(t) => self.push_trace(t),
            Event::Backend(b) => {
                if let Some(status) = self.status.as_mut() {
                    match status.backends.iter_mut().find(|x| x.name == b.name) {
                        Some(slot) => *slot = b,
                        None => status.backends.push(b),
                    }
                }
            }
            Event::GpuPaused { reason } => {
                if let Some(status) = self.status.as_mut() {
                    status.gpu_paused = Some(reason);
                }
            }
            Event::GpuResumed => {
                if let Some(status) = self.status.as_mut() {
                    status.gpu_paused = None;
                }
            }
            Event::Incident(i) => self.last_incident = Some(i),
            // The caller refetches the status; nothing to change locally.
            Event::ConfigChanged => {}
            Event::ProbeFinished(card) => self.upsert_scorecard(card),
            Event::ProposalCreated(p) => self.upsert_proposal(p),
            Event::IncidentRecorded { incident } => self.upsert_incident(incident),
            Event::Escalated {
                session,
                class,
                from,
                to,
                reason,
            } => {
                self.last_escalation = Some(Escalation {
                    session,
                    class,
                    from,
                    to,
                    reason,
                });
            }
            Event::ShadowFinished(run) => self.upsert_shadow_run(run),
        }
    }

    fn push_trace(&mut self, t: TraceRecord) {
        // A trace can arrive both in the snapshot and on the stream right after connecting.
        if self.traces.iter().any(|x| x.id == t.id) {
            return;
        }
        let shown = self.matches(&t);
        if t.ts_ms >= self.day_start_ms {
            self.totals.add(&t);
        }
        self.traces.push_front(t);
        self.traces.truncate(TRACE_CAP);
        // Keep the same row selected while new traces arrive above it.
        if shown && self.selected > 0 {
            self.selected += 1;
        }
        self.clamp_selection();
    }

    fn matches(&self, t: &TraceRecord) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let needle = self.filter.to_lowercase();
        let verdict = verdict_label(t.verdict);
        let class = serde_json::to_value(t.class)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        [
            Some(t.target.as_str()),
            t.origin.as_deref(),
            Some(verdict),
            Some(class.as_str()),
            Some(t.reason.as_str()),
            t.rule.as_deref(),
            t.agent_type.as_deref(),
            t.session.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|field| field.to_lowercase().contains(&needle))
    }

    /// Traces shown on the Traffic screen, newest first.
    pub fn visible_traces(&self) -> Vec<&TraceRecord> {
        self.traces.iter().filter(|t| self.matches(t)).collect()
    }

    /// The trace the "why" panel explains.
    pub fn selected_trace(&self) -> Option<&TraceRecord> {
        self.visible_traces().get(self.selected).copied()
    }

    fn clamp_selection(&mut self) {
        let n = self.visible_traces().len();
        self.selected = self.selected.min(n.saturating_sub(1));
    }

    /// Handle one key and say what the caller must do.
    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        // F2 closes the screens when the chat opened them with F2.
        if key.code == KeyCode::F(2)
            || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
        {
            return Action::Quit;
        }
        // The improve command stays on screen until the next key.
        self.improve_hint = None;
        if self.filter_editing {
            self.edit_filter(key.code);
            return Action::None;
        }
        if let Some(id) = self.confirm_dismiss.take() {
            // `y` confirms; any other key (even `q`) only cancels.
            return if key.code == KeyCode::Char('y') {
                Action::DismissIncident(id)
            } else {
                Action::None
            };
        }
        if let Some(confirm) = self.confirm.take() {
            // `y` confirms; any other key (even `q`) only cancels.
            return if key.code == KeyCode::Char('y') {
                Action::DecideProposal {
                    id: confirm.id,
                    approve: confirm.approve,
                }
            } else {
                Action::None
            };
        }
        if self.show_help {
            // Any key closes help; `q` still quits.
            self.show_help = false;
            return if key.code == KeyCode::Char('q') {
                Action::Quit
            } else {
                Action::None
            };
        }
        match key.code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('1') => self.screen = Screen::Overview,
            KeyCode::Char('2') => self.screen = Screen::Traffic,
            KeyCode::Char('3') => self.screen = Screen::Probes,
            KeyCode::Char('4') => self.screen = Screen::Proposals,
            KeyCode::Char('5') => self.screen = Screen::Incidents,
            KeyCode::Char('6') => self.screen = Screen::Plugins,
            KeyCode::Tab => self.screen = self.screen.step(true),
            KeyCode::BackTab => self.screen = self.screen.step(false),
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('r') if self.screen == Screen::Probes => return self.probe_key(),
            KeyCode::Char('r') => {
                self.error = None;
                return Action::Refresh;
            }
            KeyCode::Char('p') => {
                return match &self.status {
                    None => Action::None,
                    Some(_) if self.local_paused() => Action::Resume,
                    Some(_) => Action::Pause,
                };
            }
            KeyCode::Esc => self.error = None,
            _ if self.screen == Screen::Traffic => self.traffic_key(key.code),
            _ if self.screen == Screen::Probes => {
                let last = self.probe_targets().len().saturating_sub(1);
                self.probe_selected = move_selection(self.probe_selected, last, key.code);
            }
            KeyCode::Char(c @ ('a' | 'x')) if self.screen == Screen::Proposals => {
                self.decide_key(c == 'a');
            }
            _ if self.screen == Screen::Proposals => {
                let last = self.proposals.len().saturating_sub(1);
                self.proposal_selected = move_selection(self.proposal_selected, last, key.code);
            }
            _ if self.screen == Screen::Incidents => self.incidents_key(key.code),
            _ if self.screen == Screen::Plugins => return self.plugins_key(key.code),
            _ => {}
        }
        Action::None
    }

    /// The plugin under the cursor on the Plugins screen.
    pub fn selected_plugin(&self) -> Option<&ClaudePlugin> {
        self.plugins.plugins.get(self.plugin_selected)
    }

    /// Replace the plugin inventory and config, keeping the cursor on the same plugin.
    pub fn set_plugins(&mut self, inv: Inventory, config: ClaudePluginsConfig) {
        let keep = self.selected_plugin().map(ClaudePlugin::id);
        self.plugins = inv;
        self.plugin_config = config;
        self.plugin_selected = keep
            .and_then(|id| self.plugins.plugins.iter().position(|p| p.id() == id))
            .unwrap_or(self.plugin_selected)
            .min(self.plugins.plugins.len().saturating_sub(1));
    }

    /// Keys of the Plugins screen: `l` local, `c` Claude, `m` local MCP toggle the selected
    /// plugin; the rest move the selection.
    fn plugins_key(&mut self, code: KeyCode) -> Action {
        let list = match code {
            KeyCode::Char('l') => PluginList::LocalOff,
            KeyCode::Char('c') => PluginList::ClaudeOff,
            KeyCode::Char('m') => PluginList::LocalMcp,
            _ => {
                let last = self.plugins.plugins.len().saturating_sub(1);
                self.plugin_selected = move_selection(self.plugin_selected, last, code);
                return Action::None;
            }
        };
        let Some(p) = self.selected_plugin() else {
            return Action::None;
        };
        if list == PluginList::LocalMcp && p.mcp.is_empty() {
            self.error = Some(format!("{} has no MCP server", p.name));
            return Action::None;
        }
        let action = Action::SetPlugin {
            list,
            name: p.id(),
            present: !list.contains(&self.plugin_config, p, &self.plugins),
        };
        self.error = None;
        action
    }

    /// `r` on the Probes screen: re-probe the selected target unless a run is in flight.
    fn probe_key(&mut self) -> Action {
        match self.selected_probe_target() {
            Some((target, _)) if !self.is_probing(&target) => {
                self.error = None;
                Action::Probe(target)
            }
            _ => Action::None,
        }
    }

    /// `a` / `x` on the Proposals screen: ask for confirmation of an open proposal.
    fn decide_key(&mut self, approve: bool) {
        let Some((id, state)) = self.selected_proposal().map(|p| (p.id.clone(), p.state)) else {
            return;
        };
        if state == ProposalState::Open {
            self.error = None;
            self.confirm = Some(Confirm { id, approve });
        } else {
            self.error = Some(format!(
                "proposal {id} is {}; only open proposals can be approved or rejected",
                proposal_state_label(state)
            ));
        }
    }

    /// Keys of the Incidents screen: `d` dismiss (after `y`), `i` show the improve command,
    /// PageUp / PageDown scroll the detail, the rest move the selection.
    fn incidents_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('d') => self.dismiss_key(),
            KeyCode::Char('i') => {
                self.improve_hint = self
                    .selected_incident()
                    .map(|i| format!("turbid improve {}", i.id));
            }
            KeyCode::PageDown => {
                self.incident_scroll = self.incident_scroll.saturating_add(DETAIL_PAGE);
            }
            KeyCode::PageUp => {
                self.incident_scroll = self.incident_scroll.saturating_sub(DETAIL_PAGE);
            }
            _ => {
                let last = self.incidents.len().saturating_sub(1);
                let next = move_selection(self.incident_selected, last, code);
                if next != self.incident_selected {
                    self.incident_scroll = 0;
                }
                self.incident_selected = next;
            }
        }
    }

    /// `d` on the Incidents screen: ask for confirmation unless it is already closed.
    fn dismiss_key(&mut self) {
        let Some((id, state)) = self.selected_incident().map(|i| (i.id.clone(), i.state)) else {
            return;
        };
        if matches!(state, IncidentState::Open | IncidentState::Drafted) {
            self.error = None;
            self.confirm_dismiss = Some(id);
        } else {
            self.error = Some(format!(
                "incident {id} is {}; only open or drafted incidents can be dismissed",
                incident_state_label(state)
            ));
        }
    }

    fn traffic_key(&mut self, code: KeyCode) {
        if code == KeyCode::Char('/') {
            self.filter_editing = true;
            return;
        }
        let last = self.visible_traces().len().saturating_sub(1);
        self.selected = move_selection(self.selected, last, code);
    }

    fn edit_filter(&mut self, code: KeyCode) {
        match code {
            KeyCode::Enter => self.filter_editing = false,
            KeyCode::Esc => {
                self.filter.clear();
                self.filter_editing = false;
            }
            KeyCode::Backspace => {
                self.filter.pop();
            }
            KeyCode::Char(c) => self.filter.push(c),
            _ => {}
        }
        self.selected = 0;
        self.clamp_selection();
    }
}

/// The list selection after a navigation key; other keys leave it as is.
fn move_selection(selected: usize, last: usize, code: KeyCode) -> usize {
    match code {
        KeyCode::Down | KeyCode::Char('j') => (selected + 1).min(last),
        KeyCode::Up | KeyCode::Char('k') => selected.saturating_sub(1),
        KeyCode::PageDown => (selected + 10).min(last),
        KeyCode::PageUp => selected.saturating_sub(10),
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => last,
        _ => selected,
    }
}

/// Short lowercase name of a proposal state.
pub fn proposal_state_label(s: ProposalState) -> &'static str {
    match s {
        ProposalState::Open => "open",
        ProposalState::Approved => "approved",
        ProposalState::Rejected => "rejected",
        ProposalState::Stale => "stale",
    }
}

/// Short lowercase name of an incident state.
pub fn incident_state_label(s: IncidentState) -> &'static str {
    match s {
        IncidentState::Open => "open",
        IncidentState::Drafted => "drafted",
        IncidentState::Fixed => "fixed",
        IncidentState::Dismissed => "dismissed",
    }
}

/// Short snake_case name of an incident kind, as the CLI and the files spell it.
pub fn incident_kind_label(k: IncidentKind) -> &'static str {
    match k {
        IncidentKind::UnknownField => "unknown_field",
        IncidentKind::UnparsedEvent => "unparsed_event",
        IncidentKind::BackendError => "backend_error",
        IncidentKind::Panic => "panic",
        IncidentKind::VaultError => "vault_error",
        IncidentKind::GuardFailure => "guard_failure",
        IncidentKind::UnhandledError => "unhandled_error",
        // A local server cut a prompt to its served context.
        IncidentKind::ContextTruncated => "context_truncated",
        IncidentKind::GateForcedRelease => "gate_forced_release",
    }
}

/// Whether a proposal's rationale cites a shadow replay as its evidence.
pub fn cites_shadow_run(p: &Proposal) -> bool {
    p.rationale.to_lowercase().contains("shadow replay")
}

/// Short lowercase name of a verdict, as shown and filtered on.
pub fn verdict_label(v: Verdict) -> &'static str {
    match v {
        Verdict::Ok => "ok",
        Verdict::Repaired => "repaired",
        Verdict::Failed => "failed",
        Verdict::Escalated => "escalated",
        Verdict::Paused => "paused",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbid_core::config::{AuthMode, Features, Mode};
    use turbid_core::incident::{Incident, IncidentKind, IncidentState, Versions};
    use turbid_core::probe::{ProbeResult, Scorecard};
    use turbid_core::protocol::ShadowRun;
    use turbid_core::tuner::{Proposal, ProposalState, ProposalTarget};
    use turbid_core::types::{RequestClass, Target};

    fn trace(n: i64, target: &str, verdict: Verdict) -> TraceRecord {
        TraceRecord {
            id: format!("t{n}"),
            ts_ms: 1_000 + n,
            session: None,
            class: RequestClass::Mcp,
            agent_type: None,
            origin: Some(
                if n % 2 == 0 {
                    "local_ask"
                } else {
                    "local_review"
                }
                .to_owned(),
            ),
            target: target.to_owned(),
            rule: None,
            reason: "requested by test".to_owned(),
            tokens_in: 100,
            tokens_out: 10,
            ttft_ms: None,
            duration_ms: 5,
            verdict,
            detail: None,
            escalated_to: None,
            cost_avoided_usd: 0.5,
            guard: None,
            signals: Default::default(),
        }
    }

    fn status() -> StatusReport {
        StatusReport {
            daemon_version: "0.1.0".into(),
            uptime_s: 1,
            mode: Mode::Auto,
            auth: AuthMode::Subscription,
            features: Features::default(),
            backends: vec![],
            gpu_paused: None,
            repo_file: None,
            proxy: None,
            pins: vec![],
            escalations: vec![],
            open_incidents: 0,
            inflight: 0,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn traces_are_capped_newest_first() {
        let mut app = App::new(false);
        for n in 0..(TRACE_CAP as i64 + 20) {
            app.on_event(Event::Trace(trace(n, "local:a", Verdict::Ok)));
        }
        assert_eq!(app.traces.len(), TRACE_CAP);
        assert_eq!(app.traces[0].id, format!("t{}", TRACE_CAP + 19));
        assert_eq!(app.totals.requests, TRACE_CAP as u64 + 20);
    }

    #[test]
    fn totals_count_only_local_answers_since_midnight() {
        let mut app = App::new(false);
        app.set_traces(vec![
            trace(3, "local:a", Verdict::Failed),
            trace(2, "local:a", Verdict::Repaired),
            trace(1, "claude:haiku", Verdict::Ok),
            trace(0, "local:a", Verdict::Ok),
        ]);
        assert_eq!(app.totals.requests, 4);
        assert_eq!(app.totals.kept_local, 2);
        assert_eq!(app.totals.tokens_local, 220);
        assert!((app.totals.cost_avoided_usd - 1.0).abs() < 1e-9);
        app.set_day_start(1_002);
        assert_eq!(app.totals.requests, 2);
        assert_eq!(app.totals.kept_local, 1);
    }

    #[test]
    fn keys_map_to_screens_and_actions() {
        let mut app = App::new(false);
        assert_eq!(app.on_key(key(KeyCode::Char('2'))), Action::None);
        assert_eq!(app.screen, Screen::Traffic);
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.screen, Screen::Overview);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.screen, Screen::Traffic);
        assert_eq!(app.on_key(key(KeyCode::Char('r'))), Action::Refresh);
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::Quit);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.on_key(ctrl_c), Action::Quit);
        assert_eq!(app.on_key(key(KeyCode::F(2))), Action::Quit);
    }

    #[test]
    fn pause_toggles_with_local_agents() {
        let mut app = App::new(false);
        assert_eq!(
            app.on_key(key(KeyCode::Char('p'))),
            Action::None,
            "no daemon"
        );
        app.set_status(Some(status()));
        assert_eq!(app.on_key(key(KeyCode::Char('p'))), Action::Pause);
        let mut s = status();
        s.features.local_agents = false;
        app.set_status(Some(s));
        assert!(app.local_paused());
        assert_eq!(app.on_key(key(KeyCode::Char('p'))), Action::Resume);
    }

    #[test]
    fn help_closes_on_any_key() {
        let mut app = App::new(false);
        app.on_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        assert_eq!(app.on_key(key(KeyCode::Char('2'))), Action::None);
        assert!(!app.show_help);
        assert_eq!(app.screen, Screen::Overview, "the closing key is swallowed");
        app.on_key(key(KeyCode::Char('?')));
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::Quit);
    }

    #[test]
    fn filter_typing_does_not_trigger_keys() {
        let mut app = App::new(false);
        app.set_traces(
            (0..6)
                .rev()
                .map(|n| trace(n, "local:a", Verdict::Ok))
                .collect(),
        );
        app.on_key(key(KeyCode::Char('2')));
        app.on_key(key(KeyCode::Char('/')));
        for c in "review".chars() {
            assert_eq!(app.on_key(key(KeyCode::Char(c))), Action::None);
        }
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::None);
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.filter, "review");
        assert_eq!(app.visible_traces().len(), 3);
        app.on_key(key(KeyCode::Char('/')));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.filter, "");
        assert_eq!(app.visible_traces().len(), 6);
    }

    #[test]
    fn selection_is_clamped_and_follows_new_traces() {
        let mut app = App::new(false);
        app.set_traces(
            (0..3)
                .rev()
                .map(|n| trace(n, "local:a", Verdict::Ok))
                .collect(),
        );
        app.on_key(key(KeyCode::Char('2')));
        for _ in 0..10 {
            app.on_key(key(KeyCode::Down));
        }
        assert_eq!(app.selected, 2);
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.selected_trace().map(|t| t.id.as_str()), Some("t1"));
        app.on_event(Event::Trace(trace(9, "local:a", Verdict::Ok)));
        assert_eq!(app.selected_trace().map(|t| t.id.as_str()), Some("t1"));
        app.on_event(Event::Trace(trace(9, "local:a", Verdict::Ok)));
        assert_eq!(app.traces.len(), 4, "a duplicate id is dropped");
        assert_eq!(app.totals.requests, 4);
        app.on_key(key(KeyCode::Home));
        assert_eq!(app.selected, 0);
    }

    fn card(target: &str, passed: &[RequestClass], ts_ms: i64) -> Scorecard {
        let target: Target = target.parse().unwrap();
        let results = PROBE_CLASSES
            .iter()
            .map(|c| ProbeResult {
                name: format!("{c:?}").to_lowercase(),
                class: *c,
                passed: passed.contains(c),
                detail: String::new(),
                ms: 10,
            })
            .collect();
        Scorecard {
            target,
            model: Some("qwen3:8b".into()),
            ts_ms,
            results,
            passed_classes: passed.to_vec(),
        }
    }

    fn proposal(id: &str, state: ProposalState) -> Proposal {
        Proposal {
            id: id.into(),
            created_ms: 1_000,
            title: format!("proposal {id}"),
            rationale: "because".into(),
            evidence: vec!["t1".into()],
            target_file: ProposalTarget::User,
            diff: "+x = 1\n".into(),
            new_toml: "x = 1\n".into(),
            base_hash: String::new(),
            state,
        }
    }

    fn backend(name: &str) -> turbid_core::protocol::BackendStatus {
        turbid_core::protocol::BackendStatus {
            name: name.into(),
            kind: turbid_core::config::BackendKind::Ollama,
            healthy: true,
            enabled: true,
            model: None,
            context: None,
            slots: 1,
            busy: 0,
            queued: 0,
            detail: None,
            tunnel: None,
            remote: false,
        }
    }

    #[test]
    fn probe_classes_are_the_suites_classes() {
        let mut classes: Vec<RequestClass> = Vec::new();
        for case in turbid_core::probe::suite() {
            if !classes.contains(&case.class) {
                classes.push(case.class);
            }
        }
        assert_eq!(classes, PROBE_CLASSES.to_vec());
    }

    #[test]
    fn screens_three_and_four_and_tab_cycle() {
        let mut app = App::new(false);
        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.screen, Screen::Probes);
        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.screen, Screen::Proposals);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.screen, Screen::Incidents, "screen 5 follows 4");
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.screen, Screen::Proposals);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.screen, Screen::Probes);
    }

    #[test]
    fn probe_targets_join_backends_and_scorecards() {
        let mut app = App::new(false);
        let mut s = status();
        s.backends = vec![backend("qwen8b"), backend("spark")];
        app.set_status(Some(s));
        app.set_scorecards(vec![
            card("claude:haiku", &[RequestClass::Auxiliary], 5),
            card("local:spark", &[], 7),
        ]);
        let targets: Vec<String> = app
            .probe_targets()
            .iter()
            .map(|(t, c)| format!("{t}={}", c.is_some()))
            .collect();
        assert_eq!(
            targets,
            vec![
                "local:qwen8b=false",
                "local:spark=true",
                "claude:haiku=true"
            ]
        );
    }

    #[test]
    fn r_on_probes_re_probes_the_selected_target() {
        let mut app = App::new(false);
        let mut s = status();
        s.backends = vec![backend("qwen8b"), backend("spark")];
        app.set_status(Some(s));
        assert_eq!(app.on_key(key(KeyCode::Char('r'))), Action::Refresh);
        app.on_key(key(KeyCode::Char('3')));
        app.on_key(key(KeyCode::Down));
        let spark: Target = "local:spark".parse().unwrap();
        assert_eq!(
            app.on_key(key(KeyCode::Char('r'))),
            Action::Probe(spark.clone())
        );
        app.probe_started(spark.clone());
        assert!(app.is_probing(&spark));
        assert_eq!(
            app.on_key(key(KeyCode::Char('r'))),
            Action::None,
            "one run per target at a time"
        );
        app.on_event(Event::ProbeFinished(card("local:spark", &[], 9)));
        assert!(!app.is_probing(&spark));
        assert_eq!(app.scorecards.len(), 1);
        app.on_event(Event::ProbeFinished(card(
            "local:spark",
            &[RequestClass::Auxiliary],
            10,
        )));
        assert_eq!(app.scorecards.len(), 1, "a newer card replaces the old one");
        assert_eq!(app.scorecards[0].ts_ms, 10);
        app.probe_started(spark.clone());
        app.probe_failed(&spark, "backend down".into());
        assert!(!app.is_probing(&spark));
        assert!(app.error.as_deref().unwrap().contains("backend down"));
    }

    #[test]
    fn approving_and_rejecting_need_a_confirmation() {
        let mut app = App::new(false);
        app.set_proposals(vec![
            proposal("p-1", ProposalState::Open),
            proposal("p-2", ProposalState::Stale),
        ]);
        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::None);
        assert_eq!(
            app.confirm,
            Some(Confirm {
                id: "p-1".into(),
                approve: true
            })
        );
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::None, "cancels");
        assert_eq!(app.confirm, None);
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::DecideProposal {
                id: "p-1".into(),
                approve: false
            }
        );
        assert_eq!(app.confirm, None);
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::DecideProposal {
                id: "p-1".into(),
                approve: true
            }
        );

        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected_proposal().map(|p| p.id.as_str()), Some("p-2"));
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::None);
        assert_eq!(app.confirm, None, "only open proposals can be decided");
        assert!(app.error.as_deref().unwrap().contains("stale"));
    }

    #[test]
    fn proposal_events_insert_and_replace() {
        let mut app = App::new(false);
        app.set_proposals(vec![proposal("p-1", ProposalState::Open)]);
        app.on_event(Event::ProposalCreated(proposal("p-2", ProposalState::Open)));
        assert_eq!(app.proposals[0].id, "p-2", "newest first");
        app.upsert_proposal(proposal("p-1", ProposalState::Approved));
        assert_eq!(app.proposals.len(), 2);
        assert_eq!(app.proposals[1].state, ProposalState::Approved);
    }

    #[test]
    fn events_update_status() {
        let mut app = App::new(false);
        app.set_status(Some(status()));
        app.on_event(Event::GpuPaused {
            reason: "steam".into(),
        });
        assert_eq!(
            app.status.as_ref().and_then(|s| s.gpu_paused.clone()),
            Some("steam".into())
        );
        app.on_event(Event::GpuResumed);
        assert_eq!(app.status.as_ref().and_then(|s| s.gpu_paused.clone()), None);
        app.on_event(Event::Incident(IncidentSummary {
            id: "i-1".into(),
            title: "backend_error".into(),
            count: 2,
        }));
        assert_eq!(app.last_incident.as_ref().map(|i| i.count), Some(2));
    }

    fn incident(id: &str, state: IncidentState, last_seen_ms: i64) -> Incident {
        Incident {
            id: id.into(),
            kind: IncidentKind::GuardFailure,
            signature: format!("sig-{id}"),
            title: format!("incident {id}"),
            first_seen_ms: 1,
            last_seen_ms,
            count: 1,
            versions: Versions::default(),
            fixture: None,
            state,
            trace_id: None,
        }
    }

    fn shadow_run(id: &str, ts_ms: i64) -> ShadowRun {
        ShadowRun {
            id: id.into(),
            target: "local:a".parse().unwrap(),
            class: RequestClass::Auxiliary,
            ts_ms,
            samples: 20,
            agreed: 19,
            agreement: 0.95,
            details: vec![],
        }
    }

    #[test]
    fn screen_five_is_incidents_and_tab_cycles_through_it() {
        let mut app = App::new(false);
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.screen, Screen::Incidents);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.screen, Screen::Plugins);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.screen, Screen::Overview);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.screen, Screen::Plugins);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.screen, Screen::Incidents);
    }

    fn plugin(name: &str, mcp: bool) -> ClaudePlugin {
        ClaudePlugin {
            name: name.into(),
            key_name: name.into(),
            origin: turbid_core::claude_plugins::Origin::Synced,
            version: None,
            description: None,
            root: std::path::PathBuf::from("/p"),
            enabled: true,
            skills: vec![],
            commands: vec![],
            agents: vec![],
            hook_events: vec![],
            mcp: if mcp {
                vec![turbid_core::claude_plugins::McpServer {
                    name: "s".into(),
                    config: serde_json::json!({"command": "x"}),
                }]
            } else {
                vec![]
            },
            notes: vec![],
        }
    }

    #[test]
    fn plugins_screen_keys_toggle_the_selected_plugin() {
        let mut app = App::new(false);
        app.on_key(key(KeyCode::Char('6')));
        assert_eq!(app.screen, Screen::Plugins);
        // Nothing to toggle yet.
        assert_eq!(app.on_key(key(KeyCode::Char('l'))), Action::None);
        let inv = Inventory {
            plugins: vec![plugin("a", false), plugin("b", true)],
            problems: vec![],
        };
        let config = ClaudePluginsConfig {
            local_off: vec!["b".into()],
            ..Default::default()
        };
        app.set_plugins(inv.clone(), config.clone());
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected_plugin().unwrap().name, "b");
        // b is left out locally, so `l` brings it back; `c` and `m` put it on their lists.
        assert_eq!(
            app.on_key(key(KeyCode::Char('l'))),
            Action::SetPlugin {
                list: PluginList::LocalOff,
                name: "b@synced".into(),
                present: false
            }
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('c'))),
            Action::SetPlugin {
                list: PluginList::ClaudeOff,
                name: "b@synced".into(),
                present: true
            }
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('m'))),
            Action::SetPlugin {
                list: PluginList::LocalMcp,
                name: "b@synced".into(),
                present: true
            }
        );
        // `a` has no MCP server: `m` explains instead of saving.
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.on_key(key(KeyCode::Char('m'))), Action::None);
        assert_eq!(app.error.as_deref(), Some("a has no MCP server"));
        // The next toggle that does something clears the message.
        assert_ne!(app.on_key(key(KeyCode::Char('l'))), Action::None);
        assert_eq!(app.error, None);
        // A reload keeps the cursor on the same plugin even when the order changes.
        app.on_key(key(KeyCode::Down));
        let mut swapped = inv;
        swapped.plugins.reverse();
        app.set_plugins(swapped.clone(), config.clone());
        assert_eq!(app.selected_plugin().unwrap().name, "b");
        // A shorter list after a reload keeps the cursor on a row that exists.
        app.on_key(key(KeyCode::Down));
        swapped.plugins.truncate(1);
        swapped.plugins[0].key_name = "c".into();
        swapped.plugins[0].name = "c".into();
        app.set_plugins(swapped, config);
        assert_eq!(app.plugin_selected, 0);
        assert_eq!(app.selected_plugin().unwrap().name, "c");
    }

    #[test]
    fn incident_events_upsert_newest_first_and_keep_the_selection() {
        let mut app = App::new(false);
        app.set_incidents(vec![
            incident("i-2", IncidentState::Open, 20),
            incident("i-1", IncidentState::Open, 10),
        ]);
        app.on_key(key(KeyCode::Char('5')));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected_incident().map(|i| i.id.as_str()), Some("i-1"));
        app.on_event(Event::IncidentRecorded {
            incident: incident("i-3", IncidentState::Open, 30),
        });
        assert_eq!(app.incidents[0].id, "i-3");
        assert_eq!(
            app.selected_incident().map(|i| i.id.as_str()),
            Some("i-1"),
            "the selection follows its incident"
        );
        let mut again = incident("i-1", IncidentState::Open, 40);
        again.count = 2;
        app.on_event(Event::IncidentRecorded { incident: again });
        assert_eq!(app.incidents.len(), 3, "a recurrence replaces, not adds");
        assert_eq!(app.incidents[0].id, "i-1", "a recurrence is the newest");
        assert_eq!(app.incidents[0].count, 2);
        assert_eq!(app.selected_incident().map(|i| i.id.as_str()), Some("i-1"));
    }

    #[test]
    fn d_asks_before_dismissing_and_only_y_confirms() {
        let mut app = App::new(false);
        app.set_incidents(vec![
            incident("i-1", IncidentState::Open, 20),
            incident("i-2", IncidentState::Dismissed, 10),
        ]);
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
        assert_eq!(app.confirm_dismiss.as_deref(), Some("i-1"));
        assert_eq!(
            app.on_key(key(KeyCode::Char('q'))),
            Action::None,
            "q cancels"
        );
        assert_eq!(app.confirm_dismiss, None);
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::DismissIncident("i-1".into())
        );
        assert_eq!(app.confirm_dismiss, None);

        app.on_key(key(KeyCode::Down));
        assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
        assert_eq!(app.confirm_dismiss, None);
        assert!(app.error.as_deref().unwrap().contains("dismissed"));
    }

    #[test]
    fn i_shows_the_improve_command_and_starts_nothing() {
        let mut app = App::new(false);
        app.set_incidents(vec![incident("i-1", IncidentState::Open, 20)]);
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.on_key(key(KeyCode::Char('i'))), Action::None);
        assert_eq!(app.improve_hint.as_deref(), Some("turbid improve i-1"));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.improve_hint, None, "the next key clears it");
        app.set_incidents(vec![]);
        app.on_key(key(KeyCode::Char('i')));
        assert_eq!(app.improve_hint, None, "nothing selected, nothing to show");
    }

    #[test]
    fn page_keys_scroll_the_incident_detail() {
        let mut app = App::new(false);
        app.set_incidents(vec![
            incident("i-2", IncidentState::Open, 20),
            incident("i-1", IncidentState::Open, 10),
        ]);
        app.on_key(key(KeyCode::Char('5')));
        app.on_key(key(KeyCode::PageDown));
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(app.incident_scroll, 2 * DETAIL_PAGE);
        app.on_key(key(KeyCode::PageUp));
        assert_eq!(app.incident_scroll, DETAIL_PAGE);
        assert_eq!(app.incident_selected, 0, "paging does not move the list");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.incident_scroll, 0, "a new selection starts at the top");
    }

    #[test]
    fn escalation_and_shadow_events_are_kept() {
        let mut app = App::new(false);
        app.set_status(Some(status()));
        app.on_event(Event::Escalated {
            session: Some("s1".into()),
            class: RequestClass::Subagent,
            from: "local:a".parse().unwrap(),
            to: "claude:sonnet".parse().unwrap(),
            reason: "guard: tool input failed its schema".into(),
        });
        let e = app.last_escalation.as_ref().unwrap();
        assert_eq!(e.session.as_deref(), Some("s1"));
        assert_eq!(e.to.to_string(), "claude:sonnet");
        app.set_shadow_runs(vec![shadow_run("s-1", 1)]);
        app.on_event(Event::ShadowFinished(shadow_run("s-2", 2)));
        app.on_event(Event::ShadowFinished(shadow_run("s-2", 2)));
        let ids: Vec<&str> = app.shadow_runs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["s-2", "s-1"]);
        assert_eq!(app.status, Some(status()));
    }

    #[test]
    fn a_proposal_citing_a_shadow_run_finds_it() {
        let mut app = App::new(false);
        app.set_shadow_runs(vec![shadow_run("s-1", 1), shadow_run("s-2", 2)]);
        let mut p = proposal("p-1", ProposalState::Open);
        assert!(!cites_shadow_run(&p));
        assert_eq!(app.shadow_run_cited_by(&p), None);
        p.rationale = "shadow replay matched Claude on 19 of 20 captured requests".into();
        p.evidence = vec!["t1".into(), "s-2".into()];
        assert!(cites_shadow_run(&p));
        assert_eq!(
            app.shadow_run_cited_by(&p).map(|r| r.id.as_str()),
            Some("s-2")
        );
    }
}
