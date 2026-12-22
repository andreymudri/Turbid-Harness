//! What the Windows console does to keys. It has no bracketed paste: pasted text arrives as
//! key presses, line ends included, so a pasted paragraph would send a message per line. And
//! AltGr arrives as Ctrl+Alt, so the characters behind it (`/` and `?` on a Brazilian
//! keyboard, `@` on a German one) would be taken for chords.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// A burst this long is a paste even on one line (a dropped file's path is one).
const PASTE_CHARS: usize = 8;

/// The characters of an AltGr key without the Ctrl+Alt they came with. Ctrl+Alt with an ASCII
/// letter or digit stays a chord.
pub fn altgr(mut k: KeyEvent) -> KeyEvent {
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    if let KeyCode::Char(c) = k.code
        && k.modifiers.contains(both)
        && !c.is_ascii_alphanumeric()
    {
        k.modifiers -= both | KeyModifiers::SHIFT;
    }
    k
}

/// The text `k` types, if it types any.
fn typed(k: &KeyEvent) -> Option<char> {
    let plain = (k.modifiers - KeyModifiers::SHIFT).is_empty();
    match k.code {
        KeyCode::Char(c) if plain => Some(c),
        KeyCode::Enter if plain => Some('\n'),
        KeyCode::Tab if plain => Some('\t'),
        // The line feed of a pasted CRLF.
        KeyCode::Char('j') if k.modifiers == KeyModifiers::CONTROL => Some('\n'),
        _ => None,
    }
}

/// Whether more of a paste may still be coming after `events`: more than one key arrived at
/// once, which nobody types.
pub fn may_be_paste(events: &[Event]) -> bool {
    events
        .iter()
        .filter(|e| matches!(e, Event::Key(k) if k.kind != KeyEventKind::Release))
        .count()
        > 1
}

/// `events`, read from the console all at once, as the chat takes them: no key releases, AltGr
/// characters plain, and each run of keys that must be a paste (long, or with a line end after
/// other text) as one [`Event::Paste`].
pub fn translate(events: Vec<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    let mut run: Vec<KeyEvent> = Vec::new();
    for e in events {
        match e {
            Event::Key(k) if k.kind == KeyEventKind::Release => {}
            Event::Key(k) => {
                let k = altgr(k);
                if typed(&k).is_none() {
                    flush(&mut run, &mut out);
                    out.push(Event::Key(k));
                } else {
                    run.push(k);
                }
            }
            other => {
                flush(&mut run, &mut out);
                out.push(other);
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

fn flush(run: &mut Vec<KeyEvent>, out: &mut Vec<Event>) {
    let keys = std::mem::take(run);
    let mut text = String::new();
    let mut after_enter = false;
    for k in &keys {
        let feed = matches!(k.code, KeyCode::Char('j')) && !k.modifiers.is_empty() && {
            k.modifiers.contains(KeyModifiers::CONTROL)
        };
        if !(feed && after_enter) {
            text.extend(typed(k));
        }
        after_enter = k.code == KeyCode::Enter;
    }
    let chars = text.chars().count();
    let ends = text.chars().filter(|c| matches!(c, '\n' | '\t')).count();
    if chars >= PASTE_CHARS || (ends > 0 && chars - ends >= 2) {
        out.push(Event::Paste(text));
    } else {
        out.extend(keys.into_iter().map(Event::Key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode, m: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, m))
    }

    /// The events a console gives for `text` pasted: a press and a release each.
    fn pasted(text: &str) -> Vec<Event> {
        text.chars()
            .flat_map(|c| {
                let code = if c == '\r' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                let k = KeyEvent::new(code, KeyModifiers::NONE);
                let up = KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release);
                [Event::Key(k), Event::Key(up)]
            })
            .collect()
    }

    #[test]
    fn a_pasted_paragraph_is_one_paste_and_sends_nothing() {
        assert_eq!(
            translate(pasted("fn a() {\r}\r")),
            [Event::Paste("fn a() {\n}\n".to_owned())]
        );
        assert_eq!(
            translate(pasted("ab\rc")),
            [Event::Paste("ab\nc".to_owned())]
        );
        assert!(may_be_paste(&pasted("ab")));
    }

    #[test]
    fn a_pasted_crlf_is_one_line_end() {
        let mut e = pasted("one\r");
        e.push(press(KeyCode::Char('j'), KeyModifiers::CONTROL));
        e.extend(pasted("two"));
        assert_eq!(translate(e), [Event::Paste("one\ntwo".to_owned())]);
    }

    #[test]
    fn typed_keys_stay_keys() {
        let enter = press(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(translate(pasted("\r")), std::slice::from_ref(&enter));
        assert!(!may_be_paste(&pasted("\r")));
        // `y` then Enter, quick: an answer, not a paste.
        assert_eq!(
            translate(pasted("y\r")),
            [press(KeyCode::Char('y'), KeyModifiers::NONE), enter]
        );
        let new_line = press(KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert_eq!(translate(vec![new_line.clone()]), [new_line]);
    }

    #[test]
    fn altgr_types_its_character_and_chords_stay() {
        let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert_eq!(
            translate(vec![press(KeyCode::Char('/'), both)]),
            [press(KeyCode::Char('/'), KeyModifiers::NONE)]
        );
        let chord = press(KeyCode::Char('p'), both);
        assert_eq!(translate(vec![chord.clone()]), [chord]);
    }
}
