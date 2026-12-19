//! The C4 screens with their colours: every cell's text plus a marker wherever the style
//! (foreground, background, modifiers) changes, so a colour or weight regression fails like a
//! text one. Each scene at 80×24, 120×40 and 200×60 in the dark theme, and at 120×40 with
//! `NO_COLOR`. Review a change with `cargo insta review`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Msg, PROMPT_ARM_MS, update};
use turbid_chat::view;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{Inbound, InitInfo};
use turbid_tui::theme::ChatTheme;

fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../turbid-engine/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["dir"] == "out")
        .map(|v| v["line"].clone())
        .map(|v| {
            serde_json::from_str(
                &v.to_string()
                    .replace("/tmp/probe3/", "/nonexistent/turbid-test/"),
            )
            .unwrap()
        })
        .collect()
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn key(code: KeyCode, m: KeyModifiers) -> Msg {
    Msg::Key(KeyEvent::new(code, m))
}

fn typed(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
}

fn attach(s: &mut ChatState, route: &str) {
    update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(s, Msg::Engine(EngineEvent::Switched));
    let init: InitInfo = serde_json::from_value(json!({
        "commands": [{"name": "compact", "description": "Clear history but keep a summary", "argumentHint": ""}],
        "models": [{"value": "opus", "displayName": "Opus", "description": "Most capable"},
                   {"value": "sonnet", "displayName": "Sonnet", "description": "Fast"}],
    }))
    .unwrap();
    update(s, Msg::Engine(EngineEvent::Ready(Box::new(init))));
}

fn chat(theme: ChatTheme) -> ChatState {
    let mut s = ChatState::new(theme, "claude");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    attach(&mut s, "claude");
    update(
        &mut s,
        line(json!({"type": "system", "subtype": "init", "session_id": "sess-1", "model": "opus"})),
    );
    s
}

/// A finished Write turn (the recorded one), then a local turn with a markdown answer, so
/// the right column has routes, pace and context, and the rail has both colours.
fn conversation(theme: ChatTheme) -> ChatState {
    let mut s = chat(theme);
    typed(&mut s, "Create hello.txt with hi");
    update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    let lines = fixture("turn_tool.jsonl");
    for v in lines {
        let ask = v["type"] == "control_request";
        update(&mut s, line(v));
        if ask {
            let t = s.now_ms + PROMPT_ARM_MS;
            update(&mut s, Msg::Tick(t));
            update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
        }
    }
    typed(&mut s, "/route local:qwen ");
    update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    attach(&mut s, "local:qwen");
    typed(&mut s, "summarize");
    update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m9", "content": [{"type": "text",
            "text": "## Summary\n\n- wrote `hello.txt`\n- **one** line\n\n| file | lines |\n|---|---:|\n| hello.txt | 1 |"}],
            "usage": {"input_tokens": 12000, "output_tokens": 40}}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "result", "subtype": "success", "duration_ms": 800, "total_cost_usd": 0.0, "usage": {"output_tokens": 40}}),
        ),
    );
    s
}

fn render(s: &mut ChatState, w: u16, h: u16) -> Buffer {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    update(s, Msg::Resize(w, h));
    t.draw(|f| view::draw(f, s)).unwrap();
    t.backend().buffer().clone()
}

fn color(c: Option<Color>) -> String {
    match c {
        None | Some(Color::Reset) => "-".to_owned(),
        Some(Color::Rgb(r, g, b)) => format!("{r:02x}{g:02x}{b:02x}"),
        Some(Color::Indexed(i)) => format!("i{i}"),
        Some(other) => format!("{other:?}").to_lowercase(),
    }
}

fn marker(st: Style) -> String {
    let mut m = String::new();
    for (flag, c) in [
        (Modifier::BOLD, 'b'),
        (Modifier::DIM, 'd'),
        (Modifier::ITALIC, 'i'),
        (Modifier::UNDERLINED, 'u'),
        (Modifier::REVERSED, 'r'),
        (Modifier::CROSSED_OUT, 'x'),
    ] {
        if st.add_modifier.contains(flag) {
            m.push(c);
        }
    }
    format!(
        "⟦{}/{}{}{}⟧",
        color(st.fg),
        color(st.bg),
        if m.is_empty() { "" } else { " " },
        m
    )
}

/// Text with a style marker at the start of each row and wherever the style changes.
fn styled(b: &Buffer) -> String {
    let w = b.area.width as usize;
    b.content
        .chunks(w)
        .map(|row| {
            let mut out = String::new();
            let mut last: Option<Style> = None;
            for c in row {
                let st = c.style();
                if last != Some(st) {
                    out.push_str(&marker(st));
                    last = Some(st);
                }
                out.push_str(c.symbol());
            }
            out.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

type Scene = fn(ChatTheme) -> ChatState;

fn scenes() -> Vec<(&'static str, Scene)> {
    vec![
        ("timeline_and_panel", conversation as Scene),
        ("goal_active", |t| {
            let mut s = conversation(t);
            update(
                &mut s,
                line(
                    serde_json::json!({"type": "active_goal", "session_id": "s1",
                    "value": {"condition": "all tests in crates/turbid-chat pass",
                        "iterations": 2, "last_reason": "two snapshots still differ"}}),
                ),
            );
            s
        }),
        ("command_menu", |t| {
            let mut s = conversation(t);
            typed(&mut s, "/m");
            s
        }),
        ("model_picker", |t| {
            let mut s = conversation(t);
            typed(&mut s, "/model ");
            update(&mut s, key(KeyCode::Backspace, KeyModifiers::NONE));
            update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
            s
        }),
        ("find", |t| {
            let mut s = conversation(t);
            update(&mut s, key(KeyCode::Char('f'), KeyModifiers::CONTROL));
            typed(&mut s, "hello");
            s
        }),
        ("history_search", |t| {
            let mut s = conversation(t);
            update(&mut s, key(KeyCode::Char('r'), KeyModifiers::CONTROL));
            typed(&mut s, "sum");
            s
        }),
        ("open_tool_with_diff", |t| {
            let mut s = conversation(t);
            update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
            update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
            update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
            s
        }),
        ("permission_with_diff", |t| {
            let mut s = chat(t);
            typed(&mut s, "Create hello.txt with hi");
            update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
            for v in fixture("turn_tool.jsonl") {
                let ask = v["type"] == "control_request";
                update(&mut s, line(v));
                if ask {
                    break;
                }
            }
            s
        }),
    ]
}

#[test]
fn c4_screens_in_colour_at_three_sizes() {
    for (name, scene) in scenes() {
        for (w, h) in [(80u16, 24u16), (120, 40), (200, 60)] {
            let mut s = scene(ChatTheme::dark());
            let b = render(&mut s, w, h);
            insta::assert_snapshot!(format!("{name}_{w}x{h}"), styled(&b));
        }
        let mut s = scene(ChatTheme::plain());
        let b = render(&mut s, 120, 40);
        insta::assert_snapshot!(format!("{name}_no_color_120x40"), styled(&b));
    }
}
