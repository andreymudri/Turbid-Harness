//! `@` file mentions, pasted images, Ctrl+R prompt history and Ctrl+F transcript search.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Effect, Msg, update};
use turbid_chat::view;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> Msg {
    Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn ready() -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    update(
        &mut s,
        Msg::Attached {
            route: "claude".into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    s
}

fn typed(s: &mut ChatState, text: &str) -> Vec<Effect> {
    let mut fx = Vec::new();
    for c in text.chars() {
        fx.extend(update(s, key(KeyCode::Char(c))));
    }
    fx
}

fn screen(s: &mut ChatState, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| view::draw(f, s)).unwrap();
    let b = t.backend().buffer().clone();
    (0..h)
        .map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn sent(fx: &[Effect]) -> &turbid_chat::state::Outgoing {
    match fx {
        [Effect::Send(o)] => o,
        other => panic!("expected one send: {other:?}"),
    }
}

#[test]
fn the_first_at_lists_the_files_once_and_the_menu_completes_a_path() {
    let mut s = ready();
    let fx = typed(&mut s, "look at @");
    assert!(fx.iter().any(|e| matches!(e, Effect::LoadFiles)), "{fx:?}");
    update(
        &mut s,
        Msg::Files(vec![
            "Cargo.toml".into(),
            "src/main.rs".into(),
            "docs/my notes.md".into(),
        ]),
    );
    let fx = typed(&mut s, "main");
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::LoadFiles)),
        "listed once: {fx:?}"
    );
    let (_, m) = s.mentions().unwrap();
    assert_eq!(s.files.as_ref().unwrap()[m[0]], "src/main.rs");
    assert!(screen(&mut s, 60, 12).contains("› src/main.rs"));
    update(&mut s, key(KeyCode::Tab));
    assert_eq!(s.input.text(), "look at @src/main.rs ");
    // A path with a space is quoted so Claude Code reads it whole.
    typed(&mut s, "@notes");
    update(&mut s, key(KeyCode::Enter));
    assert_eq!(
        s.input.text(),
        "look at @src/main.rs @\"docs/my notes.md\" "
    );
    // Enter now sends; the menu is closed.
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(
        sent(&fx).text,
        "look at @src/main.rs @\"docs/my notes.md\" "
    );
}

#[test]
fn the_file_list_is_listed_again_after_a_turn() {
    let mut s = ready();
    typed(&mut s, "@");
    update(&mut s, Msg::Files(vec!["a.rs".into()]));
    update(&mut s, key(KeyCode::Esc));
    s.input.clear();
    update(
        &mut s,
        line(
            json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok", "session_id": "s"}),
        ),
    );
    assert!(
        s.files.is_none(),
        "files Claude made in the turn show at the next @"
    );
    let fx = typed(&mut s, "@");
    assert!(fx.iter().any(|e| matches!(e, Effect::LoadFiles)), "{fx:?}");
}

#[test]
fn esc_closes_the_file_menu_until_the_text_changes() {
    let mut s = ready();
    typed(&mut s, "@");
    update(&mut s, Msg::Files(vec!["a.rs".into(), "b.rs".into()]));
    assert!(s.mentions().is_some());
    update(&mut s, key(KeyCode::Esc));
    assert!(s.mentions().is_none());
    typed(&mut s, "b");
    assert!(s.mentions().is_some());
}

#[test]
fn a_pasted_image_path_becomes_a_chip_and_an_image_block() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("shot.png");
    std::fs::write(&p, b"\x89PNG\r\n\x1a\nxyz").unwrap();
    let mut s = ready();
    typed(&mut s, "what is this ");
    update(&mut s, Msg::Paste(p.to_string_lossy().into_owned()));
    assert_eq!(s.input.text(), "what is this [image 1] ");
    let fx = update(&mut s, key(KeyCode::Enter));
    let o = sent(&fx);
    assert_eq!(o.content.len(), 2, "{:?}", o.content);
    assert_eq!(o.content[1]["type"], "image");
    assert_eq!(o.content[1]["source"]["media_type"], "image/png");
    assert!(s.images.is_empty(), "attachments go with the message");
}

