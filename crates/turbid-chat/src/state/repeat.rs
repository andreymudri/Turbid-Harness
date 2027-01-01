//! `/loop`: the same message sent again and again. Turbid keeps the time itself, so neither
//! Claude nor an interrupt, an error, a fresh session or another route ends it: only
//! `/loop clear` does (and closing the chat, where nothing is left to send it).

use super::*;

const MINUTE_MS: u64 = 60_000;
/// Between two rounds when `/loop` does not say.
const DEFAULT_MS: u64 = 10 * MINUTE_MS;

const USAGE: &str = "Usage: /loop [interval] <message>, with an interval like 5m, 2h or 1d \
                     (at least 1m; 10m when left out). /loop clear stops it.";

/// The running `/loop`.
#[derive(Debug, Clone, PartialEq)]
pub struct Repeat {
    pub text: String,
    pub every_ms: u64,
    pub rounds: u32,
    /// When the next round may go.
    due_ms: u64,
    /// Its latest round has not ended: the interval counts from that end.
    running: bool,
    /// Typed for a route that is, or may be, local: it never goes to Claude. `None` until the
    /// first launch says which route the chat is on.
    local: Option<bool>,
    /// The user was told that it waits for a local route.
    told: bool,
}

pub(super) fn command(s: &mut ChatState, args: &str, fx: &mut Vec<Effect>) {
    let args = args.trim();
    if args.is_empty() {
        show(s);
        return;
    }
    if args.eq_ignore_ascii_case("clear") {
        let text = match s.repeat.take() {
            Some(r) => format!("Loop stopped after {}", rounds(r.rounds)),
            None => "No loop is running".to_owned(),
        };
        s.transcript.notice(text, Level::Info);
        return;
    }
    if s.repeat.is_some() {
        s.transcript.notice(
            "A loop is already running: /loop clear stops it, then start the new one",
            Level::Warn,
        );
        return;
    }
    let (every_ms, text) = match split(args) {
        Ok(x) => x,
        Err(why) => {
            s.transcript.notice(why, Level::Warn);
            return;
        }
    };
    if let Some((name, _)) = commands::parse(text)
        && (commands::NATIVE.iter().any(|(n, _, _)| *n == name)
            || crate::parity::NOT_IN_TURBID.iter().any(|(n, _)| *n == name))
    {
        s.transcript.notice(
            format!("/loop sends messages to Claude Code; it cannot run /{name}"),
            Level::Warn,
        );
        return;
    }
    // Before the first launch the route shown is a placeholder.
    let known = s.ever_attached || s.pending_route.is_some();
    s.repeat = Some(Repeat {
        text: text.to_owned(),
        every_ms,
        rounds: 0,
        due_ms: s.now_ms,
        running: false,
        local: known.then(|| maybe_local(s.target_route())),
        told: false,
    });
    s.transcript.notice(
        format!(
            "Loop started: a round {} after the last one ends, until /loop clear",
            span(every_ms)
        ),
        Level::Info,
    );
    tick(s, fx);
}

/// `/loop`, or a click on its block in the status bar.
pub(super) fn show(s: &mut ChatState) {
    let text = match &s.repeat {
        Some(r) => format!(
            "Loop every {}, {} so far: {}\n/loop clear stops it.",
            span(r.every_ms),
            rounds(r.rounds),
            r.text
        ),
        None => format!("No loop is running. {USAGE}"),
    };
    s.transcript.notice(text, Level::Info);
}

/// The first launch landed on `route`: a loop typed before it belongs there.
pub(super) fn attached(s: &mut ChatState, route: &str) {
    if let Some(r) = &mut s.repeat {
        r.local.get_or_insert(maybe_local(route));
    }
}

/// Claude Code starts on `route`. A loop typed before the first launch said where the chat is was
/// for the configured route, which may be local: choosing another one does not move it there.
pub(super) fn relaunching(s: &mut ChatState, route: &str) {
    if route != s.target_route()
        && let Some(r) = &mut s.repeat
    {
        r.local.get_or_insert(true);
    }
}

/// Nothing is running, waiting or being asked, so a round can go.
fn free(s: &ChatState) -> bool {
    s.attached
        && !s.busy
        && s.pending_route.is_none()
        && s.drafts.is_empty()
        && s.queue.is_empty()
        && s.taking_back.is_none()
        && s.prompts.is_empty()
        && matches!(s.status.engine, EngineState::Ready)
}

