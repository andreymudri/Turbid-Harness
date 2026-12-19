//! Drawing. [`draw`] renders the whole screen from an [`App`]; it reads no clock, file or
//! socket, so a given `App` and terminal size always draw the same frame.

use crate::app::{
    App, PROBE_CLASSES, Screen, Totals, cites_shadow_run, incident_kind_label,
    incident_state_label, is_kept_local, proposal_state_label,
};
use crate::theme::Theme;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use turbid_core::claude_plugins::{ClaudePlugin, PluginList};
use turbid_core::config::{AuthMode, BackendKind, Features, Mode, SelfRepair, SelfUpdate};
use turbid_core::incident::{Incident, IncidentState};
use turbid_core::probe::Scorecard;
use turbid_core::protocol::{
    BackendStatus, ShadowRun, Signals, StatusReport, TraceRecord, Verdict,
};
use turbid_core::tuner::{Proposal, ProposalState, ProposalTarget};
use turbid_core::types::{RequestClass, Target};

/// Draw the screen for `app`: onboarding while there is no daemon or no backend, else the
/// selected screen in the full or compact layout, plus the help overlay when open.
pub fn draw(frame: &mut Frame, app: &App) {
    let theme = Theme::pick(app.no_color);
    let area = frame.area();
    match &app.status {
        Some(status) if !status.backends.is_empty() => {
            if app.compact {
                compact(frame, area, app, status, &theme);
            } else {
                full(frame, area, app, status, &theme);
            }
        }
        status => onboarding(frame, area, app, status.as_ref(), &theme),
    }
    if app.show_help {
        help(frame, area, app, &theme);
    }
}

// ---------------------------------------------------------------------------------------
// Full layout

fn full(frame: &mut Frame, area: Rect, app: &App, status: &StatusReport, theme: &Theme) {
    let area = inset(area, 1, 0);
    let notices = notices(app, status, theme);
    let [header, tabs, notice_area, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(notices.len() as u16),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    header_line(frame, header, status, theme, false);
    tab_line(frame, tabs, app.screen, status.open_incidents, theme);
    frame.render_widget(Paragraph::new(notices), notice_area);
    match app.screen {
        Screen::Overview => overview(frame, body, app, status, theme),
        Screen::Traffic => traffic(frame, body, app, theme),
        Screen::Probes => probes(frame, body, app, theme),
        Screen::Proposals => proposals(frame, body, app, theme),
        Screen::Incidents => incidents(frame, body, app, theme),
        Screen::Plugins => plugins(frame, body, app, theme),
    }
    footer_line(frame, footer, app, theme);
}

fn header_line(frame: &mut Frame, area: Rect, s: &StatusReport, theme: &Theme, compact: bool) {
    let mut left = vec![
        Span::styled(" turbid ", theme.badge),
        Span::raw(" "),
        Span::styled(format!("v{}", s.daemon_version), theme.dim),
        Span::raw("  "),
    ];
    if !compact {
        left.push(Span::styled("mode ", theme.dim));
    }
    left.push(Span::styled(
        mode_label(s.mode),
        theme.local.patch(theme.bright),
    ));
    left.push(Span::styled(
        if compact { " · " } else { "  auth " },
        theme.dim,
    ));
    left.push(Span::styled(auth_label(s.auth), theme.bright));
    if !compact {
        left.push(Span::styled("  repo ", theme.dim));
        match &s.repo_file {
            Some(path) => left.push(Span::styled(path.clone(), theme.text)),
            None => left.push(Span::styled("no .turbid.toml", theme.dim)),
        }
    }
    let right = Line::from(vec![
        Span::styled("● ", theme.ok),
        Span::styled(if compact { "up " } else { "daemon up " }, theme.text),
        Span::styled(fmt_uptime(s.uptime_s), theme.text),
    ])
    .right_aligned();
    let width = right.width() as u16;
    let [l, r] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(width)]).areas(area);
    frame.render_widget(Paragraph::new(Line::from(left)), l);
    frame.render_widget(Paragraph::new(right), r);
}

fn tab_line(frame: &mut Frame, area: Rect, screen: Screen, open_incidents: u32, theme: &Theme) {
    let tab = |label: &'static str, active: bool| {
        if active {
            Span::styled(label, theme.tab_active)
        } else {
            Span::styled(label, theme.dim)
        }
    };
    let line = Line::from(vec![
        tab(" 1 Overview ", screen == Screen::Overview),
        Span::raw(" "),
        tab(" 2 Traffic ", screen == Screen::Traffic),
        Span::raw(" "),
        tab(" 3 Probes ", screen == Screen::Probes),
        Span::raw(" "),
        tab(" 4 Proposals ", screen == Screen::Proposals),
        Span::raw(" "),
        tab(" 5 Incidents ", screen == Screen::Incidents),
        Span::raw(" "),
        tab(" 6 Plugins ", screen == Screen::Plugins),
    ]);
    let mut line = line;
    if open_incidents > 0 {
        line.push_span(Span::raw(" "));
        line.push_span(Span::styled(
            format!(" {open_incidents} open "),
            theme.banner,
        ));
    }
    let [tabs, _] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    frame.render_widget(Paragraph::new(line), tabs);
}

/// Banner lines: GPU pause, user pause, last error. Red is only used for the error.
fn notices(app: &App, status: &StatusReport, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(reason) = &status.gpu_paused {
        lines.push(
            Line::from(format!(
                " ! local paused: {reason} · Claude takes the work "
            ))
            .style(theme.banner),
        );
    }
    if app.local_paused() {
        lines.push(Line::from(" ‖ local paused by you · press p to resume ").style(theme.banner));
    }
    if let Some(error) = &app.error {
        lines.push(Line::from(vec![
            Span::styled("✗ ", theme.fail),
            Span::styled(error.clone(), theme.fail),
        ]));
    }
    lines
}

fn footer_line(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let line = if let Some(id) = &app.confirm_dismiss {
        Line::from(vec![
            Span::styled(format!(" dismiss incident {id}? "), theme.banner),
            Span::raw("  "),
            Span::styled("y", theme.key),
            Span::styled(" confirm  ", theme.dim),
            Span::styled("any other key", theme.key),
            Span::styled(" cancels", theme.dim),
        ])
    } else if let Some(command) = &app.improve_hint {
        Line::from(vec![
            Span::styled("to draft a fix, run ", theme.dim),
            Span::styled(command.clone(), theme.local.patch(theme.bright)),
            Span::styled("  (the TUI does not start it)", theme.dim),
        ])
    } else if let Some(c) = &app.confirm {
        let (verb, file) = match app.proposals.iter().find(|p| p.id == c.id) {
            Some(p) if c.approve => (
                "approve",
                format!(" and write it to the {}", file_label(p.target_file)),
            ),
            _ if c.approve => ("approve", String::new()),
            _ => ("reject", String::new()),
        };
        Line::from(vec![
            Span::styled(format!(" {verb} {}{file}? ", c.id), theme.banner),
            Span::raw("  "),
            Span::styled("y", theme.key),
            Span::styled(" confirm  ", theme.dim),
            Span::styled("any other key", theme.key),
            Span::styled(" cancels", theme.dim),
        ])
    } else if app.filter_editing {
        Line::from(vec![
            Span::styled("filter ", theme.dim),
            Span::styled(format!("{}▏", app.filter), theme.bright),
            Span::raw("   "),
            Span::styled("enter", theme.key),
            Span::styled(" apply  ", theme.dim),
            Span::styled("esc", theme.key),
            Span::styled(" clear", theme.dim),
        ])
    } else {
        let pause = if app.local_paused() {
            "resume local"
        } else {
            "pause local"
        };
        let mut keys: Vec<(&str, &str)> = vec![("1-6", "screens")];
        match app.screen {
            Screen::Traffic if !app.compact => keys.extend([("↑↓", "select"), ("/", "filter")]),
            Screen::Traffic => keys.push(("/", "filter")),
            Screen::Probes => keys.extend([("↑↓", "select"), ("r", "re-probe")]),
            Screen::Proposals => {
                keys.extend([("↑↓", "select"), ("a", "approve"), ("x", "reject")]);
            }
            Screen::Incidents if !app.compact => keys.extend([
                ("↑↓", "select"),
                ("pgup pgdn", "scroll"),
                ("d", "dismiss"),
                ("i", "improve"),
            ]),
            Screen::Incidents => {
                keys.extend([("↑↓", "select"), ("d", "dismiss"), ("i", "improve")])
            }
            Screen::Plugins if !app.compact => keys.extend([
                ("↑↓", "select"),
                ("l", "local"),
                ("c", "claude"),
                ("m", "local MCP"),
            ]),
            Screen::Plugins => keys.extend([("l", "local"), ("c", "claude"), ("m", "MCP")]),
            Screen::Overview => {}
        }
        keys.push(("p", pause));
        if !app.compact && app.screen != Screen::Probes {
            keys.push(("r", "refresh"));
        }
        keys.extend([("?", "help"), ("q", "quit")]);
        key_hints(&keys, theme)
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn key_hints(keys: &[(&str, &str)], theme: &Theme) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, (k, what)) in keys.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled((*k).to_owned(), theme.key));
        spans.push(Span::styled(format!(" {what}"), theme.dim));
    }
    Line::from(spans)
}

fn panel<'a>(title: &'a str, theme: &Theme) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.border)
        .title(Line::from(vec![
            Span::raw(" "),
            Span::styled(title, theme.bright),
            Span::raw(" "),
        ]))
}

// ---------------------------------------------------------------------------------------
// Overview

