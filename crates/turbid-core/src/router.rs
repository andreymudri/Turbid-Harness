//! Per-request routing (ADR-003, ADR-019, ADR-020): pure, no I/O.
//!
//! [`decide`] picks a target for one Claude Code request from the effective config and a
//! [`RouteView`] of the daemon's live state. Order:
//!
//! 1. a pin: the session's, else the global one, else `pin` when `mode = "pin"`;
//! 2. else the first `[[routes]]` rule whose `class` contains the request's class and whose
//!    `agent_type`, when set, equals the request's (case-insensitively); no match gives
//!    `claude:<alias of the requested model>` (rule `default`);
//! 3. `features.cache_sticky`: the target this session used for this class while its prompt
//!    cache is warm moves first (rule `sticky`);
//! 4. `features.quota_routing`, quota used at or past `quota.threshold` and a class in
//!    `quota.classes`: local targets move first (rule `quota`);
//! 5. `mode = "prefer-local"`: local targets move first (rule `prefer-local`);
//! 6. unavailable targets are dropped, and, with `probes.required`, local targets without a
//!    passing probe for the class (a pinned target is not held to its probes);
//! 7. `features.privacy_routing` and a body carrying local-only content: Claude targets, and
//!    local targets whose backend leaves the machine ([`crate::config::BackendConfig::leaves_machine`]), are
//!    dropped (rule `privacy`); nothing left is [`RouteError::PrivacyBlocked`];
//! 8. nothing left is [`RouteError::NoTarget`].

use crate::config::{BackendConfig, Config, Mode};
use crate::types::{RequestClass, Target, TargetKind};

pub struct RouteInput<'a> {
    pub class: RequestClass,
    pub agent_type: Option<&'a str>,
    pub session: Option<&'a str>,
    /// Requested model alias from the body, e.g. "claude-haiku-4-5" or "haiku".
    pub model: &'a str,
    /// Privacy: the body carries fingerprinted local-only content.
    pub private: bool,
}

pub trait RouteView {
    /// Healthy, enabled, not paused (local); always true for claude targets with a key.
    fn available(&self, t: &Target) -> bool;
    /// Probe verdict for this class: Some(true/false), or None when never probed.
    fn probe_passed(&self, t: &Target, class: RequestClass) -> Option<bool>;
    /// Fraction of Anthropic's rate-limit window used, 0.0..=1.0, if known.
    fn quota_used(&self) -> Option<f64>;
    /// Target this session last used for this class while its prompt cache is warm.
    fn sticky(&self, session: &str, class: RequestClass) -> Option<Target>;
    /// The pin for `session`, or the global pin when `session` is `None`.
    fn pin(&self, session: Option<&str>) -> Option<Target>;
    /// A local target whose slots are all taken with work waiting: it goes behind a local
    /// target that is free.
    fn busy(&self, t: &Target) -> bool {
        let _ = t;
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub target: Target,
    /// Remaining candidates in order, for fallback on failure.
    pub fallbacks: Vec<Target>,
    /// e.g. "routes[0]", "pin", "sticky", "quota", "privacy", "default".
    pub rule: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RouteError {
    #[error(
        "this request contains local-only content and no local model can take it; enable a local backend or remove the local-only label"
    )]
    PrivacyBlocked,
    #[error("no available target for {class:?}: {detail}")]
    NoTarget { class: RequestClass, detail: String },
    /// The config cannot route this request at all; retrying will not help.
    #[error("{0}")]
    Config(String),
}

/// The Claude alias for a requested model: `haiku`, `sonnet` or `opus` when the name holds
/// one, else the model name itself, else `sonnet` for an empty name.
pub fn alias_from_model(model: &str) -> String {
    let m = model.trim().to_ascii_lowercase();
    for alias in ["haiku", "sonnet", "opus"] {
        if m.contains(alias) {
            return alias.to_owned();
        }
    }
    if m.is_empty() || m.contains(char::is_whitespace) {
        "sonnet".to_owned()
    } else {
        model.trim().to_owned()
    }
}

fn class_name(class: RequestClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{class:?}"))
}

/// Locals first, keeping the relative order within each kind. Whether the order changed.
fn locals_first(candidates: &mut Vec<Target>) -> bool {
    let before = candidates.clone();
    candidates.sort_by_key(|t| t.kind != TargetKind::Local);
    *candidates != before
}