/// It was typed for a local route, and the chat is on Claude.
fn withheld(s: &ChatState, r: &Repeat) -> bool {
    r.local != Some(false) && !maybe_local(s.target_route())
}

/// When [`tick`] has something to do next, as a time of the chat's clock.
pub(super) fn wake_at(s: &ChatState) -> Option<u64> {
    let r = s.repeat.as_ref().filter(|_| free(s))?;
    if r.running {
        Some(s.now_ms)
    } else if withheld(s, r) && r.told {
        None
    } else {
        Some(r.due_ms)
    }
}

pub(super) fn tick(s: &mut ChatState, fx: &mut Vec<Effect>) {
    if !free(s) {
        return;
    }
    let now = s.now_ms;
    let Some(mut r) = s.repeat.take() else {
        return;
    };
    if r.running {
        r.running = false;
        r.due_ms = now.saturating_add(r.every_ms);
    }
    if now < r.due_ms {
        s.repeat = Some(r);
        return;
    }
    if withheld(s, &r) {
        if !r.told {
            r.told = true;
            s.transcript.notice(
                "The loop was started on a local model, or before the route was known, so nothing of it goes to Claude: it waits \
                 for a local route (/loop clear stops it)",
                Level::Warn,
            );
        }
        s.repeat = Some(r);
        return;
    }
    r.told = false;
    r.running = true;
    r.rounds = r.rounds.saturating_add(1);
    let text = r.text.clone();
    s.repeat = Some(r);
    let o = Outgoing {
        id: uuid::Uuid::new_v4().to_string(),
        content: vec![out::text(&text)],
        text,
    };
    s.send(o, (Vec::new(), Vec::new()), fx);
}

/// The interval and the message of `5m check it`, `check it every 5m` or `check it`.
fn split(args: &str) -> Result<(u64, &str), String> {
    let (first, rest) = args
        .split_once(char::is_whitespace)
        .map_or((args, ""), |(a, b)| (a, b.trim()));
    let (every, text) = if let Some(every) = interval(first) {
        (every, rest)
    } else if let Some((head, last)) = args.rsplit_once(char::is_whitespace)
        && let Some(every) = interval(last)
        && let Some(text) = head.trim_end().strip_suffix("every")
        && text.ends_with(char::is_whitespace)
    {
        (every, text.trim_end())
    } else {
        (Some(DEFAULT_MS), args)
    };
    match every {
        Some(ms) if ms >= MINUTE_MS && !text.is_empty() => Ok((ms, text)),
        _ => Err(USAGE.to_owned()),
    }
}

/// `30s`, `5m`, `2h`, `1d` in milliseconds: `None` for another word, `Some(None)` for a number
/// too large.
fn interval(word: &str) -> Option<Option<u64>> {
    let unit = match word.chars().last()? {
        's' => 1_000,
        'm' => MINUTE_MS,
        'h' => 60 * MINUTE_MS,
        'd' => 24 * 60 * MINUTE_MS,
        _ => return None,
    };
    let n = &word[..word.len() - 1];
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(n.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)))
}

/// `90s`, `5m`, `2h`, `1d`: the largest unit that divides it.
pub fn span(ms: u64) -> String {
    for (unit, name) in [
        (24 * 60 * MINUTE_MS, "d"),
        (60 * MINUTE_MS, "h"),
        (MINUTE_MS, "m"),
    ] {
        if ms >= unit && ms.is_multiple_of(unit) {
            return format!("{}{name}", ms / unit);
        }
    }
    format!("{}s", ms / 1_000)
}

fn rounds(n: u32) -> String {
    format!("{n} round{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_comes_first_or_after_every() {
        for (args, want) in [
            ("5m check it", Some((5 * MINUTE_MS, "check it"))),
            ("check it every 2h", Some((120 * MINUTE_MS, "check it"))),
            ("check every file", Some((DEFAULT_MS, "check every file"))),
            ("wait 5m", Some((DEFAULT_MS, "wait 5m"))),
            ("90s /foo bar", Some((90_000, "/foo bar"))),
            ("30s too often", None),
            ("0m x", None),
            ("99999999999999999999d x", None),
            ("5m", None),
        ] {
            assert_eq!(split(args).ok(), want, "{args}");
        }
        assert_eq!(
            [90_000, 300_000, 7_200_000, 86_400_000].map(span),
            ["90s", "5m", "2h", "1d"]
        );
    }
}