fn overview(frame: &mut Frame, area: Rect, app: &App, status: &StatusReport, theme: &Theme) {
    let [left, right] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(36)])
        .spacing(1)
        .areas(area);

    let backend_rows: u16 = status
        .backends
        .iter()
        .map(|b| backend_height(b, status))
        .sum();
    let [backends_area, recent_area] =
        Layout::vertical([Constraint::Length(backend_rows + 3), Constraint::Fill(1)]).areas(left);
    backends_table(frame, backends_area, status, theme);
    let recent: Vec<&TraceRecord> = app.traces.iter().take(8).collect();
    trace_table(
        frame,
        recent_area,
        "Recent traffic",
        &recent,
        None,
        app,
        theme,
    );

    let today_height = 7 + today_extra_lines(app);
    let routing = routing_lines(status, theme);
    let routing_height = if routing.is_empty() {
        0
    } else {
        routing.len() as u16 + 2
    };
    let escalations = escalation_lines(status, theme);
    let escalations_height = if escalations.is_empty() {
        0
    } else {
        escalations.len() as u16 + 2
    };
    let [today_area, escalations_area, routing_area, features_area] = Layout::vertical([
        Constraint::Length(today_height),
        Constraint::Length(escalations_height),
        Constraint::Length(routing_height),
        Constraint::Fill(1),
    ])
    .areas(right);
    today(frame, today_area, app, theme);
    if !escalations.is_empty() {
        let block = panel("Escalations", theme).padding(ratatui::widgets::Padding::horizontal(1));
        frame.render_widget(Paragraph::new(escalations).block(block), escalations_area);
    }
    if !routing.is_empty() {
        let block = panel("Routing", theme).padding(ratatui::widgets::Padding::horizontal(1));
        frame.render_widget(Paragraph::new(routing).block(block), routing_area);
    }
    features(frame, features_area, &status.features, theme);
}

/// One line per live cool-off: session, class, turns left. Nothing when there is none.
fn escalation_lines(status: &StatusReport, theme: &Theme) -> Vec<Line<'static>> {
    status
        .escalations
        .iter()
        .map(|e| {
            Line::from(vec![
                Span::styled("↑ ", theme.claude),
                Span::styled(format!("{:<6} ", truncate(&e.session, 6)), theme.dim),
                Span::styled(format!("{:<10} ", class_name(e.class)), theme.text),
                Span::styled(turns_left(e.turns_left), theme.claude),
            ])
        })
        .collect()
}

fn turns_left(n: u32) -> String {
    format!("{n} turn{} left", if n == 1 { "" } else { "s" })
}

/// Lines the Today panel adds under the totals for the last incident and escalation.
fn today_extra_lines(app: &App) -> u16 {
    let incident = u16::from(app.last_incident.is_some());
    let escalation = u16::from(app.last_escalation.is_some());
    let gates = u16::from(app.gates.is_some());
    if incident + escalation == 0 {
        gates
    } else {
        1 + incident + escalation + gates
    }
}

/// The proxy address and active pins; nothing when there is no proxy and no pin.
fn routing_lines(status: &StatusReport, theme: &Theme) -> Vec<Line<'static>> {
    if status.proxy.is_none() && status.pins.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("{:<14}", "proxy"), theme.dim),
        match &status.proxy {
            Some(addr) => Span::styled(addr.clone(), theme.bright),
            None => Span::styled("off", theme.dim),
        },
    ])];
    for (session, target) in &status.pins {
        let label = format!("pin {}", session.as_deref().unwrap_or("all"));
        lines.push(Line::from(vec![
            Span::styled(format!("{:<14}", truncate(&label, 13)), theme.dim),
            Span::styled(target.to_string(), theme.target(&target.to_string())),
        ]));
    }
    lines
}

/// `proxy 127.0.0.1:4791 · pin local:qwen8b (all)`, for the compact overview.
fn routing_summary(status: &StatusReport, theme: &Theme) -> Option<Line<'static>> {
    if status.proxy.is_none() && status.pins.is_empty() {
        return None;
    }
    let mut spans = vec![Span::styled("proxy ", theme.dim)];
    match &status.proxy {
        Some(addr) => spans.push(Span::styled(addr.clone(), theme.bright)),
        None => spans.push(Span::styled("off", theme.dim)),
    }
    for (session, target) in &status.pins {
        let t = target.to_string();
        spans.push(Span::styled(" · pin ", theme.dim));
        spans.push(Span::styled(t.clone(), theme.target(&t)));
        spans.push(Span::styled(
            format!(" ({})", session.as_deref().unwrap_or("all")),
            theme.dim,
        ));
    }
    Some(Line::from(spans))
}

fn backend_height(b: &BackendStatus, status: &StatusReport) -> u16 {
    if note(b, status).is_some() { 2 } else { 1 }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackendState {
    Ready,
    Busy,
    Paused,
    Down,
    Disabled,
}

fn backend_state(b: &BackendStatus, status: &StatusReport) -> BackendState {
    let paused_detail = b.detail.as_deref().is_some_and(|d| d.starts_with("paused"));
    if !b.enabled {
        BackendState::Disabled
    } else if (status.gpu_paused.is_some() && !b.remote) || paused_detail {
        BackendState::Paused
    } else if !b.healthy {
        BackendState::Down
    } else if b.busy > 0 {
        BackendState::Busy
    } else {
        BackendState::Ready
    }
}

/// The dim second line under a backend: its detail, without a leading "paused:".
fn note(b: &BackendStatus, status: &StatusReport) -> Option<String> {
    let detail = b.detail.as_deref().map(|d| {
        d.strip_prefix("paused:")
            .or_else(|| d.strip_prefix("paused"))
            .unwrap_or(d)
            .trim()
            .to_owned()
    });
    let note = match detail {
        Some(d) if !d.is_empty() => Some(d),
        _ if b.enabled && !b.remote && status.gpu_paused.is_some() => status.gpu_paused.clone(),
        _ => None,
    };
    // A tunnel's own state is in the detail when it is down; otherwise say how it is reached.
    match (note, &b.tunnel) {
        (Some(n), Some(t)) if !n.contains("ssh tunnel") => Some(format!("{n} · {t}")),
        (None, Some(t)) => Some(t.clone()),
        (n, _) => n,
    }
}

fn backends_table(frame: &mut Frame, area: Rect, status: &StatusReport, theme: &Theme) {
    let header = Row::new([
        "", "backend", "kind", "model", "ctx", "slots", "queue", "state",
    ])
    .style(theme.dim);
    let rows = status.backends.iter().map(|b| {
        let state = backend_state(b, status);
        let (dot, label, style) = match state {
            BackendState::Ready => ("●", "ready", theme.ok),
            BackendState::Busy => ("●", "busy", theme.local),
            BackendState::Paused => ("◐", "paused", theme.warn),
            BackendState::Down => ("✗", "down", theme.fail),
            BackendState::Disabled => ("○", "disabled", theme.dim),
        };
        let mut model = Text::from(Line::styled(
            b.model.clone().unwrap_or_else(|| "–".to_owned()),
            theme.text,
        ));
        if let Some(n) = note(b, status) {
            model.push_line(Line::styled(n, theme.dim));
        }
        let queue = if b.queued == 0 {
            Span::styled("–", theme.dim)
        } else {
            Span::styled(b.queued.to_string(), theme.warn)
        };
        Row::new(vec![
            Cell::from(Span::styled(dot, style)),
            Cell::from(Span::styled(
                b.name.clone(),
                theme.local.patch(theme.bright),
            )),
            Cell::from(Span::styled(kind_label(b.kind), theme.dim)),
            Cell::from(model),
            Cell::from(Span::styled(
                b.context.map(fmt_ctx).unwrap_or_else(|| "–".to_owned()),
                theme.text,
            )),
            Cell::from(Span::styled(format!("{}/{}", b.busy, b.slots), theme.text)),
            Cell::from(queue),
            Cell::from(Span::styled(label, style)),
        ])
        .height(backend_height(b, status))
    });
    let widths = [
        Constraint::Length(1),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Fill(1),
        Constraint::Length(4),
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(8),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .block(panel("Backends", theme));
    frame.render_widget(table, area);
}

fn today(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let t = &app.totals;
    let inner_width = area.width.saturating_sub(4) as usize;
    let row = |label: &str, value: Vec<Span<'static>>| {
        let mut spans = vec![Span::styled(format!("{label:<14}"), theme.dim)];
        spans.extend(value);
        Line::from(spans)
    };
    let mut lines = vec![
        row(
            "requests",
            vec![Span::styled(t.requests.to_string(), theme.bright)],
        ),
        row(
            "kept local",
            vec![
                Span::styled(t.kept_local.to_string(), theme.local.patch(theme.bright)),
                Span::styled(format!(" / {} · {}%", t.requests, share(t)), theme.dim),
            ],
        ),
        share_bar(t, inner_width, theme),
        row(
            "tokens local",
            vec![Span::styled(fmt_tokens(t.tokens_local), theme.bright)],
        ),
        row(
            "cost avoided",
            vec![Span::styled(fmt_usd(t.cost_avoided_usd), theme.bright)],
        ),
    ];
    if let Some(g) = &app.gates {
        lines.push(row("gates", vec![Span::styled(g.clone(), theme.bright)]));
    }
    if app.last_incident.is_some() || app.last_escalation.is_some() {
        lines.push(Line::default());
    }
    if let Some(i) = &app.last_incident {
        lines.push(Line::from(vec![
            Span::styled("! ", theme.warn),
            Span::styled(format!("incident {} ×{}", i.title, i.count), theme.text),
        ]));
    }
    if let Some(e) = &app.last_escalation {
        let to = e.to.to_string();
        lines.push(Line::from(vec![
            Span::styled("↑ ", theme.claude),
            Span::styled(format!("{} to ", class_name(e.class)), theme.text),
            Span::styled(to.clone(), theme.target(&to)),
        ]));
    }
    let block = panel("Today", theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn share(t: &Totals) -> u64 {
    (t.kept_local * 100).checked_div(t.requests).unwrap_or(0)
}

/// `■` for every share of requests kept local, `□` for the rest; shapes, not only colour,
/// so the bar reads under `NO_COLOR`.
fn share_bar(t: &Totals, width: usize, theme: &Theme) -> Line<'static> {
    if t.requests == 0 || width == 0 {
        return Line::styled("□".repeat(width), theme.dim);
    }
    let local = (t.kept_local as usize * width).div_ceil(t.requests as usize);
    let local = local.min(width);
    Line::from(vec![
        Span::styled("■".repeat(local), theme.local),
        Span::styled("□".repeat(width - local), theme.dim),
    ])
}

fn features(frame: &mut Frame, area: Rect, f: &Features, theme: &Theme) {
    let on = |name: &'static str, value: bool| {
        let (dot, style) = if value {
            ("● ", theme.local)
        } else {
            ("○ ", theme.dim)
        };
        vec![
            Span::styled(dot, style),
            Span::styled(
                format!("{name:<18}"),
                if value { theme.text } else { theme.dim },
            ),
        ]
    };
    let pairs = [
        on("local_agents", f.local_agents),
        on("vault", f.vault),
        on("gpu_scheduler", f.gpu_scheduler),
        on("repo_trust", f.repo_trust),
        on("cache_sticky", f.cache_sticky),
        on("quota_routing", f.quota_routing),
        on("tuner", f.tuner),
        on("privacy_routing", f.privacy_routing),
        on("socket_activation", f.socket_activation),
        on("otel", f.otel),
    ];
    let mut lines: Vec<Line> = pairs.into_iter().map(Line::from).collect();
    lines.push(Line::from(vec![
        Span::styled(format!("  {:<18}", "self_repair"), theme.dim),
        Span::styled(self_repair_label(f.self_repair), theme.text),
    ]));
    lines.push(Line::from(vec![
        Span::styled(format!("  {:<18}", "self_update"), theme.dim),
        Span::styled(self_update_label(f.self_update), theme.text),
    ]));
    let block = panel("Features", theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

// ---------------------------------------------------------------------------------------
// Traffic

fn traffic(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let [list, why_area] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
            .spacing(1)
            .areas(area);
    let visible = app.visible_traces();
    let title = requests_title(app, visible.len());
    if visible.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_traffic(app, theme))
                .wrap(Wrap { trim: false })
                .block(panel(&title, theme)),
            list,
        );
    } else {
        trace_table(
            frame,
            list,
            &title,
            &visible,
            Some(app.selected),
            app,
            theme,
        );
    }
    let why_title = match app.selected_trace() {
        Some(t) => format!("Why · request {}", fmt_clock(t.ts_ms, app.utc_offset_s)),
        None => "Why".to_owned(),
    };
    let block = panel(&why_title, theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(why_lines(
            app,
            theme,
            false,
            why_area.width.saturating_sub(4),
        ))
        .wrap(Wrap { trim: false })
        .block(block),
        why_area,
    );
}

