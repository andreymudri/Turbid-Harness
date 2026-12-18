# Chat: show an active goal; status bar clean-ups — implementation plan

Spec: `docs/specs/2026-12-18-chat-goal-and-status-ux-design.md`.

## Statement

"when setting a goal, it must show somewhere that there is a goal active. look for UIUX
improvements" — then, from the audit, the user chose to build all eight items: the goal
indicator, "waiting for you", whole hints, no `default` mode segment, "esc to interrupt" once,
live turn time, no Claude model name on a local route, and no cost once a subscription is seen.

## Acceptance

- After an `active_goal` line with a non-null value, the status bar shows `◎ goal` (with
  `· N checks` when N > 0), or `⏸ goal paused`; after `value: null` it shows neither
- At 120+ columns a *goal* box (condition, checks, last reason) is the first box of the right
  column; a click on the status segment opens it whole; under 120 columns the click writes the
  goal as a notice
- `goal` is a valid `status_items` entry and in the default list; an `active_goal` line never
  produces an "unsupported" notice
- With a permission prompt open the bar says `waiting for you`, not `thinking`
- No default key hint ends in `…`
- The `default` mode segment never shows
- While a turn runs the input placeholder does not mention Esc
- A running turn's separator shows its elapsed time
- On a local route no `claude-…` model name shows in the status bar
- After a `rate_limit_event`, no `$` amount shows in the header, the turn separators or `/status`

## Destination

The chat tells the user, without them asking, whether a goal is running and what it is, and
the status bar says only true and useful things.

## Out of Scope

- Setting, pausing or clearing a goal from Turbid's UI — `/goal` keeps going to Claude Code as
  typed; the request is about showing it.
- Changes to the thinking, plan, routes, pace and context boxes other than the goal box going
  first — the audit found nothing wrong in them, and the destination is the goal and the bar.
- Detecting a subscription before the first `rate_limit_event` — Claude Code's init does not
  say how the user is logged in, and the user chose to hide cost only once it is known.

## Global Constraints

- Rust toolchain from `rust-toolchain.toml`; no new dependencies
- Colours only from the theme (`crates/turbid-tui/src/theme.rs`); `tests/theme_lint.rs` fails on literals
- Docs change in English and pt-BR together (`docs/chat.md` + `docs/chat.pt-BR.md`, `docs/configuration.md` + `docs/configuration.pt-BR.md`)
- Heavy commands under `nice -n 19` with `CARGO_BUILD_JOBS=4`, one at a time
- Commit messages: one English summary line, then the Co-Authored-By trailer
- Before the push, run CI's steps locally: `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked --workspace`, and the chat-gates tests

### Task 1: goal state from `active_goal`

**Files:**
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/state/engine.rs`
- Modify: `crates/turbid-core/src/chat_keys.rs`
- Modify: `crates/turbid-core/src/config.rs`
- Test: `crates/turbid-chat/tests/state.rs`

- [ ] **Step 1:** Failing tests in `tests/state.rs`:

```rust
fn goal(value: Value) -> Msg {
    line(json!({"type": "active_goal", "value": value, "session_id": "s1"}))
}

#[test]
fn an_active_goal_line_sets_and_clears_the_goal() {
    let mut s = ready();
    update(&mut s, goal(json!({"condition": "tests pass", "iterations": 2,
        "last_reason": "3 tests fail"})));
    let g = s.status.goal.clone().unwrap();
    assert_eq!(g.condition.as_deref(), Some("tests pass"));
    assert_eq!(g.checks, 2);
    assert_eq!(g.last_reason.as_deref(), Some("3 tests fail"));
    assert!(!g.paused);
    update(&mut s, goal(Value::Null));
    assert!(s.status.goal.is_none());
    // Never an "unsupported event" row.
    assert!(!s.transcript.blocks.iter().any(|b| matches!(&b.kind,
        Kind::Unsupported { kind } if kind == "active_goal")));
}

#[test]
fn a_goal_of_an_unknown_shape_still_counts_and_paused_is_read() {
    let mut s = ready();
    update(&mut s, goal(json!({"something": 1})));
    assert_eq!(s.status.goal.clone().unwrap().condition, None);
    update(&mut s, goal(json!({"goal": "ship it", "paused": true})));
    assert!(s.status.goal.clone().unwrap().paused);
    update(&mut s, goal(json!({"text": "ship it", "status": "paused"})));
    assert!(s.status.goal.clone().unwrap().paused);
    update(&mut s, goal(json!("bare condition")));
    assert_eq!(s.status.goal.clone().unwrap().condition.as_deref(), Some("bare condition"));
}

