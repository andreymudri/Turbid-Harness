//! Screens of the chat drawn into a `TestBackend` and compared as text, at 80×24, 120×40 and
//! 200×60, with colour checked on the buffer cells.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Msg, update};
use turbid_chat::view;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::{AMBER, ChatTheme, TEAL};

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
        // Keep the tests off the real file system: the recorded path may exist here.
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

fn chat(theme: ChatTheme, route: &str) -> ChatState {
    let mut s = ChatState::new(theme, route);
    update(
        &mut s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    s
}

fn send(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        update(
            s,
            Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
        );
    }
    update(
        s,
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    );
}

fn render(s: &mut ChatState, w: u16, h: u16) -> Buffer {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    update(s, Msg::Resize(w, h));
    t.draw(|f| view::draw(f, s)).unwrap();
    t.backend().buffer().clone()
}

fn text(b: &Buffer) -> String {
    let w = b.area.width as usize;
    b.content
        .chunks(w)
        .map(|row| {
            row.iter()
                .map(|c| c.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The recorded Write turn, stopped while the permission panel is open.
fn asking(theme: ChatTheme) -> ChatState {
    let mut s = chat(theme, "claude");
    send(&mut s, "Create hello.txt with hi");
    for v in fixture("turn_tool.jsonl") {
        let ask = v["type"] == "control_request";
        update(&mut s, line(v));
        if ask {
            break;
        }
    }
    s
}

/// The recorded Write turn, finished.
fn finished(theme: ChatTheme) -> ChatState {
    let mut s = asking(theme);
    let t = s.now_ms + turbid_chat::state::PROMPT_ARM_MS;
    update(&mut s, Msg::Tick(t));
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    );
    let lines = fixture("turn_tool.jsonl");
    let at = lines
        .iter()
        .position(|v| v["type"] == "control_request")
        .unwrap();
    for v in lines.into_iter().skip(at + 1) {
        update(&mut s, line(v));
    }
    s
}

#[test]
fn permission_panel_at_three_sizes() {
    for (w, h) in [(80, 24), (120, 40), (200, 60)] {
        let mut s = asking(ChatTheme::plain());
        let b = render(&mut s, w, h);
        insta::assert_snapshot!(format!("asking_{w}x{h}"), text(&b));
    }
}

#[test]
fn finished_turn_at_three_sizes() {
    for (w, h) in [(80, 24), (120, 40), (200, 60)] {
        let mut s = finished(ChatTheme::plain());
        let b = render(&mut s, w, h);
        insta::assert_snapshot!(format!("finished_{w}x{h}"), text(&b));
    }
}

#[test]
fn markdown_parity() {
    let md = "# Heading one\n\n## Heading two\n\nA paragraph with **bold**, *italic*, `code` and a [link](https://example.com).\n\n1. first\n2. second\n   - nested bullet\n   - another\n\n- [x] done task\n- [ ] open task\n\n> a quoted line\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n| name | value |\n|------|------:|\n| alpha | 1 |\n| beta | 22 |\n\n---\n\nThe end.";
    let mut s = chat(ChatTheme::plain(), "claude");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": md}]}}),
        ),
    );
    let b = render(&mut s, 80, 50);
    insta::assert_snapshot!("markdown_80x50", text(&b));
}

#[test]
fn route_colours_and_no_color() {
    let mut s = finished(ChatTheme::dark());
    let b = render(&mut s, 80, 24);
    let bottom = b.area.height - 1;
    assert_eq!(b[(1, bottom)].bg, AMBER, "claude badge is amber");
    let mut l = chat(ChatTheme::dark(), "local:qwen");
    let b = render(&mut l, 80, 24);
    assert_eq!(b[(1, bottom)].bg, TEAL, "local badge is teal");

    let mut p = finished(ChatTheme::plain());
    let b = render(&mut p, 80, 24);
    for c in &b.content {
        assert_eq!(
            c.fg,
            ratatui::style::Color::Reset,
            "NO_COLOR: no foreground at {:?}",
            c.symbol()
        );
        assert_eq!(
            c.bg,
            ratatui::style::Color::Reset,
            "NO_COLOR: no background at {:?}",
            c.symbol()
        );
    }
}

#[test]
fn streaming_text_shows_before_the_block_ends() {
    let mut s = chat(ChatTheme::plain(), "claude");
    send(&mut s, "hi");
    for ev in [
        json!({"type": "message_start", "message": {"id": "m1"}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello, wor"}}),
    ] {
        update(&mut s, line(json!({"type": "stream_event", "event": ev})));
    }
    update(&mut s, Msg::Tick(1500));
    let b = render(&mut s, 60, 12);
    insta::assert_snapshot!("streaming_60x12", text(&b));
}