fn requests_title(app: &App, shown: usize) -> String {
    let mut title = format!("Requests · {shown} of {}", app.traces.len());
    if !app.filter.is_empty() {
        title.push_str(&format!(" · filter \"{}\"", app.filter));
    }
    title
}

fn empty_traffic(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    if app.traces.is_empty() {
        vec![
            Line::styled("No requests yet.", theme.bright),
            Line::styled(
                "Local calls from Claude Code show up here as they happen.",
                theme.dim,
            ),
        ]
    } else {
        vec![
            Line::styled(format!("Nothing matches \"{}\".", app.filter), theme.bright),
            Line::styled(
                "Press / to change the filter; esc in it clears it.",
                theme.dim,
            ),
        ]
    }
}

fn verdict_span(v: Verdict, theme: &Theme) -> Span<'static> {
    match v {
        Verdict::Ok => Span::styled("ok", theme.ok),
        Verdict::Repaired => Span::styled("⚠ repaired", theme.warn),
        Verdict::Failed => Span::styled("✗ failed", theme.fail),
        Verdict::Escalated => Span::styled("↑ escalated", theme.claude),
        Verdict::Paused => Span::styled("‖ paused", theme.warn),
    }
}

/// A table of traces. With `selected`, the row gets a `▸` marker and the selection style,
/// and the table scrolls to keep it visible.
fn trace_table(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    traces: &[&TraceRecord],
    selected: Option<usize>,
    app: &App,
    theme: &Theme,
) {
    let right = |s: &'static str| Cell::from(Line::from(s).alignment(Alignment::Right));
    let header = Row::new(vec![
        Cell::from(""),
        Cell::from("time"),
        Cell::from("origin"),
        Cell::from("target"),
        Cell::from("verdict"),
        right("tokens"),
        right("ms"),
    ])
    .style(theme.dim);
    let rows = traces.iter().enumerate().map(|(i, t)| {
        let marker = if selected == Some(i) { "▸" } else { " " };
        Row::new(vec![
            Cell::from(Span::styled(marker, theme.local)),
            Cell::from(Span::styled(
                fmt_clock(t.ts_ms, app.utc_offset_s),
                theme.dim,
            )),
            Cell::from(Span::styled(
                t.origin.clone().unwrap_or_else(|| "–".to_owned()),
                theme.text,
            )),
            Cell::from(Span::styled(t.target.clone(), theme.target(&t.target))),
            Cell::from(verdict_span(t.verdict, theme)),
            Cell::from(
                Line::styled(
                    fmt_tokens(u64::from(t.tokens_in) + u64::from(t.tokens_out)),
                    theme.text,
                )
                .alignment(Alignment::Right),
            ),
            Cell::from(Line::styled(fmt_ms(t.duration_ms), theme.text).alignment(Alignment::Right)),
        ])
    });
    let widths = [
        Constraint::Length(1),
        Constraint::Length(8),
        Constraint::Fill(1),
        Constraint::Fill(1),
        Constraint::Length(11),
        Constraint::Length(6),
        Constraint::Length(6),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(theme.selected)
        .block(panel(title, theme));
    let mut state = TableState::new().with_selected(selected);
    frame.render_stateful_widget(table, area, &mut state);
}

fn why_lines(app: &App, theme: &Theme, compact: bool, width: u16) -> Vec<Line<'static>> {
    let Some(t) = app.selected_trace() else {
        return vec![Line::styled(
            "Select a request to see why it went where it did.",
            theme.dim,
        )];
    };
    let width = usize::from(width);
    let kv = |k: &str, value: String, style: Style| wrap_kv(k, &value, style, width, theme);
    let mut lines = Vec::new();
    if !compact {
        lines.push(Line::styled("1 · request", theme.bright));
    }
    let mut class_line = vec![Span::styled(format!("  {:<9}", "class"), theme.dim)];
    class_line.extend(request_spans(t, theme));
    lines.push(Line::from(class_line));
    lines.extend(kv(
        "origin",
        t.origin.clone().unwrap_or_else(|| "–".to_owned()),
        theme.text,
    ));
    if !compact {
        let mut tokens = format!(
            "{} in · {} out",
            fmt_tokens(u64::from(t.tokens_in)),
            fmt_tokens(u64::from(t.tokens_out))
        );
        if let Some(ttft) = t.ttft_ms {
            tokens.push_str(&format!(" · ttft {}", fmt_ms(ttft)));
        }
        tokens.push_str(&format!(" · {}", fmt_ms(t.duration_ms)));
        lines.extend(kv("tokens", tokens, theme.text));
        lines.push(Line::default());
        lines.push(Line::styled("2 · route", theme.bright));
    }
    match &t.rule {
        Some(r) => lines.extend(kv("rule", r.clone(), theme.text)),
        None => lines.extend(kv("rule", "none · called directly".to_owned(), theme.dim)),
    }
    lines.extend(kv("reason", t.reason.clone(), theme.text));
    lines.extend(kv("target", t.target.clone(), theme.target(&t.target)));
    if !compact {
        lines.push(Line::default());
        lines.push(Line::styled("3 · outcome", theme.bright));
    }
    lines.push(Line::from(vec![
        Span::styled(format!("  {:<9}", "verdict"), theme.dim),
        verdict_span(t.verdict, theme),
    ]));
    if let Some(d) = &t.detail {
        let style = if t.verdict == Verdict::Failed {
            theme.fail
        } else {
            theme.text
        };
        lines.extend(kv("detail", d.clone(), style));
    }
    if let Some(g) = &t.guard {
        let style = if t.verdict == Verdict::Failed {
            theme.fail
        } else {
            theme.warn
        };
        lines.extend(kv("guard", g.clone(), style));
    }
    for (key, value) in signal_rows(&t.signals) {
        lines.extend(kv(key, value, theme.warn));
    }
    if let Some(e) = &t.escalated_to {
        // "escalated" fills the 9-column label and would run into the value.
        lines.extend(kv("moved to", e.clone(), theme.claude));
    }
    if !compact {
        if is_kept_local(t) {
            lines.extend(kv("saved", fmt_usd(t.cost_avoided_usd), theme.local));
        } else {
            lines.extend(kv("saved", "– not answered locally".to_owned(), theme.dim));
        }
        lines.push(Line::default());
        lines.push(Line::styled(format!("id {}", t.id), theme.dim));
    }
    lines
}