#[test]
fn a_relaunch_forgets_the_goal() {
    let mut s = ready();
    update(&mut s, goal(json!({"condition": "x"})));
    update(&mut s, Msg::Attached { route: "local:qwen".into(), notes: vec![] });
    assert!(s.status.goal.is_none());
}
```

Run `nice -n 19 cargo test -p turbid-chat --test state goal` and see them fail to compile.

- [ ] **Step 2:** In `state.rs`: remove `"active_goal"` from `QUIET_TYPES`; add to `Status`
  (after `usage`):

```rust
    /// The session's `/goal`, from Claude Code's `active_goal` (None when there is none).
    pub goal: Option<Goal>,
```

and the type, next to `UsageLimit`:

```rust
/// Claude Code's `active_goal` value. Its fields are read defensively: Claude Code documents
/// `iterations` and `last_reason`; any non-null value is a goal, even of an unknown shape.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Goal {
    pub condition: Option<String>,
    /// How many times the goal's Stop hook found it not met yet.
    pub checks: u64,
    pub last_reason: Option<String>,
    pub paused: bool,
}

impl Goal {
    pub fn parse(v: &Value) -> Option<Self> {
        if v.is_null() {
            return None;
        }
        let text = |x: &Value| {
            x.as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let field = |k: &str| v.get(k).and_then(text);
        let condition = ["condition", "goal", "text"]
            .iter()
            .find_map(|k| field(k))
            .or_else(|| text(v));
        let paused = v.get("paused").and_then(Value::as_bool) == Some(true)
            || ["status", "state"]
                .iter()
                .any(|k| v.get(*k).and_then(Value::as_str) == Some("paused"));
        Some(Self {
            condition,
            checks: v.get("iterations").and_then(Value::as_u64).unwrap_or(0),
            last_reason: field("last_reason"),
            paused,
        })
    }
}
```

  Set `goal: None` where `Status` is built (`ChatState::new`), and in the `Msg::Attached` arm
  next to `s.status.context_usage = None;` add `s.status.goal = None;`.

- [ ] **Step 3:** In `state/engine.rs`, in `Inbound::Unknown`, beside `rate_limit_event`:

```rust
            if kind == "active_goal" {
                s.status.goal = crate::state::Goal::parse(&v["value"]);
            }
```

  and keep `active_goal` out of the unsupported notice: the `QUIET_TYPES` check now misses it, so
  change the condition to
  `!QUIET_TYPES.contains(&kind.as_str()) && kind != "active_goal" && s.unknown_seen.insert(…)`.

- [ ] **Step 4:** In `chat_keys.rs`, make `STATUS_ITEMS`
  `["route", "model", "mode", "goal", "context", "usage", "activity", "hints"]` and add to its tests:

```rust
    #[test]
    fn goal_is_a_default_status_item() {
        assert!(STATUS_ITEMS.contains(&"goal"));
        assert!(check_status_items(&["goal".into()]).is_empty());
    }
```

  In `config.rs:1777`, the default list's length becomes 8:
  `assert_eq!(Config::default().chat.status_items.len(), 8);`.

- [ ] **Step 5:** Run the state tests and `turbid-core` tests; they pass.

### Task 2: draw the goal (status segment, side box, click)

**Files:**
- Modify: `crates/turbid-chat/src/view.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Test: `crates/turbid-chat/tests/ux.rs`

**Depends:** T1

- [ ] **Step 1:** Failing tests in `tests/ux.rs`:

```rust
fn goal(value: Value) -> Msg {
    line(json!({"type": "active_goal", "value": value, "session_id": "s1"}))
}

#[test]
fn an_active_goal_shows_in_the_bar_and_the_right_column() {
    let mut s = on();
    let shown = text(&draw(&mut s, 140, 30));
    assert!(!shown.contains("goal"), "{shown}");
    update(&mut s, goal(json!({"condition": "all tests in crates/turbid-chat pass",
        "iterations": 3, "last_reason": "two snapshots differ"})));
    let shown = text(&draw(&mut s, 140, 30));
    assert!(shown.contains("◎ goal · 3 checks"), "{shown}");
    assert!(shown.contains("all tests in crates/turbid-chat pass"), "{shown}");
    assert!(shown.contains("last check: two snapshots differ"), "{shown}");
    update(&mut s, goal(json!({"condition": "x", "paused": true})));
    let shown = text(&draw(&mut s, 140, 30));
    assert!(shown.contains("⏸ goal paused"), "{shown}");
    update(&mut s, goal(Value::Null));
    let shown = text(&draw(&mut s, 140, 30));
    assert!(!shown.contains("goal"), "{shown}");
}

#[test]
fn a_click_on_the_goal_opens_it_or_says_it_when_narrow() {
    let mut s = on();
    update(&mut s, goal(json!({"condition": "ship the goal indicator"})));
    s.side_hidden = true;
    draw(&mut s, 140, 30);
    click(&mut s, &Click::Goal);
    assert!(!s.side_hidden);
    assert!(s.goal_open);
    draw(&mut s, 80, 24);
    click(&mut s, &Click::Goal);
    assert_eq!(notice_count(&s, "Goal: ship the goal indicator"), 1);
}
```

- [ ] **Step 2:** `state.rs`: add `Click::Goal` (doc: "The status bar's goal block: open the
  goal box, or say the goal in the conversation when the right column cannot show.") and
  `pub goal_open: bool` on `ChatState` (initialised `false`). In the click handler:

```rust
        Click::Goal => {
            if usize::from(s.size.0) >= crate::view::SIDE_MIN_WIDTH {
                s.side_hidden = false;
                s.goal_open = !s.goal_open;
                fx.push(save_layout(s));
            } else if let Some(g) = &s.status.goal {
                let mut text = format!(
                    "Goal: {}",
                    g.condition.as_deref().unwrap_or("(Claude Code did not say)")
                );
                if let Some(r) = &g.last_reason {
                    text.push_str(&format!("\nLast check: {r}"));
                }
                s.transcript.notice(text, Level::Info);
            }
        }
```

  (Make `SIDE_MIN_WIDTH` in `view.rs` `pub` if it is not.)

- [ ] **Step 3:** `view.rs` `status_line`: after the `mode` item, push:

```rust
    if let Some(g) = &s.status.goal {
        let (text, style) = if g.paused {
            (" ⏸ goal paused ".to_owned(), t.seg_mode.patch(t.base.warn))
        } else if g.checks > 0 {
            (format!(" ◎ goal · {} check{} ", g.checks, if g.checks == 1 { "" } else { "s" }),
             t.seg_mode.patch(t.base.ok))
        } else {
            (" ◎ goal ".to_owned(), t.seg_mode.patch(t.base.ok))
        };
        items.push(("goal", vec![(Span::styled(text, style), Some(Click::Goal))]));
    }
```

- [ ] **Step 4:** `view.rs` `side_lines`: build the goal box before the thinking box and push it
  into `boxes` first:

```rust
    // Goal: what Claude Code keeps working towards, and what its last check said.
    if let Some(g) = &s.status.goal {
        let cond = g.condition.clone()
            .unwrap_or_else(|| "Claude Code did not say the condition".to_owned());
        let cap = if s.goal_open { usize::MAX } else { 4 };
        let mut lines = wrap(&[Piece::new(cond, t.base.bright)], inner, &[], &[]);
        if lines.len() > cap {
            lines.truncate(cap);
            if let Some(last) = lines.last_mut() {
                let txt = line_text(last);
                *last = Line::from(Span::styled(
                    truncate(&format!("{txt}…"), inner), t.base.bright));
            }
        }
        if let Some(r) = &g.last_reason {
            let mut why = wrap(&[Piece::new(format!("last check: {r}"), t.base.dim)],
                inner, &[], &[]);
            why.truncate(if s.goal_open { usize::MAX } else { 2 });
            lines.extend(why);
        }
        let right = if g.paused {
            "paused".to_owned()
        } else if g.checks > 0 {
            format!("{} check{}", g.checks, if g.checks == 1 { "" } else { "s" })
        } else {
            String::new()
        };
        boxes.push((boxed("goal", &right, lines, bw, t), Some(Click::Goal)));
    }
```

  In the thinking box's `others` sum, add the goal box: compute
  `let goal_rows = boxes.iter().map(|(b, _)| b.len() + 1).sum::<usize>();` before thinking and
  add it to `others`. In `side_has_content`, add `|| s.status.goal.is_some()`.

- [ ] **Step 5:** Tests pass; `nice -n 19 cargo test -p turbid-chat --test ux --test theme_lint`.

### Task 3: status bar honesty and noise (items 2, 3, 4, 5, 7)

**Files:**
- Modify: `crates/turbid-chat/src/view.rs`
- Test: `crates/turbid-chat/tests/ux.rs`

**Depends:** T2

- [ ] **Step 1:** Failing tests in `tests/ux.rs`:

```rust
#[test]
fn the_bar_waits_for_you_while_a_prompt_is_open() {
    let mut s = on();
    asking(&mut s);
    let shown = text(&draw(&mut s, 80, 24));
    assert!(shown.contains("waiting for you"), "{shown}");
    assert!(!shown.contains("thinking…"), "{shown}");
}

#[test]
fn hints_are_dropped_whole_and_default_mode_is_not_shown() {
    for w in [80u16, 100, 120, 140] {
        let mut s = on();
        let b = draw(&mut s, w, 24);
        let bar = text(&b).lines().last().unwrap().to_owned();
        assert!(!bar.trim_end().ends_with('…'), "{w}: {bar}");
        assert!(!bar.contains(" default "), "{w}: {bar}");
    }
}

#[test]
fn a_running_turn_does_not_say_esc_three_times() {
    let mut s = on();
    send(&mut s, "hi");
    let shown = text(&draw(&mut s, 80, 24));
    assert_eq!(shown.matches("sc to interrupt").count(), 1, "{shown}");
}

#[test]
fn a_local_route_never_shows_a_claude_model_name() {
    let mut s = on();
    s.status.route = "local:qwen".into();
    s.status.model = "claude-sonnet-5-5".into();
    let shown = text(&draw(&mut s, 140, 24));
    assert!(!shown.contains("claude-sonnet"), "{shown}");
}
```

  (Adjust `asking`/`send` to the helpers already in `ux.rs`; they exist with these names.)

- [ ] **Step 2:** Item 2, in the `state` match of `status_line`, before the busy arm:

```rust
        EngineState::Ready if !s.prompts.is_empty() => {
            Some(("waiting for you".to_owned(), t.base.warn))
        }
```

- [ ] **Step 3:** Item 4: replace `if w >= 100 || mode != "default"` with `if mode != "default"`.

- [ ] **Step 4:** Item 7: wrap the model item in
  `if !s.status.model.is_empty() && !(local && s.status.model.starts_with("claude"))`.

- [ ] **Step 5:** Item 3: when the hint is the default key list (not urgent, no flash), drop
  whole hints. Build the default list as `Vec<String>` and, after `left_w` is known:

```rust
/// The key hints that fit in `room` columns, whole, joined by two spaces.
fn fit_hints(parts: &[String], room: usize) -> String {
    let mut out = String::new();
    for p in parts {
        let next = if out.is_empty() { p.clone() } else { format!("{out}  {p}") };
        if width(&next) > room {
            break;
        }
        out = next;
    }
    out
}
```

  Keep `hint` as the joined string for the urgent and flash cases; for the default case set
  `right` to the todos part plus `fit_hints(&parts, room - width(todos))` so `truncate` never
  has to cut it.

- [ ] **Step 6:** Item 5: in `placeholder`, `_ if s.busy => "Type the next message".to_owned()`.

- [ ] **Step 7:** Tests pass.

### Task 4: live time on a running turn (item 6)

**Files:**
- Modify: `crates/turbid-chat/src/transcript.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Test: `crates/turbid-chat/tests/ux.rs`

**Depends:** T3

- [ ] **Step 1:** Failing test:

```rust
#[test]
fn a_running_turn_shows_its_elapsed_time() {
    let mut s = on();
    send(&mut s, "hi");
    let t0 = s.now_ms;
    update(&mut s, Msg::Tick(t0 + 12_400));
    let shown = text(&draw(&mut s, 80, 24));
    assert!(shown.contains("1 · claude · 12s"), "{shown}");
}
```

- [ ] **Step 2:** `TurnInfo` gets `pub live_ms: Option<u64>` (`None` in `begin_turn`). Add:

```rust
    /// The open turn's elapsed time, redrawn once a second (only its separator changes).
    pub fn tick(&mut self, now_ms: u64) {
        for b in self.blocks.iter_mut().rev() {
            if let Kind::Turn(t) = &mut b.kind {
                if t.duration_ms.is_none() && !t.abandoned {
                    let ms = now_ms.saturating_sub(t.started_ms) / 1000 * 1000;
                    if t.live_ms != Some(ms) {
                        t.live_ms = Some(ms);
                        b.touch();
                    }
                }
                return;
            }
        }
    }
```

  In `turn_line`: `None => meta.push(t.live_ms.map_or_else(|| "…".to_owned(), duration)),`.

- [ ] **Step 3:** In `Msg::Tick` in `state.rs`, after `s.now_ms = now;`: `s.transcript.tick(now);`.

- [ ] **Step 4:** Test passes; `perf` still within limits (run in Task 6).

### Task 5: no cost once a subscription is seen (item 8)

**Files:**
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/state/engine.rs`
- Modify: `crates/turbid-chat/src/view.rs`
- Modify: `crates/turbid-chat/src/transcript.rs`
- Test: `crates/turbid-chat/tests/ux.rs`

**Depends:** T4

- [ ] **Step 1:** Failing test:

```rust
#[test]
fn a_subscription_hides_dollar_amounts() {
    let mut s = on();
    send(&mut s, "hi");
    update(&mut s, line(json!({"type": "result", "subtype": "success", "is_error": false,
        "duration_ms": 1000, "total_cost_usd": 0.42, "session_id": "s1", "result": "ok",
        "usage": {"input_tokens": 1, "output_tokens": 1}})));
    assert!(text(&draw(&mut s, 120, 24)).contains("$0.42"));
    update(&mut s, rate_limit("allowed", 9000, 0.2));
    let shown = text(&draw(&mut s, 120, 24));
    assert!(!shown.contains('$'), "{shown}");
}
```

- [ ] **Step 2:** `Status.subscription: bool` (doc: "Claude Code sent a `rate_limit_event`,
  which only subscriptions get: dollar amounts are not a bill and are not shown."). Set it to
  `true` in `engine.rs` where `rate_limit_event` is handled; never reset.

- [ ] **Step 3:** Header (`view.rs` `header_line`): push the `${:.2}` only when
  `!s.status.subscription`. `/status` (`state.rs` around line 1974): when `s.status.subscription`,
  the cost part reads `cost: included in subscription` instead of `cost $x.xx`.

- [ ] **Step 4:** Turn separators: `Transcript` gets `pub hide_cost: bool`; `turn_line` takes
  it and, when true, Claude turns push no cost (local turns keep `free`). Setting it in
  `engine.rs` with the subscription flag: when it changes, touch every `Kind::Turn` block
  (`Transcript::set_hide_cost(&mut self, v: bool)` that touches turn blocks when the value
  changes).

- [ ] **Step 5:** Test passes.

### Task 6: snapshots, docs, full local CI

**Files:**
- Modify: `crates/turbid-chat/tests/styled_snapshots.rs`
- Modify: `docs/chat.md`
- Modify: `docs/chat.pt-BR.md`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Test: `crates/turbid-chat/tests/snapshots.rs`

**Depends:** T5

- [ ] **Step 1:** Add a `goal_active` scene to `styled_snapshots.rs` (the `conversation` scene
  plus an `active_goal` line with a condition, 2 checks and a last reason). Run the snapshot
  tests, read every `.snap.new` diff, and accept a change (rename `.snap.new` over `.snap`)
  only when it is one of items 1–8.

- [ ] **Step 2:** Docs: `chat.md`/`.pt-BR.md` — the status bar paragraph lists the goal block
  and its click; the right column paragraph lists the *goal* box first; the usage-limit
  paragraph says dollar amounts are hidden once a subscription is seen. `configuration.md` and
  `.pt-BR.md` — the `status_items` default gains `"goal"`, with a sentence that a custom list
  must add it.

- [ ] **Step 3:** Local CI, one at a time, `nice -n 19`, `CARGO_BUILD_JOBS=4`: fmt check,
  clippy `-D warnings`, `cargo test --locked --workspace`, then the chat-gates tests
  (`--release -p turbid-chat --test pty --test perf --test theme_lint --test real_launcher
  -- --include-ignored --test-threads=1`).

- [ ] **Step 4:** Commit.