#[test]
fn deleting_the_chip_drops_the_image() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("shot.png");
    std::fs::write(&p, b"\x89PNG\r\n\x1a\n").unwrap();
    let mut s = ready();
    update(&mut s, Msg::Paste(p.to_string_lossy().into_owned()));
    for _ in 0.."[image 1] ".len() {
        update(&mut s, key(KeyCode::Backspace));
    }
    typed(&mut s, "just text");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(sent(&fx).content.len(), 1);
}

#[test]
fn ordinary_pasted_text_is_typed_and_a_missing_image_is_not_attached() {
    let mut s = ready();
    update(&mut s, Msg::Paste("/no/such/file.png".into()));
    assert_eq!(s.input.text(), "/no/such/file.png");
    assert!(s.images.is_empty());
}

#[test]
fn ctrl_v_reads_the_clipboard_and_a_missing_image_is_a_warning() {
    let mut s = ready();
    let fx = update(&mut s, ctrl('v'));
    assert!(matches!(&fx[..], [Effect::ReadClipboard]), "{fx:?}");
    update(
        &mut s,
        Msg::ClipboardImage(Err("No image on the clipboard".into())),
    );
    assert!(s.images.is_empty());
    assert!(screen(&mut s, 60, 10).contains("No image on the clipboard"));
    update(&mut s, ctrl('v'));
    update(
        &mut s,
        Msg::ClipboardImage(Ok(turbid_chat::images::block("image/png", b"png"))),
    );
    assert_eq!(s.input.text(), "[image 1] ");
}

#[test]
fn ctrl_r_puts_an_earlier_prompt_back_in_the_input() {
    let mut s = ready();
    s.input
        .set_history(vec!["fix the parser".into(), "write the docs".into()]);
    update(&mut s, ctrl('r'));
    let p = s.picker.as_ref().unwrap();
    // Newest first.
    assert_eq!(p.items[p.visible()[0]].value, "write the docs");
    typed(&mut s, "parser");
    update(&mut s, key(KeyCode::Enter));
    assert!(s.picker.is_none());
    assert_eq!(s.input.text(), "fix the parser");
}

#[test]
fn ctrl_f_finds_text_in_the_conversation_and_steps_through_hits() {
    let mut s = ready();
    for (i, text) in ["the parser is broken", "unrelated", "parser fixed now"]
        .iter()
        .enumerate()
    {
        update(
            &mut s,
            line(
                json!({"type": "assistant", "message": {"id": format!("m{i}"), "content": [{"type": "text", "text": text}]}}),
            ),
        );
    }
    update(&mut s, ctrl('f'));
    let fx = typed(&mut s, "PARSER");
    assert!(fx.is_empty(), "search keys send nothing: {fx:?}");
    let q = s.search.as_ref().unwrap();
    assert_eq!(q.hits.len(), 2);
    let newest = *q.hits.last().unwrap();
    assert_eq!(s.scroll_to, Some(newest));
    assert!(screen(&mut s, 60, 10).contains("1/2"));
    update(&mut s, key(KeyCode::Enter));
    let older = s.search.as_ref().unwrap().hits[0];
    assert_eq!(s.scroll_to, Some(older));
    // Drawing brings the older hit into view: the transcript scrolls up.
    let shown = screen(&mut s, 60, 6);
    assert!(shown.contains("the parser is broken"), "{shown}");
    assert!(s.scroll > 0);
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
    );
    assert_eq!(s.scroll_to, Some(newest));
    update(&mut s, key(KeyCode::Esc));
    assert!(s.search.is_none());
    assert_eq!(
        s.input.text(),
        "",
        "typing went to the search, not the input"
    );
}

/// Gate finding (C3): a multi-byte space before the cursor panicked the `@`/`/` token lookup.
#[test]
fn multi_byte_spaces_do_not_crash_the_menus() {
    let mut s = ready();
    typed(&mut s, "hello\u{a0}x");
    typed(&mut s, "\u{3000}@");
    update(&mut s, Msg::Files(vec!["a.rs".into()]));
    assert!(
        s.mentions().is_some(),
        "the @ after U+3000 still opens the menu"
    );
    update(&mut s, Msg::Paste("foo\u{a0}bar".into()));
    let _ = screen(&mut s, 60, 10);
}