/// The trace-detail rows for the local-model checks that found something: `(label, value)`,
/// labels at most 9 chars to fit the key column.
fn signal_rows(s: &Signals) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(n) = s.served_context {
        let value = if s.served_below_config {
            format!("{n} · below the configured context")
        } else {
            n.to_string()
        };
        rows.push(("served", value));
    }
    if s.truncation_suspected {
        rows.push((
            "truncated",
            "suspected · the server may have cut the prompt".to_owned(),
        ));
    }
    if let Some(r) = &s.command_risk {
        rows.push(("risk", r.clone()));
    }
    if !s.schema_dropped.is_empty() {
        rows.push(("schema", format!("dropped {}", s.schema_dropped.join(", "))));
    }
    if let Some(p) = &s.prefix {
        let mut value = match p.cause {
            Some(cause) => format!(
                "miss · {} · {} of {} tokens reprocessed",
                serde_json::to_value(cause)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                p.total_tokens.saturating_sub(p.reused_tokens),
                p.total_tokens
            ),
            None => format!("reused {} of {} tokens", p.reused_tokens, p.total_tokens),
        };
        if let Some(n) = p.reported_cache_read {
            value.push_str(&format!(" · server cached {n}"));
        }
        rows.push(("prefix", value));
    }
    rows
}

/// The short marker the compact trace line ends with when a check flagged the request:
/// `trunc?` (truncation suspected), `risk` (a rated shell command), `miss` (a prefix-cache
/// miss with a cause).
fn signal_marker(s: &Signals) -> Option<String> {
    let marks: Vec<&str> = [
        (s.truncation_suspected, "trunc?"),
        (s.command_risk.is_some(), "risk"),
        (s.prefix.as_ref().is_some_and(|p| p.cause.is_some()), "miss"),
    ]
    .into_iter()
    .filter_map(|(set, mark)| set.then_some(mark))
    .collect();
    (!marks.is_empty()).then(|| marks.join(" "))
}

/// `  key      value`, with the value word-wrapped under itself when it is longer than
/// `width`.
fn wrap_kv(
    key: &str,
    value: &str,
    style: Style,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    const INDENT: usize = 11;
    let room = width.saturating_sub(INDENT).max(8);
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in value.split_whitespace() {
        let needed = if current.is_empty() {
            word.chars().count()
        } else {
            current.chars().count() + 1 + word.chars().count()
        };
        if needed > room && !current.is_empty() {
            rows.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    rows.push(current);
    rows.into_iter()
        .enumerate()
        .map(|(i, row)| {
            let label = if i == 0 { key } else { "" };
            Line::from(vec![
                Span::styled(format!("  {label:<9}"), theme.dim),
                Span::styled(row, style),
            ])
        })
        .collect()
}

fn request_spans(t: &TraceRecord, theme: &Theme) -> Vec<Span<'static>> {
    let class = serde_json::to_value(t.class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let mut spans = vec![Span::styled(class, theme.text)];
    if let Some(a) = &t.agent_type {
        spans.push(Span::styled(format!(" · {a}"), theme.text));
    }
    if let Some(s) = &t.session {
        spans.push(Span::styled(format!(" · session {s}"), theme.dim));
    }
    spans
}

// ---------------------------------------------------------------------------------------
// Compact layout (below 100x30)

fn compact(frame: &mut Frame, area: Rect, app: &App, status: &StatusReport, theme: &Theme) {
    let notices = notices(app, status, theme);
    let [header, notice_area, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(notices.len() as u16),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    header_line(frame, header, status, theme, true);
    frame.render_widget(Paragraph::new(notices), notice_area);
    let lines = match app.screen {
        Screen::Overview => compact_overview(app, status, body, theme),
        Screen::Traffic => compact_traffic(app, body, theme),
        Screen::Probes => compact_probes(app, body, theme),
        Screen::Proposals => compact_proposals(app, body, theme),
        Screen::Incidents => compact_incidents(app, body, theme),
        Screen::Plugins => compact_plugins(app, body, theme),
    };
    frame.render_widget(Paragraph::new(lines), body);
    footer_line(frame, footer, app, theme);
}

fn rule(title: &str, width: u16, theme: &Theme) -> Line<'static> {
    let head = format!("─ {title} ");
    let rest = (width as usize).saturating_sub(head.chars().count());
    Line::styled(format!("{head}{}", "─".repeat(rest)), theme.dim)
}

fn compact_overview(
    app: &App,
    status: &StatusReport,
    area: Rect,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines = vec![rule("backends", area.width, theme)];
    for b in &status.backends {
        let state = backend_state(b, status);
        let (dot, label, style) = match state {
            BackendState::Ready => ("●", "ready", theme.ok),
            BackendState::Busy => ("●", "busy", theme.local),
            BackendState::Paused => ("◐", "paused", theme.warn),
            BackendState::Down => ("✗", "down", theme.fail),
            BackendState::Disabled => ("○", "disabled", theme.dim),
        };
        let queue = if b.queued > 0 {
            format!("q{}", b.queued)
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{dot} "), style),
            Span::styled(format!("{:<9}", b.name), theme.local.patch(theme.bright)),
            Span::styled(format!("{:<10}", kind_label(b.kind)), theme.dim),
            Span::styled(format!("{}/{} ", b.busy, b.slots), theme.text),
            Span::styled(format!("{label:<9}"), style),
            Span::styled(format!("{queue:<4}"), theme.warn),
            Span::styled(b.model.clone().unwrap_or_default(), theme.dim),
        ]));
    }
    let t = &app.totals;
    lines.push(rule("today", area.width, theme));
    lines.push(Line::from(vec![
        Span::styled(t.requests.to_string(), theme.bright),
        Span::styled(" requests · ", theme.dim),
        Span::styled(t.kept_local.to_string(), theme.local.patch(theme.bright)),
        Span::styled(format!(" kept local ({}%) · ", share(t)), theme.dim),
        Span::styled(fmt_tokens(t.tokens_local), theme.bright),
        Span::styled(" tokens · ", theme.dim),
        Span::styled(fmt_usd(t.cost_avoided_usd), theme.bright),
        Span::styled(" avoided", theme.dim),
    ]));
    if status.open_incidents > 0 {
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    " {} open incident{} ",
                    status.open_incidents,
                    if status.open_incidents == 1 { "" } else { "s" }
                ),
                theme.banner,
            ),
            Span::styled(" press 5 to see them", theme.dim),
        ]));
    }
    if !status.escalations.is_empty() {
        lines.push(rule("escalations", area.width, theme));
        lines.extend(escalation_lines(status, theme));
    }
    if let Some(routing) = routing_summary(status, theme) {
        lines.push(rule("routing", area.width, theme));
        lines.push(routing);
    }
    lines.push(rule("traffic", area.width, theme));
    let room = (area.height as usize).saturating_sub(lines.len());
    if app.traces.is_empty() {
        lines.push(Line::styled("no requests yet", theme.dim));
    }
    for t in app.traces.iter().take(room) {
        lines.push(compact_trace(t, app, theme, false));
    }
    lines
}

fn compact_trace(t: &TraceRecord, app: &App, theme: &Theme, selected: bool) -> Line<'static> {
    let marker = if selected { "▸" } else { " " };
    let mut verdict = verdict_span(t.verdict, theme);
    verdict.content = format!("{:<11}", verdict.content).into();
    let mut line = Line::from(vec![
        Span::styled(marker, theme.local),
        Span::styled(fmt_clock(t.ts_ms, app.utc_offset_s), theme.dim),
        Span::raw(" "),
        Span::styled(
            format!("{:<16}", truncate(t.origin.as_deref().unwrap_or("–"), 16)),
            theme.text,
        ),
        Span::styled(
            format!("{:<14}", truncate(&t.target, 14)),
            theme.target(&t.target),
        ),
        verdict,
        Span::styled(
            format!(
                "{:>7}",
                fmt_tokens(u64::from(t.tokens_in) + u64::from(t.tokens_out))
            ),
            theme.text,
        ),
        Span::styled(format!("{:>7}", fmt_ms(t.duration_ms)), theme.text),
    ]);
    if let Some(mark) = signal_marker(&t.signals) {
        line.spans
            .push(Span::styled(format!(" {mark}"), theme.warn));
    }
    if selected {
        line.style(theme.selected)
    } else {
        line
    }
}

fn compact_traffic(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let visible = app.visible_traces();
    let why = why_lines(app, theme, true, area.width);
    let height = area.height as usize;
    // Rules for the list and the why panel take two lines.
    let list_room = height.saturating_sub(why.len() + 2).max(3);
    let mut lines = vec![rule(&requests_title(app, visible.len()), area.width, theme)];
    if visible.is_empty() {
        lines.extend(empty_traffic(app, theme));
    }
    let start = app.selected.saturating_sub(list_room.saturating_sub(1));
    for (i, t) in visible.iter().enumerate().skip(start).take(list_room) {
        lines.push(compact_trace(t, app, theme, i == app.selected));
    }
    lines.push(rule("why", area.width, theme));
    lines.extend(why);
    lines
}

// ---------------------------------------------------------------------------------------
// Probes

fn class_name(c: RequestClass) -> String {
    serde_json::to_value(c)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// `✓ pass`, `✗ fail` (the only red here), or `–` when the class was not probed.
fn class_verdict(card: Option<&Scorecard>, class: RequestClass, theme: &Theme) -> Span<'static> {
    match card {
        Some(c) if c.results.iter().any(|r| r.class == class) => {
            if c.passes(class) {
                Span::styled("✓ pass", theme.ok)
            } else {
                Span::styled("✗ fail", theme.fail)
            }
        }
        _ => Span::styled("–", theme.dim),
    }
}

/// How long ago `ts_ms` was, as `45s`, `12m`, `2h14m` or `3d4h`.
fn fmt_age(now_ms: i64, ts_ms: i64) -> String {
    fmt_uptime(u64::try_from(now_ms.saturating_sub(ts_ms) / 1000).unwrap_or(0))
}

fn probe_age(app: &App, target: &Target, card: Option<&Scorecard>, theme: &Theme) -> Span<'static> {
    if app.is_probing(target) {
        Span::styled("probing…", theme.warn)
    } else {
        match card {
            Some(c) => Span::styled(fmt_age(app.now_ms, c.ts_ms), theme.text),
            None => Span::styled("never", theme.dim),
        }
    }
}

