//! Routes: resolving a route name, switching between Claude and local models, relaunching.

use super::*;

/// `claude`, `local`, `local:<backend>` or a bare backend name, as a route name.
pub(super) fn resolve_route(s: &ChatState, arg: &str) -> Result<String, String> {
    let locals: Vec<&String> = s
        .routes
        .iter()
        .filter(|r| r.starts_with("local:"))
        .collect();
    let want = match arg {
        "claude" => "claude".to_owned(),
        "local" => match locals.first() {
            Some(r) => (*r).clone(),
            None => return Err("No local backend is enabled".to_owned()),
        },
        a if a.starts_with("local:") => a.to_owned(),
        a => format!("local:{a}"),
    };
    if want == "claude" && s.local_only {
        return Err(
            "This is a local-only run (turbid run --local): Claude is not available here. Start \
             `turbid run` for Claude."
                .to_owned(),
        );
    }
    if !s.routes.contains(&want) {
        return Err(format!(
            "No route {want}; available: {}",
            s.routes.join(", ")
        ));
    }
    Ok(want)
}

/// A route name as a launch request. Anything but `claude` and `local:<backend>` (the
/// placeholder before the first launch attaches) is the default route, never Claude.
pub(super) fn choice(route: &str) -> RouteChoice {
    match route.strip_prefix("local:") {
        Some(b) => RouteChoice::Local(b.to_owned()),
        None if route == "claude" => RouteChoice::Claude,
        None => RouteChoice::Default,
    }
}

/// `claude`, or `local qwen8b` for `local:qwen8b`.
pub(super) fn route_label(route: &str) -> String {
    match route.strip_prefix("local:") {
        Some(b) => format!("local {b}"),
        None => route.to_owned(),
    }
}

/// For the privacy rule, a route that is not known to be Claude counts as local.
pub fn maybe_local(route: &str) -> bool {
    route != "claude"
}

/// Restart Claude Code on `route`. Messages typed until it is ready are queued for it.
pub(super) fn relaunch(
    s: &mut ChatState,
    route: &str,
    resume: Option<String>,
    new_chat: bool,
    fx: &mut Vec<Effect>,
) {
    // Like bypass, auto mode is not carried over.
    auto::leave(s, "Claude Code was restarted on your request", fx);
    relaunch_as(s, route, resume, new_chat, false, fx);
}

/// [`relaunch`], in auto mode or not.
pub(super) fn relaunch_as(
    s: &mut ChatState,
    route: &str,
    resume: Option<String>,
    new_chat: bool,
    auto: bool,
    fx: &mut Vec<Effect>,
) {
    drop_prompts(s);
    repeat::relaunching(s, route);
    // Another launch: what was on offer or being reopened is not its business.
    s.offer = None;
    s.recovering = None;
    s.clipboard_pending = false;
    if new_chat {
        // A new conversation: nothing typed or run for the old one may go to it.
        s.shell_epoch += 1;
        if !s.shell_context.is_empty() {
            s.shell_context.clear();
            s.transcript.notice(
                "Output of ! commands for the old conversation was dropped",
                Level::Info,
            );
        }
        if !s.images.is_empty() {
            s.images.clear();
            s.transcript.notice(
                "Images attached for the old conversation were dropped",
                Level::Info,
            );
        }
        let dropped = s.drop_queue();
        // What the old Claude Code still held can no longer be asked back.
        for d in std::mem::take(&mut s.drafts) {
            s.transcript.set_waiting(d.block, false);
        }
        s.taking_back = None;
        if dropped > 0 {
            s.transcript.notice(
                format!("{dropped} unsent message(s) of the old conversation dropped"),
                Level::Info,
            );
        }
    }
    // Folders added on a local route are not given to a launch that may be Claude's.
    if !route.starts_with("local:") && !s.local_dirs.is_empty() {
        let local = std::mem::take(&mut s.local_dirs);
        s.add_dirs.retain(|d| !local.contains(d));
        s.transcript.notice(
            format!(
                "Folders added on the local route were not passed on: {}",
                local.join(", ")
            ),
            Level::Info,
        );
        s.held_dirs.extend(local);
    } else if route.starts_with("local:") {
        restore_held_dirs(s);
    }
    s.busy_before_switch = s.busy;
    s.busy = false;
    s.attached = false;
    s.status.engine = EngineState::Preparing;
    s.status.session = resume.clone();
    s.pending_route = Some(route.to_owned());
    s.pending_keeps_session = !new_chat;
    s.keep_mode = Some(s.status.permission_mode.clone());
    fx.push(Effect::Relaunch {
        request: RelaunchRequest {
            route: choice(route),
            resume,
            add_dirs: s.add_dirs.clone(),
            fork: false,
            auto,
        },
        new_chat,
    });
}

/// Local folders held back for a launch that may be Claude's come back for a local one.
pub(super) fn restore_held_dirs(s: &mut ChatState) {
    for d in std::mem::take(&mut s.held_dirs) {
        if !s.add_dirs.contains(&d) {
            s.add_dirs.push(d.clone());
        }
        if !s.local_dirs.contains(&d) {
            s.local_dirs.push(d);
        }
    }
}

/// Switch the conversation to another route, keeping the privacy rule: a local conversation
/// never goes to Claude. Claude → local (and local → local) continues the same session.
pub(super) fn switch_route(s: &mut ChatState, to: &str, fx: &mut Vec<Effect>) {
    let from = s.target_route().to_owned();
    if to == from {
        s.transcript.notice(format!("Already on {to}"), Level::Info);
        return;
    }
    // The conversation may hold local text if either where it runs or where it is going was
    // (or may be) local.
    let local_before = maybe_local(&s.status.route) || maybe_local(&from);
    if to == "claude" && local_before {
        let n = s
            .transcript
            .blocks
            .iter()
            .filter(|b| matches!(b.kind, Kind::User { .. } | Kind::Assistant { .. }))
            .count();
        // What is on screen stays, folded; none of it reaches the new session.
        s.transcript
            .new_session("new session: nothing from the local turns was sent");
        s.status.context_tokens = 0;
        s.transcript.notice(
            format!("{from} session: {n} messages, kept on this machine (not sent)"),
            Level::Info,
        );
        relaunch(s, to, None, true, fx);
        s.transcript.notice(
            "Now on Claude, in a fresh session. Nothing from the local session was sent.",
            Level::Warn,
        );
    } else {
        let resume = s.status.session.clone();
        // The answer in flight is cut by the restart; queued messages still go, to this session.
        s.transcript
            .leave_sent(format!("switched from {from}, same session"));
        relaunch(s, to, resume, false, fx);
        s.transcript.notice(
            format!("Switching to {to}; the conversation continues"),
            Level::Info,
        );
    }
}

/// Ctrl+T: the next route in the list.
pub(super) fn cycle_route(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let routes: Vec<String> = s
        .routes
        .iter()
        .filter(|r| !(s.local_only && *r == "claude"))
        .cloned()
        .collect();
    if routes.len() < 2 {
        s.transcript
            .notice("No other route to switch to", Level::Info);
        return;
    }
    let current = s.target_route().to_owned();
    let i = routes.iter().position(|r| *r == current);
    let next = routes[i.map_or(0, |i| (i + 1) % routes.len())].clone();
    switch_route(s, &next, fx);
}