pub fn decide(
    cfg: &Config,
    input: &RouteInput,
    view: &dyn RouteView,
) -> Result<Decision, RouteError> {
    let class = input.class;
    let cname = class_name(class);
    let mut notes: Vec<String> = Vec::new();
    let rule: String;
    let mut candidates: Vec<Target>;
    let mut pinned = false;

    // (1) pins. A config that pins a local model (`mode = "pin"`) is never overridden by a
    // live pin to Claude: such a pin was most likely meant for another session.
    let local_mode_pin = cfg.mode == Mode::Pin
        && cfg
            .pin
            .as_ref()
            .is_some_and(|t| t.kind == TargetKind::Local);
    let mut keep = |t: &Target| {
        if local_mode_pin && t.kind == TargetKind::Claude {
            notes.push(format!(
                "ignored the live pin to {t}: this repo's config pins a local model"
            ));
            false
        } else {
            true
        }
    };
    let session_pin = input
        .session
        .and_then(|s| view.pin(Some(s)))
        .filter(|t| keep(t));
    let global_pin = view.pin(None).filter(|t| keep(t));
    let pin = session_pin
        .clone()
        .map(|t| (t, "session pin"))
        .or_else(|| global_pin.map(|t| (t, "global pin")))
        .or_else(|| {
            (cfg.mode == Mode::Pin)
                .then(|| cfg.pin.clone())
                .flatten()
                .map(|t| (t, "mode = pin"))
        });
    if pin.is_none() && cfg.mode == Mode::Pin {
        return Err(RouteError::Config(
            "mode = \"pin\" is set but no pin is (a repo's pin needs `turbid trust`); \
             refusing to route by the rules instead"
                .to_owned(),
        ));
    }
    if let Some((t, how)) = pin {
        notes.push(format!("pinned to {t} ({how})"));
        candidates = vec![t];
        rule = "pin".to_owned();
        pinned = true;
    } else {
        // (2) rules
        let agent = input.agent_type;
        let matched = cfg.routes.iter().enumerate().find(|(_, r)| {
            r.matcher.class.contains(&class)
                && match (&r.matcher.agent_type, agent) {
                    (None, _) => true,
                    (Some(want), Some(got)) => want.eq_ignore_ascii_case(got),
                    (Some(_), None) => false,
                }
        });
        match matched {
            Some((i, r)) => {
                candidates = r.to.clone();
                let mut n = format!("routes[{i}] matched class {cname}");
                if let Some(a) = &r.matcher.agent_type {
                    n.push_str(&format!(" and agent type {a}"));
                }
                notes.push(n);
                rule = format!("routes[{i}]");
            }
            None => {
                let t = Target {
                    kind: TargetKind::Claude,
                    name: alias_from_model(input.model),
                };
                notes.push(format!(
                    "no route matched class {cname}; default {t} for model \"{}\"",
                    input.model
                ));
                candidates = vec![t];
                rule = "default".to_owned();
            }
        }
    }
    let mut rule = rule;

    if !pinned {
        // (3) cache stickiness
        if cfg.features.cache_sticky
            && let Some(session) = input.session
            && let Some(sticky) = view.sticky(session, class)
            && let Some(pos) = candidates.iter().position(|t| *t == sticky)
            && view.available(&sticky)
        {
            if pos > 0 {
                let t = candidates.remove(pos);
                candidates.insert(0, t);
                rule = "sticky".to_owned();
            }
            notes.push(format!(
                "{sticky} kept for this session: its prompt cache is warm"
            ));
        }

        // (4) quota
        if cfg.features.quota_routing
            && cfg.quota.classes.contains(&class)
            && let Some(used) = view.quota_used()
            && used >= cfg.quota.threshold
            && locals_first(&mut candidates)
        {
            rule = "quota".to_owned();
            notes.push(format!(
                "Anthropic quota {:.0}% used (threshold {:.0}%): local targets first",
                used * 100.0,
                cfg.quota.threshold * 100.0
            ));
        }

        // (5) prefer-local
        if cfg.mode == Mode::PreferLocal && locals_first(&mut candidates) {
            rule = "prefer-local".to_owned();
            notes.push("mode prefer-local: local targets first".to_owned());
        }
    }

    // (6) availability and probes
    let mut skipped: Vec<String> = Vec::new();
    candidates.retain(|t| {
        if !view.available(t) {
            skipped.push(format!("{t} skipped: unavailable"));
            return false;
        }
        if t.kind == TargetKind::Local && cfg.probes.required && !pinned {
            match view.probe_passed(t, class) {
                Some(true) => {}
                Some(false) => {
                    skipped.push(format!("{t} skipped: probe not passed for {cname}"));
                    return false;
                }
                None => {
                    skipped.push(format!("{t} skipped: never probed for {cname}"));
                    return false;
                }
            }
        }
        true
    });

    // (7) privacy
    if cfg.features.privacy_routing && input.private {
        let before = candidates.len();
        candidates.retain(|t| {
            if t.kind != TargetKind::Local {
                skipped.push(format!("{t} skipped: the request holds local-only content"));
                return false;
            }
            if let Some(reason) = cfg.backends.get(&t.name).and_then(|b| b.leaves_machine()) {
                skipped.push(format!(
                    "{t} skipped: it runs on {reason}; local-only content stays on this machine"
                ));
                return false;
            }
            true
        });
        if candidates.is_empty() {
            return Err(RouteError::PrivacyBlocked);
        }
        if candidates.len() != before {
            rule = "privacy".to_owned();
        }
    }

    // (7b) busy: when the route starts with local targets and the first is busy, the busy
    // ones in that leading run go right behind its first free one, keeping their order.
    // Targets after the run (Claude, say) keep their places: with no free local target in
    // the run, the order stays and the request queues rather than going to Claude.
    if !pinned {
        let run = candidates
            .iter()
            .take_while(|t| t.kind == TargetKind::Local)
            .count();
        let lead = &candidates[..run];
        if lead.first().is_some_and(|t| view.busy(t))
            && let Some(free) = lead.iter().position(|t| !view.busy(t))
        {
            let moved: Vec<Target> = candidates.drain(..free).collect();
            for t in &moved {
                notes.push(format!("{t} moved back: busy"));
            }
            // The first free target is now at 0; the moved ones follow it.
            for (k, t) in moved.into_iter().enumerate() {
                candidates.insert(1 + k, t);
            }
        }
    }

    // (8) nothing left
    if candidates.is_empty() {
        let detail = if skipped.is_empty() {
            "no candidates".to_owned()
        } else {
            skipped.join("; ")
        };
        return Err(RouteError::NoTarget { class, detail });
    }

    let target = candidates.remove(0);
    notes.extend(skipped);
    match cfg
        .backends
        .get(&target.name)
        .filter(|_| target.kind == TargetKind::Local)
        .and_then(BackendConfig::location)
    {
        Some(at) => notes.push(format!("using {target} ({at})")),
        None => notes.push(format!("using {target}")),
    }
    Ok(Decision {
        target,
        fallbacks: candidates,
        rule,
        reason: notes.join("; "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Route, RouteMatch};
    use std::collections::{HashMap, HashSet};

    fn t(s: &str) -> Target {
        s.parse().unwrap()
    }

    #[derive(Default)]
    struct View {
        down: HashSet<Target>,
        probes: HashMap<(Target, RequestClass), bool>,
        quota: Option<f64>,
        sticky: HashMap<(String, RequestClass), Target>,
        pins: HashMap<Option<String>, Target>,
        busy: HashSet<Target>,
    }

    impl View {
        fn passing(mut self, target: &str, class: RequestClass) -> Self {
            self.probes.insert((t(target), class), true);
            self
        }
    }

    impl RouteView for View {
        fn available(&self, target: &Target) -> bool {
            !self.down.contains(target)
        }
        fn probe_passed(&self, target: &Target, class: RequestClass) -> Option<bool> {
            self.probes.get(&(target.clone(), class)).copied()
        }
        fn quota_used(&self) -> Option<f64> {
            self.quota
        }
        fn sticky(&self, session: &str, class: RequestClass) -> Option<Target> {
            self.sticky.get(&(session.to_owned(), class)).cloned()
        }
        fn pin(&self, session: Option<&str>) -> Option<Target> {
            self.pins.get(&session.map(str::to_owned)).cloned()
        }
        fn busy(&self, target: &Target) -> bool {
            self.busy.contains(target)
        }
    }

    fn route(classes: &[RequestClass], agent: Option<&str>, to: &[&str]) -> Route {
        Route {
            matcher: RouteMatch {
                class: classes.to_vec(),
                agent_type: agent.map(str::to_owned),
            },
            to: to.iter().map(|s| t(s)).collect(),
        }
    }

    fn cfg() -> Config {
        Config {
            routes: vec![
                route(
                    &[RequestClass::Auxiliary, RequestClass::Compaction],
                    None,
                    &["local:qwen8b", "claude:haiku"],
                ),
                route(
                    &[RequestClass::Subagent],
                    Some("Explore"),
                    &["local:spark", "claude:sonnet"],
                ),
                route(
                    &[RequestClass::Subagent],
                    None,
                    &["claude:sonnet", "local:qwen8b"],
                ),
                route(&[RequestClass::Main], None, &["claude:opus"]),
            ],
            ..Config::default()
        }
    }

    fn input(class: RequestClass) -> RouteInput<'static> {
        RouteInput {
            class,
            agent_type: None,
            session: None,
            model: "claude-haiku-4-5",
            private: false,
        }
    }

    fn two_locals() -> Config {
        Config {
            routes: vec![route(
                &[RequestClass::Auxiliary],
                None,
                &["local:qe", "local:dgx", "claude:haiku"],
            )],
            ..Config::default()
        }
    }

    fn both_pass() -> View {
        View::default()
            .passing("local:qe", RequestClass::Auxiliary)
            .passing("local:dgx", RequestClass::Auxiliary)
    }

    #[test]
    fn a_busy_local_target_goes_behind_a_free_one() {
        let mut view = both_pass();
        view.busy.insert(t("local:qe"));
        let d = decide(&two_locals(), &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("local:dgx"));
        assert_eq!(
            d.fallbacks,
            vec![t("local:qe"), t("claude:haiku")],
            "the busy one queues before Claude is tried"
        );
        assert!(
            d.reason.contains("local:qe moved back: busy"),
            "{}",
            d.reason
        );
    }

    #[test]
    fn a_busy_local_never_gives_way_to_claude() {
        let cfg = Config {
            routes: vec![route(
                &[RequestClass::Auxiliary],
                None,
                &["local:qe", "claude:haiku", "local:dgx"],
            )],
            ..Config::default()
        };
        let mut view = both_pass();
        view.busy.insert(t("local:qe"));
        let d = decide(&cfg, &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(
            d.target,
            t("local:qe"),
            "the free local is behind Claude: queue"
        );
        assert_eq!(d.fallbacks, vec![t("claude:haiku"), t("local:dgx")]);
    }

    #[test]
    fn busy_targets_keep_their_order_without_a_free_local() {
        let mut view = both_pass();
        view.busy.insert(t("local:qe"));
        view.busy.insert(t("local:dgx"));
        let d = decide(&two_locals(), &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("local:qe"));
        assert!(!d.reason.contains("moved back"));
        let mut view = both_pass();
        view.busy.insert(t("local:qe"));
        view.down.insert(t("local:dgx"));
        let d = decide(&two_locals(), &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(
            d.target,
            t("local:qe"),
            "the free one is unavailable: queue"
        );
    }

    #[test]
    fn first_matching_rule_wins_when_probes_pass() {
        let view = View::default().passing("local:qwen8b", RequestClass::Auxiliary);
        let d = decide(&cfg(), &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert_eq!(d.fallbacks, vec![t("claude:haiku")]);
        assert_eq!(d.rule, "routes[0]");
        assert_eq!(
            d.reason,
            "routes[0] matched class auxiliary; using local:qwen8b"
        );
    }

    #[test]
    fn unprobed_or_failing_local_targets_are_skipped_with_a_reason() {
        let d = decide(&cfg(), &input(RequestClass::Auxiliary), &View::default()).unwrap();
        assert_eq!(d.target, t("claude:haiku"));
        assert_eq!(
            d.reason,
            "routes[0] matched class auxiliary; local:qwen8b skipped: never probed for auxiliary; using claude:haiku"
        );
        let mut view = View::default();
        view.probes
            .insert((t("local:qwen8b"), RequestClass::Auxiliary), false);
        let d = decide(&cfg(), &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("claude:haiku"));
        assert!(
            d.reason
                .contains("local:qwen8b skipped: probe not passed for auxiliary")
        );

        // Probes not required: an unprobed local target is fine.
        let mut c = cfg();
        c.probes.required = false;
        let d = decide(&c, &input(RequestClass::Auxiliary), &View::default()).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
    }

    #[test]
    fn agent_type_matches_case_insensitively_and_only_when_present() {
        let view = View::default().passing("local:spark", RequestClass::Subagent);
        let mut i = input(RequestClass::Subagent);
        i.agent_type = Some("explore");
        let d = decide(&cfg(), &i, &view).unwrap();
        assert_eq!(d.rule, "routes[1]");
        assert_eq!(d.target, t("local:spark"));
        assert!(
            d.reason
                .starts_with("routes[1] matched class subagent and agent type Explore")
        );

        i.agent_type = Some("Plan");
        assert_eq!(decide(&cfg(), &i, &view).unwrap().rule, "routes[2]");
        i.agent_type = None;
        assert_eq!(decide(&cfg(), &i, &view).unwrap().rule, "routes[2]");
    }

    #[test]
    fn no_rule_defaults_to_the_requested_claude_model() {
        let mut i = input(RequestClass::Workflow);
        i.model = "claude-opus-4-5";
        let d = decide(&cfg(), &i, &View::default()).unwrap();
        assert_eq!(d.target, t("claude:opus"));
        assert_eq!(d.rule, "default");
        assert!(d.fallbacks.is_empty());
        assert_eq!(alias_from_model("claude-haiku-4-5"), "haiku");
        assert_eq!(alias_from_model("Sonnet"), "sonnet");
        assert_eq!(alias_from_model("custom-model"), "custom-model");
        assert_eq!(alias_from_model(""), "sonnet");
    }

    #[test]
    fn pins_override_rules_session_first() {
        let mut view = View::default();
        view.pins.insert(None, t("claude:opus"));
        view.pins.insert(Some("s1".into()), t("local:qwen8b"));
        let mut i = input(RequestClass::Auxiliary);
        let d = decide(&cfg(), &i, &view).unwrap();
        assert_eq!(
            (d.target.clone(), d.rule.as_str()),
            (t("claude:opus"), "pin")
        );
        assert!(d.reason.starts_with("pinned to claude:opus (global pin)"));

        i.session = Some("s1");
        let d = decide(&cfg(), &i, &view).unwrap();
        assert_eq!(
            d.target,
            t("local:qwen8b"),
            "a pin is not held to its probes"
        );
        assert!(d.reason.starts_with("pinned to local:qwen8b (session pin)"));

        i.session = Some("s2");
        assert_eq!(decide(&cfg(), &i, &view).unwrap().target, t("claude:opus"));
    }

    #[test]
    fn config_pin_applies_only_in_pin_mode() {
        let mut c = cfg();
        c.pin = Some(t("claude:sonnet"));
        let d = decide(&c, &input(RequestClass::Main), &View::default()).unwrap();
        assert_eq!(d.target, t("claude:opus"));
        c.mode = Mode::Pin;
        let d = decide(&c, &input(RequestClass::Main), &View::default()).unwrap();
        assert_eq!(d.target, t("claude:sonnet"));
        assert_eq!(d.rule, "pin");
        assert!(d.reason.contains("(mode = pin)"));
    }

    #[test]
    fn mode_pin_without_a_pin_is_no_target_not_claude() {
        // An untrusted repo's `pin` is dropped; `mode = "pin"` must then fail closed
        // instead of routing by the rules, which could send the request to Claude.
        let mut c = cfg();
        c.mode = Mode::Pin;
        c.pin = None;
        let err = decide(&c, &input(RequestClass::Main), &View::default()).unwrap_err();
        match err {
            RouteError::Config(detail) => {
                assert!(detail.contains("mode = \"pin\""), "{detail}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_live_claude_pin_does_not_override_a_local_mode_pin() {
        let mut c = cfg();
        c.mode = Mode::Pin;
        c.pin = Some(t("local:qwen8b"));
        let mut view = View::default();
        view.pins.insert(None, t("claude:opus"));
        view.pins.insert(Some("s1".to_owned()), t("claude:sonnet"));
        let mut i = input(RequestClass::Main);
        i.session = Some("s1");
        let d = decide(&c, &i, &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert_eq!(d.rule, "pin");
        assert!(d.reason.contains("ignored the live pin"), "{}", d.reason);
        // A live pin to another local model still wins.
        view.pins.insert(None, t("local:other"));
        let d = decide(&c, &input(RequestClass::Main), &view).unwrap();
        assert_eq!(d.target, t("local:other"));
    }

    #[test]
    fn an_unavailable_pin_is_no_target() {
        let mut view = View::default();
        view.pins.insert(None, t("local:qwen8b"));
        view.down.insert(t("local:qwen8b"));
        let err = decide(&cfg(), &input(RequestClass::Main), &view).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no available target for Main: local:qwen8b skipped: unavailable"
        );
    }

    #[test]
    fn sticky_session_keeps_its_warm_target() {
        let mut view = View::default().passing("local:qwen8b", RequestClass::Subagent);
        view.sticky
            .insert(("s1".into(), RequestClass::Subagent), t("local:qwen8b"));
        let mut i = input(RequestClass::Subagent);
        i.session = Some("s1");
        let d = decide(&cfg(), &i, &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert_eq!(d.fallbacks, vec![t("claude:sonnet")]);
        assert_eq!(d.rule, "sticky");
        assert!(d.reason.contains("local:qwen8b kept for this session"));

        // Off, unavailable, or not a candidate: no stickiness.
        let mut c = cfg();
        c.features.cache_sticky = false;
        assert_eq!(decide(&c, &i, &view).unwrap().target, t("claude:sonnet"));
        view.sticky
            .insert(("s1".into(), RequestClass::Subagent), t("claude:opus"));
        assert_eq!(decide(&cfg(), &i, &view).unwrap().rule, "routes[2]");
        view.sticky
            .insert(("s1".into(), RequestClass::Subagent), t("local:qwen8b"));
        view.down.insert(t("local:qwen8b"));
        assert_eq!(
            decide(&cfg(), &i, &view).unwrap().target,
            t("claude:sonnet")
        );
    }

    #[test]
    fn quota_pressure_moves_local_first_for_listed_classes() {
        let mut view = View::default().passing("local:qwen8b", RequestClass::Subagent);
        view.quota = Some(0.79);
        let i = input(RequestClass::Subagent);
        assert_eq!(
            decide(&cfg(), &i, &view).unwrap().target,
            t("claude:sonnet")
        );
        view.quota = Some(0.8);
        let d = decide(&cfg(), &i, &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert_eq!(d.rule, "quota");
        assert!(
            d.reason.contains("quota 80% used (threshold 80%)"),
            "{}",
            d.reason
        );

        let mut c = cfg();
        c.features.quota_routing = false;
        assert_eq!(decide(&c, &i, &view).unwrap().target, t("claude:sonnet"));
        let mut c = cfg();
        c.quota.classes = vec![RequestClass::Auxiliary];
        assert_eq!(decide(&c, &i, &view).unwrap().target, t("claude:sonnet"));
        view.quota = None;
        assert_eq!(
            decide(&cfg(), &i, &view).unwrap().target,
            t("claude:sonnet")
        );
    }

    #[test]
    fn prefer_local_mode_moves_local_first() {
        let view = View::default().passing("local:qwen8b", RequestClass::Subagent);
        let mut c = cfg();
        c.mode = Mode::PreferLocal;
        let d = decide(&c, &input(RequestClass::Subagent), &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert_eq!(d.rule, "prefer-local");
        // Already local first: the rule that matched stays the rule.
        let d = decide(
            &c,
            &input(RequestClass::Compaction),
            &View::default().passing("local:qwen8b", RequestClass::Compaction),
        )
        .unwrap();
        assert_eq!(d.rule, "routes[0]");
    }

    #[test]
    fn private_requests_never_go_to_claude() {
        let mut c = cfg();
        c.features.privacy_routing = true;
        let view = View::default().passing("local:qwen8b", RequestClass::Subagent);
        let mut i = input(RequestClass::Subagent);
        i.private = true;
        let d = decide(&c, &i, &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert!(d.fallbacks.is_empty());
        assert_eq!(d.rule, "privacy");
        assert!(
            d.reason
                .contains("claude:sonnet skipped: the request holds local-only content")
        );

        let err = decide(&c, &input_private(RequestClass::Main), &view).unwrap_err();
        assert_eq!(err, RouteError::PrivacyBlocked);
        assert!(
            err.to_string()
                .starts_with("this request contains local-only content")
        );

        // Toggle off: privacy is not enforced.
        let d = decide(&cfg(), &input_private(RequestClass::Main), &view).unwrap();
        assert_eq!(d.target, t("claude:opus"));
    }

    #[test]
    fn private_requests_never_go_to_a_backend_that_leaves_the_machine() {
        use crate::config::{BackendConfig, BackendKind};
        let backend = |url: &str, model: &str| BackendConfig {
            kind: BackendKind::Ollama,
            url: url.to_owned(),
            model: Some(model.to_owned()),
            context: None,
            slots: 1,
            enabled: true,
            api_key_env: None,
            trusted_remote: false,
            ssh: None,
        };
        let mut c = cfg();
        c.features.privacy_routing = true;
        c.routes[0].to = vec![t("local:cloudy"), t("local:qwen8b"), t("claude:haiku")];
        c.backends.insert(
            "cloudy".into(),
            backend("http://127.0.0.1:11434", "gpt-oss:cloud"),
        );
        c.backends.insert(
            "qwen8b".into(),
            backend("http://127.0.0.1:11434", "qwen3:8b"),
        );
        let view = View::default()
            .passing("local:cloudy", RequestClass::Auxiliary)
            .passing("local:qwen8b", RequestClass::Auxiliary);
        let d = decide(&c, &input_private(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("local:qwen8b"));
        assert!(d.reason.contains(
            "local:cloudy skipped: it runs on an Ollama cloud model; local-only content stays on this machine"
        ));

        // Only a backend on another host: blocked.
        c.backends.insert(
            "qwen8b".into(),
            backend("http://10.0.0.2:11434", "qwen3:8b"),
        );
        let err = decide(&c, &input_private(RequestClass::Auxiliary), &view).unwrap_err();
        assert_eq!(err, RouteError::PrivacyBlocked);

        // Not private: the cloud model is fine.
        let d = decide(&c, &input(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("local:cloudy"));
    }

    #[test]
    fn private_requests_skip_anthropic_locals_and_keep_trusted_remote_hosts() {
        use crate::config::{BackendConfig, BackendKind};
        let backend = |kind: BackendKind, url: &str, trusted_remote: bool| BackendConfig {
            kind,
            url: url.to_owned(),
            model: Some("m".to_owned()),
            context: None,
            slots: 1,
            enabled: true,
            api_key_env: None,
            trusted_remote,
            ssh: None,
        };
        let mut c = cfg();
        c.features.privacy_routing = true;
        c.routes[0].to = vec![t("local:upstream"), t("local:lan"), t("claude:haiku")];
        // Even on a loopback address, an Anthropic-kind backend is Anthropic's servers.
        c.backends.insert(
            "upstream".into(),
            backend(BackendKind::Anthropic, "http://127.0.0.1:8080", false),
        );
        c.backends.insert(
            "lan".into(),
            backend(BackendKind::Ollama, "http://10.0.0.2:11434", true),
        );
        let view = View::default()
            .passing("local:upstream", RequestClass::Auxiliary)
            .passing("local:lan", RequestClass::Auxiliary);
        let d = decide(&c, &input_private(RequestClass::Auxiliary), &view).unwrap();
        assert_eq!(d.target, t("local:lan"), "{}", d.reason);
        assert!(
            d.reason
                .contains("local:upstream skipped: it runs on an Anthropic upstream"),
            "{}",
            d.reason
        );
    }

    fn input_private(class: RequestClass) -> RouteInput<'static> {
        let mut i = input(class);
        i.private = true;
        i
    }

    #[test]
    fn nothing_available_is_no_target_with_details() {
        let mut view = View::default();
        view.down.insert(t("claude:haiku"));
        let err = decide(&cfg(), &input(RequestClass::Auxiliary), &view).unwrap_err();
        assert_eq!(
            err,
            RouteError::NoTarget {
                class: RequestClass::Auxiliary,
                detail: "local:qwen8b skipped: never probed for auxiliary; claude:haiku skipped: unavailable".into()
            }
        );
    }
}