fn probes(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
            .spacing(1)
            .areas(area);
    let targets = app.probe_targets();
    let title = format!("Probes · {} targets", targets.len());
    if targets.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_probes(theme))
                .wrap(Wrap { trim: false })
                .block(panel(&title, theme)),
            list,
        );
    } else {
        let mut header = vec![Cell::from(""), Cell::from("target"), Cell::from("model")];
        header.extend(PROBE_CLASSES.iter().map(|c| Cell::from(class_name(*c))));
        header.push(Cell::from("age"));
        let rows = targets.iter().enumerate().map(|(i, (t, card))| {
            let marker = if i == app.probe_selected { "▸" } else { " " };
            let name = t.to_string();
            let mut cells = vec![
                Cell::from(Span::styled(marker, theme.local)),
                Cell::from(Span::styled(name.clone(), theme.target(&name))),
                Cell::from(Span::styled(
                    card.and_then(|c| c.model.clone())
                        .unwrap_or_else(|| "–".to_owned()),
                    theme.dim,
                )),
            ];
            cells.extend(
                PROBE_CLASSES
                    .iter()
                    .map(|c| Cell::from(class_verdict(*card, *c, theme))),
            );
            cells.push(Cell::from(probe_age(app, t, *card, theme)));
            Row::new(cells)
        });
        let widths = [
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Fill(1),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(8),
            Constraint::Length(8),
        ];
        let table = Table::new(rows, widths)
            .header(Row::new(header).style(theme.dim))
            .column_spacing(1)
            .row_highlight_style(theme.selected)
            .block(panel(&title, theme));
        let mut state = TableState::new().with_selected(Some(app.probe_selected));
        frame.render_stateful_widget(table, list, &mut state);
    }
    let (detail_title, lines) = match app.selected_probe_target() {
        Some((t, card)) => (
            format!("Results · {t}"),
            probe_detail(app, &t, card, theme, detail.width.saturating_sub(4)),
        ),
        None => ("Results".to_owned(), Vec::new()),
    };
    let block = panel(&detail_title, theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        detail,
    );
}

fn empty_probes(theme: &Theme) -> Vec<Line<'static>> {
    vec![
        Line::styled("No targets to probe yet.", theme.bright),
        Line::styled(
            "Local backends from the config show up here; r runs the admission suite.",
            theme.dim,
        ),
    ]
}

fn probe_detail(
    app: &App,
    target: &Target,
    card: Option<&Scorecard>,
    theme: &Theme,
    width: u16,
) -> Vec<Line<'static>> {
    let width = usize::from(width);
    if app.is_probing(target) {
        return vec![Line::styled(
            "Probing… the scorecard appears when the run finishes.",
            theme.warn,
        )];
    }
    let Some(card) = card else {
        return vec![
            Line::styled("Never probed.", theme.bright),
            Line::styled("Press r to run the admission suite against it.", theme.dim),
        ];
    };
    let mut lines = Vec::new();
    lines.extend(wrap_kv(
        "model",
        card.model.as_deref().unwrap_or("–"),
        theme.text,
        width,
        theme,
    ));
    lines.extend(wrap_kv(
        "probed",
        &format!("{} ago", fmt_age(app.now_ms, card.ts_ms)),
        theme.text,
        width,
        theme,
    ));
    lines.push(Line::default());
    for r in &card.results {
        let (mark, style) = if r.passed {
            ("✓", theme.ok)
        } else {
            ("✗", theme.fail)
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{mark} "), style),
            Span::styled(format!("{:<13}", r.name), theme.text),
            Span::styled(format!("{:<11}", class_name(r.class)), theme.dim),
            Span::styled(fmt_ms(r.ms), theme.dim),
        ]));
        if !r.passed && !r.detail.is_empty() {
            lines.extend(wrap_kv("", &r.detail, theme.fail, width, theme));
        }
    }
    lines
}

fn compact_probes(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let targets = app.probe_targets();
    let mut lines = vec![rule(
        &format!("Probes · {} targets", targets.len()),
        area.width,
        theme,
    )];
    if targets.is_empty() {
        lines.extend(empty_probes(theme));
        return lines;
    }
    for (i, (t, card)) in targets.iter().enumerate() {
        let selected = i == app.probe_selected;
        let name = t.to_string();
        let mut spans = vec![
            Span::styled(if selected { "▸" } else { " " }, theme.local),
            Span::styled(format!("{:<18}", truncate(&name, 17)), theme.target(&name)),
        ];
        for c in PROBE_CLASSES {
            let short = match c {
                RequestClass::Auxiliary => "aux",
                RequestClass::Compaction => "compact",
                RequestClass::Subagent => "sub",
                _ => "other",
            };
            spans.push(Span::styled(format!("{short} "), theme.dim));
            let mut v = class_verdict(*card, c, theme);
            v.content = format!("{:<8}", v.content).into();
            spans.push(v);
        }
        spans.push(probe_age(app, t, *card, theme));
        let line = Line::from(spans);
        lines.push(if selected {
            line.style(theme.selected)
        } else {
            line
        });
    }
    if let Some((t, card)) = app.selected_probe_target() {
        lines.push(rule(&format!("results · {t}"), area.width, theme));
        lines.extend(probe_detail(app, &t, card, theme, area.width));
    }
    lines
}

// ---------------------------------------------------------------------------------------
// Proposals

fn file_label(t: ProposalTarget) -> &'static str {
    match t {
        ProposalTarget::User => "user config",
        ProposalTarget::Repo => "repo config",
    }
}

fn state_span(s: ProposalState, theme: &Theme) -> Span<'static> {
    let style = match s {
        ProposalState::Open => theme.local.patch(theme.bright),
        ProposalState::Approved => theme.ok,
        ProposalState::Rejected => theme.dim,
        ProposalState::Stale => theme.warn,
    };
    Span::styled(proposal_state_label(s), style)
}

fn proposals(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
            .spacing(1)
            .areas(area);
    let title = format!("Proposals · {}", app.proposals.len());
    if app.proposals.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_proposals(theme))
                .wrap(Wrap { trim: false })
                .block(panel(&title, theme)),
            list,
        );
    } else {
        let right = |s: &'static str| Cell::from(Line::from(s).alignment(Alignment::Right));
        let header = Row::new(vec![
            Cell::from(""),
            Cell::from("state"),
            Cell::from("title"),
            right("evidence"),
            right("age"),
        ])
        .style(theme.dim);
        let rows = app.proposals.iter().enumerate().map(|(i, p)| {
            let marker = if i == app.proposal_selected {
                "▸"
            } else {
                " "
            };
            Row::new(vec![
                Cell::from(Span::styled(marker, theme.local)),
                Cell::from(state_span(p.state, theme)),
                Cell::from(Span::styled(p.title.clone(), theme.text)),
                Cell::from(
                    Line::styled(p.evidence.len().to_string(), theme.text)
                        .alignment(Alignment::Right),
                ),
                Cell::from(
                    Line::styled(fmt_age(app.now_ms, p.created_ms), theme.dim)
                        .alignment(Alignment::Right),
                ),
            ])
        });
        let widths = [
            Constraint::Length(1),
            Constraint::Length(8),
            Constraint::Fill(1),
            Constraint::Length(8),
            Constraint::Length(6),
        ];
        let table = Table::new(rows, widths)
            .header(header)
            .column_spacing(1)
            .row_highlight_style(theme.selected)
            .block(panel(&title, theme));
        let mut state = TableState::new().with_selected(Some(app.proposal_selected));
        frame.render_stateful_widget(table, list, &mut state);
    }
    let (detail_title, lines) = match app.selected_proposal() {
        Some(p) => (
            format!("Proposal {}", p.id),
            proposal_detail(app, p, theme, detail.width.saturating_sub(4), false),
        ),
        None => ("Proposal".to_owned(), Vec::new()),
    };
    let block = panel(&detail_title, theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(Paragraph::new(lines).block(block), detail);
}

fn empty_proposals(theme: &Theme) -> Vec<Line<'static>> {
    vec![
        Line::styled("No proposals yet.", theme.bright),
        Line::styled(
            "With features.tuner on, routing changes backed by your traffic show up here.",
            theme.dim,
        ),
    ]
}

/// Word-wrap `text` to `width` columns.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut rows = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if !current.is_empty() && current.chars().count() + 1 + word.chars().count() > width {
            rows.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

fn diff_line(line: &str, theme: &Theme) -> Line<'static> {
    let style = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
        theme.dim
    } else if line.starts_with('+') {
        theme.ok
    } else if line.starts_with('-') {
        theme.warn
    } else {
        theme.text
    };
    Line::styled(line.to_owned(), style)
}

fn proposal_detail(
    app: &App,
    p: &Proposal,
    theme: &Theme,
    width: u16,
    compact: bool,
) -> Vec<Line<'static>> {
    let width = usize::from(width);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if !compact {
        lines.extend(
            wrap_words(&p.title, width)
                .into_iter()
                .map(|l| Line::styled(l, theme.bright)),
        );
    }
    let mut meta = vec![
        state_span(p.state, theme),
        Span::styled(" · ", theme.dim),
        Span::styled(file_label(p.target_file), theme.text),
        Span::styled(" · ", theme.dim),
        Span::styled(
            format!(
                "{} trace{} of evidence",
                p.evidence.len(),
                if p.evidence.len() == 1 { "" } else { "s" }
            ),
            theme.text,
        ),
    ];
    if compact {
        meta.insert(0, Span::styled(format!("{} · ", p.id), theme.dim));
    }
    lines.push(Line::from(meta));
    if !compact {
        lines.push(Line::default());
    }
    lines.extend(
        wrap_words(&p.rationale, width)
            .into_iter()
            .map(|l| Line::styled(l, theme.text)),
    );
    if cites_shadow_run(p) {
        if !compact {
            lines.push(Line::default());
        }
        lines.extend(shadow_evidence(
            app.shadow_run_cited_by(p),
            theme,
            width,
            compact,
        ));
    }
    if !compact {
        lines.push(Line::default());
    }
    lines.extend(p.diff.lines().map(|l| diff_line(l, theme)));
    lines
}