/// Gate finding (C3): an image whose chip was cleared stayed attached and went out with a
/// later `[image 1]`.
#[test]
fn a_cleared_input_drops_its_images() {
    let mut s = ready();
    s.input.set_history(vec!["compare with [image 1]".into()]);
    update(&mut s, ctrl('v'));
    update(
        &mut s,
        Msg::ClipboardImage(Ok(turbid_chat::images::block("image/png", b"SECRET"))),
    );
    update(&mut s, ctrl('c'));
    update(&mut s, ctrl('r'));
    update(&mut s, key(KeyCode::Enter));
    assert_eq!(s.input.text(), "compare with [image 1]");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(sent(&fx).content.len(), 1, "no image block");
}

/// Gate finding (C3): a hit near the top of a block taller than the screen stayed off screen.
#[test]
fn a_search_hit_in_a_tall_block_shows_the_top_of_the_block() {
    let mut s = ready();
    let body: String = (0..40).map(|i| format!("\n\nline {i}")).collect();
    for (id, text) in [
        ("m1", format!("NEEDLE at the top{body}")),
        ("m2", "after".to_owned()),
    ] {
        update(
            &mut s,
            line(
                json!({"type": "assistant", "message": {"id": id, "content": [{"type": "text", "text": text}]}}),
            ),
        );
    }
    update(&mut s, ctrl('f'));
    typed(&mut s, "needle");
    let shown = screen(&mut s, 60, 12);
    assert!(shown.contains("NEEDLE at the top"), "{shown}");
}

fn with_image(s: &mut ChatState) {
    update(s, ctrl('v'));
    update(
        s,
        Msg::ClipboardImage(Ok(turbid_chat::images::block("image/png", b"SECRET"))),
    );
}

fn image_count(fx: &[Effect]) -> usize {
    sent(fx)
        .content
        .iter()
        .filter(|b| b["type"] == "image")
        .count()
}

#[test]
fn an_image_does_not_outlive_its_input() {
    // Cleared with Ctrl+C, then text with the chip pasted in.
    let mut s = ready();
    with_image(&mut s);
    update(&mut s, ctrl('c'));
    update(&mut s, Msg::Paste("[image 1] again".into()));
    assert_eq!(image_count(&update(&mut s, key(KeyCode::Enter))), 0);

    // Replaced by an earlier prompt from Ctrl+R while the input still had text.
    let mut s = ready();
    s.input.set_history(vec!["compare [image 1]".into()]);
    with_image(&mut s);
    typed(&mut s, "x");
    update(&mut s, ctrl('r'));
    update(&mut s, key(KeyCode::Enter));
    assert_eq!(s.input.text(), "compare [image 1]");
    assert_eq!(image_count(&update(&mut s, key(KeyCode::Enter))), 0);

    // Replaced by an earlier prompt from Up.
    let mut s = ready();
    s.input.set_history(vec!["compare [image 1]".into()]);
    with_image(&mut s);
    update(&mut s, key(KeyCode::Up));
    assert_eq!(s.input.text(), "compare [image 1]");
    assert_eq!(image_count(&update(&mut s, key(KeyCode::Enter))), 0);

    // Kept while it is the text being typed.
    let mut s = ready();
    with_image(&mut s);
    typed(&mut s, "what is it");
    assert_eq!(image_count(&update(&mut s, key(KeyCode::Enter))), 1);
}

#[test]
fn ctrl_k_y_undo_and_stash_edit_the_input() {
    let mut s = ready();
    typed(&mut s, "fix the bug");
    update(&mut s, ctrl('a'));
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT)),
    );
    update(&mut s, ctrl('k'));
    assert_eq!(s.input.text(), "fix");
    update(&mut s, ctrl('a'));
    update(&mut s, ctrl('y'));
    assert_eq!(s.input.text(), " the bugfix");
    // Ctrl+_ arrives as Ctrl+7 from most terminals, as Ctrl+/ with the kitty protocol.
    update(&mut s, ctrl('7'));
    assert_eq!(s.input.text(), "fix");
    update(&mut s, ctrl('/'));
    assert_eq!(s.input.text(), "fix the bug");

    update(&mut s, ctrl('s'));
    assert_eq!(s.input.text(), "");
    typed(&mut s, "other");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(!fx.is_empty());
    update(&mut s, ctrl('s'));
    assert_eq!(s.input.text(), "fix the bug");
}
