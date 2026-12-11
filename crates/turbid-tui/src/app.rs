//! Pure TUI state. Nothing here does I/O: [`crate::run`] feeds it daemon events and keys,
//! and acts on the [`Action`] a key returns.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use turbid_core::protocol::{Event, IncidentSummary, StatusReport, TraceRecord, Verdict};

/// How many traces the TUI keeps in memory.
pub const TRACE_CAP: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Overview,
    Traffic,
}

/// What [`crate::run`] should do after a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    /// Stop sending work to local models (`features.local_agents = false`, live layer).
    Pause,
    /// Undo [`Action::Pause`].
    Resume,
    /// Fetch status and traces again now.
    Refresh,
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
            Event::ProbeFinished(_) | Event::ProposalCreated(_) => {}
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
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if self.filter_editing {
            self.edit_filter(key.code);
            return Action::None;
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
            KeyCode::Tab | KeyCode::BackTab => {
                self.screen = match self.screen {
                    Screen::Overview => Screen::Traffic,
                    Screen::Traffic => Screen::Overview,
                }
            }
            KeyCode::Char('?') => self.show_help = true,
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
            _ => {}
        }
        Action::None
    }

    fn traffic_key(&mut self, code: KeyCode) {
        let last = self.visible_traces().len().saturating_sub(1);
        match code {
            KeyCode::Char('/') => self.filter_editing = true,
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::PageDown => self.selected = (self.selected + 10).min(last),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(10),
            KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') => self.selected = last,
            _ => {}
        }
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
    use turbid_core::types::RequestClass;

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
}