/// The shadow run a proposal cites: agreement, then (full layout) every disagreement.
fn shadow_evidence(
    run: Option<&ShadowRun>,
    theme: &Theme,
    width: usize,
    compact: bool,
) -> Vec<Line<'static>> {
    let Some(run) = run else {
        return vec![Line::styled(
            "shadow run not loaded; press r to refresh",
            theme.dim,
        )];
    };
    let mut lines = wrap_kv(
        "shadow",
        &format!("{} · {} · {}", run.id, run.target, class_name(run.class)),
        theme.text,
        width,
        theme,
    );
    lines.extend(wrap_kv(
        "agreed",
        &format!(
            "{} of {} ({:.0}%)",
            run.agreed,
            run.samples,
            run.agreement * 100.0
        ),
        theme.bright,
        width,
        theme,
    ));
    if !compact {
        for d in run.details.iter().filter(|d| !d.agreed) {
            lines.extend(wrap_kv(
                &format!("✗ {}", truncate(&d.capture_id, 6)),
                &d.reason,
                theme.warn,
                width,
                theme,
            ));
        }
    }
    lines
}

fn compact_proposals(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = vec![rule(
        &format!("Proposals · {}", app.proposals.len()),
        area.width,
        theme,
    )];
    if app.proposals.is_empty() {
        lines.extend(empty_proposals(theme));
        return lines;
    }
    let room = 4.min(app.proposals.len());
    let start = app.proposal_selected.saturating_sub(room - 1);
    let title_width = usize::from(area.width).saturating_sub(1 + 9 + 7);
    for (i, p) in app.proposals.iter().enumerate().skip(start).take(room) {
        let selected = i == app.proposal_selected;
        let mut state = state_span(p.state, theme);
        state.content = format!("{:<9}", state.content).into();
        let line = Line::from(vec![
            Span::styled(if selected { "▸" } else { " " }, theme.local),
            state,
            Span::styled(
                format!("{:<title_width$}", truncate(&p.title, title_width)),
                theme.text,
            ),
            Span::styled(format!("{:>4} ev", p.evidence.len()), theme.dim),
        ]);
        lines.push(if selected {
            line.style(theme.selected)
        } else {
            line
        });
    }
    if let Some(p) = app.selected_proposal() {
        lines.push(rule(&truncate(&p.title, 60), area.width, theme));
        lines.extend(proposal_detail(app, p, theme, area.width, true));
    }
    lines.truncate(usize::from(area.height));
    lines
}

// ---------------------------------------------------------------------------------------
// Incidents

fn incident_state_span(s: IncidentState, theme: &Theme) -> Span<'static> {
    let style = match s {
        IncidentState::Open => theme.warn,
        IncidentState::Drafted => theme.local,
        IncidentState::Fixed => theme.ok,
        IncidentState::Dismissed => theme.dim,
    };
    Span::styled(incident_state_label(s), style)
}

fn incidents(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .spacing(1)
            .areas(area);
    let title = incidents_title(app);
    if app.incidents.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_incidents(theme))
                .wrap(Wrap { trim: false })
                .block(panel(&title, theme)),
            list,
        );
    } else {
        let right = |s: &'static str| Cell::from(Line::from(s).alignment(Alignment::Right));
        let header = Row::new(vec![
            Cell::from(""),
            Cell::from("kind"),
            Cell::from("title"),
            right("count"),
            right("seen"),
            Cell::from("state"),
        ])
        .style(theme.dim);
        let rows = app.incidents.iter().enumerate().map(|(i, x)| {
            let marker = if i == app.incident_selected {
                "▸"
            } else {
                " "
            };
            Row::new(vec![
                Cell::from(Span::styled(marker, theme.local)),
                Cell::from(Span::styled(incident_kind_label(x.kind), theme.dim)),
                Cell::from(Span::styled(x.title.clone(), theme.text)),
                Cell::from(
                    Line::styled(format!("×{}", x.count), theme.text).alignment(Alignment::Right),
                ),
                Cell::from(
                    Line::styled(fmt_age(app.now_ms, x.last_seen_ms), theme.dim)
                        .alignment(Alignment::Right),
                ),
                Cell::from(incident_state_span(x.state, theme)),
            ])
        });
        let widths = [
            Constraint::Length(1),
            Constraint::Length(15),
            Constraint::Fill(1),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Length(9),
        ];
        let table = Table::new(rows, widths)
            .header(header)
            .column_spacing(1)
            .row_highlight_style(theme.selected)
            .block(panel(&title, theme));
        let mut state = TableState::new().with_selected(Some(app.incident_selected));
        frame.render_stateful_widget(table, list, &mut state);
    }
    let (detail_title, lines) = match app.selected_incident() {
        Some(i) => (
            format!("Incident {}", i.id),
            incident_detail(app, i, theme, detail.width.saturating_sub(4), false),
        ),
        None => ("Incident".to_owned(), Vec::new()),
    };
    let scroll = app
        .incident_scroll
        .min(u16::try_from(lines.len().saturating_sub(1)).unwrap_or(u16::MAX));
    let block = panel(&detail_title, theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(block),
        detail,
    );
}

fn incidents_title(app: &App) -> String {
    let open = app
        .incidents
        .iter()
        .filter(|i| i.state == IncidentState::Open)
        .count();
    format!("Incidents · {} · {open} open", app.incidents.len())
}

fn empty_incidents(theme: &Theme) -> Vec<Line<'static>> {
    vec![
        Line::styled("No incidents.", theme.bright),
        Line::styled(
            "When Turbid meets something it cannot handle, it shows up here with a redacted fixture.",
            theme.dim,
        ),
    ]
}

/// Title, state, versions and trace id, then the redacted fixture pretty-printed.
fn incident_detail(
    app: &App,
    i: &Incident,
    theme: &Theme,
    width: u16,
    compact: bool,
) -> Vec<Line<'static>> {
    let width = usize::from(width);
    let kv = |k: &str, v: &str, style: Style| wrap_kv(k, v, style, width, theme);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if !compact {
        lines.extend(
            wrap_words(&i.title, width)
                .into_iter()
                .map(|l| Line::styled(l, theme.bright)),
        );
    }
    lines.push(Line::from(vec![
        Span::styled(incident_kind_label(i.kind), theme.text),
        Span::styled(" · ", theme.dim),
        incident_state_span(i.state, theme),
        Span::styled(format!(" · ×{}", i.count), theme.text),
    ]));
    if !compact {
        lines.push(Line::default());
    }
    lines.extend(kv(
        "seen",
        &format!(
            "first {} ago · last {} ago",
            fmt_age(app.now_ms, i.first_seen_ms),
            fmt_age(app.now_ms, i.last_seen_ms)
        ),
        theme.text,
    ));
    lines.extend(kv(
        "trace",
        i.trace_id.as_deref().unwrap_or("–"),
        if i.trace_id.is_some() {
            theme.text
        } else {
            theme.dim
        },
    ));
    let v = &i.versions;
    lines.extend(kv(
        "versions",
        &format!(
            "turbid {} · claude {} · backend {}",
            if v.turbid.is_empty() {
                "–"
            } else {
                &v.turbid
            },
            v.claude_code.as_deref().unwrap_or("–"),
            v.backend.as_deref().unwrap_or("–")
        ),
        theme.text,
    ));
    if !compact {
        lines.extend(kv("sig", &i.signature, theme.dim));
        lines.push(Line::default());
        lines.push(Line::styled("fixture (redacted)", theme.bright));
    }
    match i
        .fixture
        .as_ref()
        .and_then(|f| serde_json::to_string_pretty(f).ok())
    {
        Some(json) => lines.extend(json.lines().map(|l| Line::styled(l.to_owned(), theme.text))),
        None => lines.push(Line::styled("no fixture recorded", theme.dim)),
    }
    lines
}

fn compact_incidents(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = vec![rule(&incidents_title(app), area.width, theme)];
    if app.incidents.is_empty() {
        lines.extend(empty_incidents(theme));
        return lines;
    }
    let room = 4.min(app.incidents.len());
    let start = app.incident_selected.saturating_sub(room - 1);
    let title_width = usize::from(area.width).saturating_sub(1 + 15 + 6 + 10);
    for (i, x) in app.incidents.iter().enumerate().skip(start).take(room) {
        let selected = i == app.incident_selected;
        let mut state = incident_state_span(x.state, theme);
        state.content = format!("{:<10}", state.content).into();
        let line = Line::from(vec![
            Span::styled(if selected { "▸" } else { " " }, theme.local),
            Span::styled(format!("{:<15}", incident_kind_label(x.kind)), theme.dim),
            Span::styled(
                format!("{:<title_width$}", truncate(&x.title, title_width)),
                theme.text,
            ),
            Span::styled(format!("{:>5} ", format!("×{}", x.count)), theme.text),
            state,
        ]);
        lines.push(if selected {
            line.style(theme.selected)
        } else {
            line
        });
    }
    if let Some(i) = app.selected_incident() {
        lines.push(rule(&truncate(&i.title, 60), area.width, theme));
        let detail = incident_detail(app, i, theme, area.width, true);
        let skip = usize::from(app.incident_scroll).min(detail.len().saturating_sub(1));
        lines.extend(detail.into_iter().skip(skip));
    }
    lines.truncate(usize::from(area.height));
    lines
}

