//! Drawing. [`draw`] renders the whole screen from an [`App`]; it reads no clock, file or
//! socket, so a given `App` and terminal size always draw the same frame.

use crate::app::{App, Screen, Totals, is_kept_local};
use crate::theme::Theme;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use turbid_core::config::{AuthMode, BackendKind, Features, Mode, SelfRepair, SelfUpdate};
use turbid_core::protocol::{BackendStatus, StatusReport, TraceRecord, Verdict};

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
    tab_line(frame, tabs, app.screen, theme);
    frame.render_widget(Paragraph::new(notices), notice_area);
    match app.screen {
        Screen::Overview => overview(frame, body, app, status, theme),
        Screen::Traffic => traffic(frame, body, app, theme),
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

fn tab_line(frame: &mut Frame, area: Rect, screen: Screen, theme: &Theme) {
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
    ]);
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
    let line = if app.filter_editing {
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
        let mut keys: Vec<(&str, &str)> = vec![("1", "Overview"), ("2", "Traffic")];
        if app.screen == Screen::Traffic && !app.compact {
            keys.push(("↑↓", "select"));
            keys.push(("/", "filter"));
        }
        if app.screen == Screen::Traffic && app.compact {
            keys.push(("/", "filter"));
        }
        keys.extend([("p", pause), ("r", "refresh"), ("?", "help"), ("q", "quit")]);
        if app.compact {
            keys.retain(|(k, _)| *k != "r");
        }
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

    let today_height = if app.last_incident.is_some() { 9 } else { 7 };
    let [today_area, features_area] =
        Layout::vertical([Constraint::Length(today_height), Constraint::Fill(1)]).areas(right);
    today(frame, today_area, app, theme);
    features(frame, features_area, &status.features, theme);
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
    } else if status.gpu_paused.is_some() || paused_detail {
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
    match detail {
        Some(d) if !d.is_empty() => Some(d),
        _ if b.enabled && status.gpu_paused.is_some() => status.gpu_paused.clone(),
        _ => None,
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
    if let Some(i) = &app.last_incident {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled("! ", theme.warn),
            Span::styled(format!("incident {} ×{}", i.title, i.count), theme.text),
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
    if let Some(e) = &t.escalated_to {
        lines.extend(kv("escalated", e.clone(), theme.claude));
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
    let line = Line::from(vec![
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
    let keys: [(&str, &str); 10] = [
        ("1", "Overview"),
        ("2", "Traffic"),
        ("tab", "switch screen"),
        ("↑↓ j k", "select a request (Traffic)"),
        ("/", "filter requests (Traffic)"),
        ("p", pause),
        ("r", "refresh now"),
        ("esc", "dismiss an error"),
        ("?", "this help"),
        ("q", "quit"),
    ];
    let mut lines: Vec<Line> = keys
        .iter()
        .map(|(k, what)| {
            Line::from(vec![
                Span::styled(format!("  {k:<8}"), theme.key),
                Span::styled((*what).to_owned(), theme.text),
            ])
        })
        .collect();
    lines.push(Line::default());
    lines.push(Line::styled("  Any key closes this help.", theme.dim));
    let width = 56.min(area.width);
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
}