// ---------------------------------------------------------------------------------------
// Plugins

/// A plugin's state in one route: loads, left out by `[claude_plugins]`, or off in Claude
/// Code's own settings.
fn route_span(p: &ClaudePlugin, list: PluginList, app: &App, theme: &Theme) -> Span<'static> {
    if !p.enabled {
        Span::styled("off", theme.dim)
    } else if list.contains(&app.plugin_config, p, &app.plugins) {
        Span::styled("left out", theme.warn)
    } else if list == PluginList::LocalOff {
        Span::styled("loads", theme.local)
    } else {
        Span::styled("loads", theme.claude)
    }
}

fn mcp_span(p: &ClaudePlugin, app: &App, theme: &Theme) -> Span<'static> {
    if p.mcp.is_empty() {
        Span::styled("-", theme.dim)
    } else if PluginList::LocalMcp.contains(&app.plugin_config, p, &app.plugins) {
        Span::styled(format!("{} on", p.mcp.len()), theme.local)
    } else {
        Span::styled(format!("{} off", p.mcp.len()), theme.dim)
    }
}

/// Tokens of skill listing the plugins add to a local-only run.
fn local_tokens(app: &App) -> usize {
    app.plugins
        .plugins
        .iter()
        .filter(|p| {
            p.enabled && !PluginList::LocalOff.contains(&app.plugin_config, p, &app.plugins)
        })
        .map(ClaudePlugin::listing_tokens)
        .sum()
}

fn plugins_title(app: &App) -> String {
    let tokens = local_tokens(app);
    let of = app.local_window.map_or(String::new(), |w| {
        format!(" ({}% of {w})", tokens * 100 / (w as usize).max(1))
    });
    format!(
        "Plugins · {} · local listing ~{tokens} tokens{of}",
        app.plugins.plugins.len()
    )
}

fn empty_plugins(theme: &Theme) -> Vec<Line<'static>> {
    vec![
        Line::styled("No Claude Code plugins.", theme.bright),
        Line::styled(
            "Plugins you install with /plugin in Claude Code, or turn on for your claude.ai account, show up here.",
            theme.dim,
        ),
    ]
}

fn plugins(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
            .spacing(1)
            .areas(area);
    let title = plugins_title(app);
    if app.plugins.plugins.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_plugins(theme))
                .wrap(Wrap { trim: false })
                .block(panel(&title, theme)),
            list,
        );
    } else {
        let right = |s: &'static str| Cell::from(Line::from(s).alignment(Alignment::Right));
        let header = Row::new(vec![
            Cell::from(""),
            Cell::from("plugin"),
            Cell::from("from"),
            Cell::from("claude"),
            Cell::from("local"),
            Cell::from("mcp"),
            right("tokens"),
        ])
        .style(theme.dim);
        let rows = app.plugins.plugins.iter().enumerate().map(|(i, p)| {
            let marker = if i == app.plugin_selected { "▸" } else { " " };
            Row::new(vec![
                Cell::from(Span::styled(marker, theme.local)),
                Cell::from(Span::styled(p.name.clone(), theme.text)),
                Cell::from(Span::styled(truncate(p.origin.label(), 10), theme.dim)),
                Cell::from(route_span(p, PluginList::ClaudeOff, app, theme)),
                Cell::from(route_span(p, PluginList::LocalOff, app, theme)),
                Cell::from(mcp_span(p, app, theme)),
                Cell::from(
                    Line::styled(format!("~{}", p.listing_tokens()), theme.text)
                        .alignment(Alignment::Right),
                ),
            ])
        });
        let widths = [
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(10),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(6),
            Constraint::Length(7),
        ];
        let table = Table::new(rows, widths)
            .header(header)
            .column_spacing(1)
            .row_highlight_style(theme.selected)
            .block(panel(&title, theme));
        let mut state = TableState::new().with_selected(Some(app.plugin_selected));
        frame.render_stateful_widget(table, list, &mut state);
    }
    let (detail_title, lines) = match app.selected_plugin() {
        Some(p) => (p.id(), plugin_detail(app, p, theme)),
        None => ("Plugin".to_owned(), Vec::new()),
    };
    let block = panel(&detail_title, theme).padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        detail,
    );
}

fn plugin_detail(app: &App, p: &ClaudePlugin, theme: &Theme) -> Vec<Line<'static>> {
    let kv = |k: &str, v: String, style| {
        Line::from(vec![
            Span::styled(format!("{k:<9}"), theme.dim),
            Span::styled(v, style),
        ])
    };
    let mut lines = Vec::new();
    if let Some(d) = &p.description {
        lines.push(Line::styled(d.clone(), theme.text));
        lines.push(Line::default());
    }
    if let Some(v) = &p.version {
        lines.push(kv("version", v.clone(), theme.text));
    }
    let names = |items: &[turbid_core::claude_plugins::Component]| {
        if items.is_empty() {
            "-".to_owned()
        } else {
            items
                .iter()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    lines.push(kv("skills", names(&p.skills), theme.text));
    if !p.commands.is_empty() {
        lines.push(kv("commands", names(&p.commands), theme.text));
    }
    if !p.agents.is_empty() {
        lines.push(kv("agents", names(&p.agents), theme.text));
    }
    if !p.hook_events.is_empty() {
        let mut hooks = p.hook_events.join(", ");
        if p.injects_context() {
            hooks.push_str(" (can add text of unknown size)");
        }
        lines.push(kv("hooks", hooks, theme.text));
    }
    if !p.mcp.is_empty() {
        let on = PluginList::LocalMcp.contains(&app.plugin_config, p, &app.plugins);
        let servers = p
            .mcp
            .iter()
            .map(|m| {
                if m.needs_user_config() {
                    format!("{} ({}, needs plugin settings)", m.name, m.transport())
                } else {
                    format!("{} ({})", m.name, m.transport())
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(kv("mcp", servers, theme.text));
        lines.push(kv(
            "",
            if on {
                "starts in local-only runs".to_owned()
            } else {
                "stays off in local-only runs".to_owned()
            },
            if on { theme.local } else { theme.dim },
        ));
    }
    lines.push(kv(
        "listing",
        format!("~{} tokens", p.listing_tokens()),
        theme.text,
    ));
    if !p.enabled {
        lines.push(Line::default());
        lines.push(Line::styled(
            "Off in Claude Code's own settings: turn it on there with /plugin.".to_owned(),
            theme.warn,
        ));
    }
    for n in &p.notes {
        lines.push(Line::default());
        lines.push(Line::styled(n.clone(), theme.warn));
    }
    lines.push(Line::default());
    lines.push(Line::styled(
        "Changes are saved to config.toml and apply from the next turbid run.".to_owned(),
        theme.dim,
    ));
    lines
}

fn compact_plugins(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = vec![rule(&plugins_title(app), area.width, theme)];
    if app.plugins.plugins.is_empty() {
        lines.extend(empty_plugins(theme));
        return lines;
    }
    let room = usize::from(area.height)
        .saturating_sub(5)
        .clamp(1, 12)
        .min(app.plugins.plugins.len());
    let start = app.plugin_selected.saturating_sub(room - 1);
    let name_width = usize::from(area.width).saturating_sub(1 + 9 + 9 + 7 + 7);
    for (i, p) in app
        .plugins
        .plugins
        .iter()
        .enumerate()
        .skip(start)
        .take(room)
    {
        let selected = i == app.plugin_selected;
        let pad = |mut sp: Span<'static>, w: usize| {
            sp.content = format!("{:<w$}", sp.content).into();
            sp
        };
        let line = Line::from(vec![
            Span::styled(if selected { "▸" } else { " " }, theme.local),
            Span::styled(
                format!("{:<name_width$}", truncate(&p.name, name_width)),
                theme.text,
            ),
            pad(route_span(p, PluginList::ClaudeOff, app, theme), 9),
            pad(route_span(p, PluginList::LocalOff, app, theme), 9),
            pad(mcp_span(p, app, theme), 7),
            Span::styled(
                format!("{:>6}", format!("~{}", p.listing_tokens())),
                theme.text,
            ),
        ]);
        lines.push(if selected {
            line.style(theme.selected)
        } else {
            line
        });
    }
    if let Some(p) = app.selected_plugin() {
        lines.push(rule(&p.id(), area.width, theme));
        lines.extend(plugin_detail(app, p, theme));
    }
    lines.truncate(usize::from(area.height));
    lines
}

// ---------------------------------------------------------------------------------------
// Onboarding

fn onboarding(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    status: Option<&StatusReport>,
    theme: &Theme,
) {
    let has_daemon = status.is_some();
    let has_config = match status {
        Some(_) => false,
        None => app.config_present == Some(true),
    };
    let steps: [(bool, &str, &str, String); 3] = [
        (
            has_config,
            "Write a config with your local model",
            "turbid init",
            if has_daemon {
                "The daemon is up but has no backend. After init, restart it so it loads the config.".to_owned()
            } else if has_config {
                "Config found.".to_owned()
            } else {
                "Finds Ollama or llama.cpp on this machine and writes ~/.config/turbid/config.toml.".to_owned()
            },
        ),
        (
            has_daemon,
            "Start the daemon",
            "turbid daemon",
            if let Some(s) = status {
                format!("Daemon v{} is running.", s.daemon_version)
            } else {
                format!("No daemon answers on {}. Retrying every 2 s.", app.socket)
            },
        ),
        (
            false,
            "Launch Claude Code through Turbid",
            "turbid run",
            "Claude Code then hands codebase exploration and first-pass reviews to your local model.".to_owned(),
        ),
    ];
    let next = steps.iter().position(|s| !s.0);

    let mut lines = vec![
        Line::from(vec![
            Span::styled(" turbid ", theme.badge),
            Span::styled("  first run", theme.dim),
        ]),
        Line::default(),
        Line::styled(
            "Three steps until Claude Code can use your local models.",
            theme.bright,
        ),
        Line::default(),
    ];
    for (i, (done, title, command, detail)) in steps.iter().enumerate() {
        let (mark, style) = if *done {
            ("✓", theme.ok)
        } else if next == Some(i) {
            ("▸", theme.local)
        } else {
            ("·", theme.dim)
        };
        let title_style = if *done { theme.dim } else { theme.bright };
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark} "), style),
            Span::styled(format!("{} · ", i + 1), theme.dim),
            Span::styled((*title).to_owned(), title_style),
        ]));
        lines.push(Line::from(vec![
            Span::raw("       "),
            Span::styled("$ ", theme.dim),
            Span::styled((*command).to_owned(), theme.local.patch(theme.bright)),
        ]));
        lines.push(Line::from(vec![
            Span::raw("       "),
            Span::styled(detail.clone(), theme.dim),
        ]));
        lines.push(Line::default());
    }
    if let Some(error) = &app.error {
        lines.push(Line::from(vec![
            Span::styled("✗ ", theme.fail),
            Span::styled(error.clone(), theme.fail),
        ]));
    }

    let [body, footer] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(inset(area, 1, 0));
    let width = body.width.min(96);
    let height = (lines.len() as u16).min(body.height);
    let top = body.y + (body.height - height) / 3;
    let left = body.x + (body.width - width) / 2;
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }),
        Rect::new(left, top, width, height),
    );
    frame.render_widget(
        Paragraph::new(key_hints(
            &[("r", "retry now"), ("?", "help"), ("q", "quit")],
            theme,
        )),
        footer,
    );
}

// ---------------------------------------------------------------------------------------
// Help

fn help(frame: &mut Frame, area: Rect, app: &App, theme: &Theme) {
    let pause = if app.local_paused() {
        "resume local models"
    } else {
        "pause local models; Claude does the work"
    };
    let keys: [(&str, &str); 20] = [
        ("1", "Overview"),
        ("2", "Traffic"),
        ("3", "Probes"),
        ("4", "Proposals"),
        ("5", "Incidents"),
        ("6", "Plugins"),
        ("tab", "switch screen"),
        ("↑↓ j k", "select a row"),
        ("/", "filter requests (Traffic)"),
        ("p", pause),
        ("r", "refresh now"),
        ("r", "re-probe the selected target (Probes)"),
        ("a x", "approve / reject, then y (Proposals)"),
        ("d", "dismiss, then y (Incidents)"),
        ("i", "show the turbid improve command (Incidents)"),
        ("pgup pgdn", "scroll the incident detail"),
        ("l c m", "toggle local / Claude / MCP (Plugins)"),
        ("esc", "dismiss an error"),
        ("?", "this help"),
        ("q", "quit"),
    ];
    let mut lines: Vec<Line> = keys
        .iter()
        .map(|(k, what)| {
            Line::from(vec![
                Span::styled(format!("  {k:<10}"), theme.key),
                Span::styled((*what).to_owned(), theme.text),
            ])
        })
        .collect();
    lines.push(Line::default());
    lines.push(Line::styled("  Any key closes this help.", theme.dim));
    let width = 60.min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(panel("Keys", theme)), rect);
}

// ---------------------------------------------------------------------------------------
// Formatting

fn inset(area: Rect, horizontal: u16, vertical: u16) -> Rect {
    let w = area.width.saturating_sub(horizontal * 2);
    let h = area.height.saturating_sub(vertical * 2);
    Rect::new(
        area.x + horizontal.min(area.width / 2),
        area.y + vertical.min(area.height / 2),
        w,
        h,
    )
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn mode_label(m: Mode) -> &'static str {
    match m {
        Mode::Auto => "AUTO",
        Mode::Pin => "PIN",
        Mode::PreferLocal => "PREFER-LOCAL",
    }
}

fn auth_label(a: AuthMode) -> &'static str {
    match a {
        AuthMode::Subscription => "subscription",
        AuthMode::ApiKey => "api-key",
    }
}

fn kind_label(k: BackendKind) -> &'static str {
    match k {
        BackendKind::Ollama => "ollama",
        BackendKind::LlamaCpp => "llama.cpp",
        BackendKind::Vllm => "vllm",
        BackendKind::Sglang => "sglang",
        BackendKind::LmStudio => "lm-studio",
        BackendKind::Anthropic => "anthropic",
        BackendKind::Openai => "openai",
        BackendKind::Qe => "qe",
    }
}

fn self_repair_label(v: SelfRepair) -> &'static str {
    match v {
        SelfRepair::Off => "off",
        SelfRepair::Manual => "manual",
        SelfRepair::Scheduled => "scheduled",
    }
}

fn self_update_label(v: SelfUpdate) -> &'static str {
    match v {
        SelfUpdate::Off => "off",
        SelfUpdate::Notify => "notify",
        SelfUpdate::Auto => "auto",
    }
}

/// `950`, `1.9k`, `22.7k`, `1.28M`.
pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..999_950 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// `3ms`, `512ms`, `2.4s`, `1m05s`.
pub fn fmt_ms(ms: u32) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", f64::from(ms) / 1e3),
        _ => format!("{}m{:02}s", ms / 60_000, (ms / 1_000) % 60),
    }
}

/// `45s`, `12m`, `2h14m`, `3d4h`.
pub fn fmt_uptime(s: u64) -> String {
    match s {
        0..60 => format!("{s}s"),
        60..3_600 => format!("{}m", s / 60),
        3_600..86_400 => format!("{}h{:02}m", s / 3_600, (s / 60) % 60),
        _ => format!("{}d{}h", s / 86_400, (s / 3_600) % 24),
    }
}

/// `32k`, `128k`, `1M`.
pub fn fmt_ctx(tokens: u32) -> String {
    if tokens >= 1 << 20 && tokens.is_multiple_of(1 << 20) {
        format!("{}M", tokens >> 20)
    } else {
        format!("{}k", tokens / 1024)
    }
}

/// `$0.42`; four decimals under a cent so small savings do not read as zero.
pub fn fmt_usd(v: f64) -> String {
    if v > 0.0 && v < 0.01 {
        format!("${v:.4}")
    } else {
        format!("${v:.2}")
    }
}

/// `HH:MM:SS` of a Unix-ms timestamp at the given UTC offset.
pub fn fmt_clock(ts_ms: i64, utc_offset_s: i32) -> String {
    let secs = (ts_ms.div_euclid(1000) + i64::from(utc_offset_s)).rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(1_900), "1.9k");
        assert_eq!(fmt_tokens(22_700), "22.7k");
        assert_eq!(fmt_tokens(999_999), "1.00M");
        assert_eq!(fmt_tokens(1_280_000), "1.28M");
        assert_eq!(fmt_ms(3), "3ms");
        assert_eq!(fmt_ms(2_400), "2.4s");
        assert_eq!(fmt_ms(65_000), "1m05s");
        assert_eq!(fmt_uptime(45), "45s");
        assert_eq!(fmt_uptime(8049), "2h14m");
        assert_eq!(fmt_uptime(3 * 86_400 + 4 * 3600), "3d4h");
        assert_eq!(fmt_ctx(32768), "32k");
        assert_eq!(fmt_ctx(1 << 20), "1M");
        assert_eq!(fmt_usd(0.004), "$0.0040");
        assert_eq!(fmt_usd(3.125), "$3.12");
        assert_eq!(fmt_usd(0.0), "$0.00");
        assert_eq!(fmt_clock(1_796_935_200_000, 0), "20:40:00");
        assert_eq!(fmt_clock(1_796_935_200_000, -3 * 3600), "17:40:00");
        assert_eq!(truncate("abcdef", 4), "abc…");
    }

    #[test]
    fn signals_give_detail_rows_and_compact_markers_only_when_set() {
        use turbid_core::protocol::{PrefixMissCause, PrefixReuse, Signals};
        let none = Signals::default();
        assert!(signal_rows(&none).is_empty());
        assert_eq!(signal_marker(&none), None);
        let s = Signals {
            served_context: Some(4096),
            served_below_config: true,
            truncation_suspected: true,
            command_risk: Some(
                "blocked destructive: deletes outside the workspace (h:1a2b3c4d)".into(),
            ),
            schema_dropped: vec!["patternProperties".into(), "not".into()],
            prefix: Some(PrefixReuse {
                reused_tokens: 100,
                total_tokens: 21000,
                cause: Some(PrefixMissCause::SystemChanged),
                reported_cache_read: None,
            }),
        };
        let rows: Vec<(&str, String)> = signal_rows(&s);
        assert_eq!(
            rows,
            vec![
                ("served", "4096 · below the configured context".to_owned()),
                (
                    "truncated",
                    "suspected · the server may have cut the prompt".to_owned()
                ),
                (
                    "risk",
                    "blocked destructive: deletes outside the workspace (h:1a2b3c4d)".to_owned()
                ),
                ("schema", "dropped patternProperties, not".to_owned()),
                (
                    "prefix",
                    "miss · system_changed · 20900 of 21000 tokens reprocessed".to_owned()
                ),
            ]
        );
        assert_eq!(signal_marker(&s).as_deref(), Some("trunc? risk miss"));
        let hit = Signals {
            served_context: Some(32768),
            prefix: Some(PrefixReuse {
                reused_tokens: 18200,
                total_tokens: 21000,
                cause: None,
                reported_cache_read: Some(18000),
            }),
            ..Signals::default()
        };
        assert_eq!(
            signal_rows(&hit),
            vec![
                ("served", "32768".to_owned()),
                (
                    "prefix",
                    "reused 18200 of 21000 tokens · server cached 18000".to_owned()
                ),
            ]
        );
        assert_eq!(signal_marker(&hit), None);
    }
}
