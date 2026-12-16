//! Request parsing: headers, the body's text, privacy and routing input.

use super::*;

pub(super) fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect()
}

pub(super) fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// `None` unless the request carries a registered per-run token; else what that run
/// registered (its directory, whose config the request gets, and whether it is local-only).
pub(super) fn authorized(shared: &Shared, headers: &[(String, String)]) -> Option<RunToken> {
    let bearer = header(headers, "authorization").and_then(|v| {
        v.strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
    });
    let token = bearer.or_else(|| header(headers, "x-api-key"))?;
    shared.routing.token_run(token.trim())
}

pub(super) fn class_of(headers: &[(String, String)]) -> RequestClass {
    header(headers, "x-claude-code-request-class")
        .and_then(|c| serde_json::from_value(Value::String(c.trim().to_ascii_lowercase())).ok())
        .unwrap_or(RequestClass::Main)
}

/// The text of a request: `system`, message text blocks and `tool_result` contents.
pub(super) fn body_text(body: &Value) -> Vec<&str> {
    pub(super) fn blocks<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
        match v {
            Value::String(s) => out.push(s),
            Value::Array(items) => {
                for b in items {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                out.push(t);
                            }
                        }
                        Some("tool_result") => {
                            if let Some(c) = b.get("content") {
                                blocks(c, out);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(s) = body.get("system") {
        blocks(s, &mut out);
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(c) = m.get("content") {
                blocks(c, &mut out);
            }
        }
    }
    out
}

/// `ceil(chars / 4)` over the request text plus the tool schemas.
pub(crate) fn estimate_tokens(body: &Value) -> u64 {
    let mut chars: usize = body_text(body).iter().map(|t| t.chars().count()).sum();
    if let Some(tools) = body.get("tools") {
        chars += tools.to_string().chars().count();
    }
    u64::try_from(chars.div_ceil(4)).unwrap_or(u64::MAX)
}

/// Everything in a request that may carry local-only content: [`body_text`] plus the input
/// of every `tool_use` block and the text of every `thinking` block.
pub(super) fn privacy_text(body: &Value) -> String {
    let mut parts: Vec<String> = body_text(body).into_iter().map(str::to_owned).collect();
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for block in msgs
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
        {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    if let Some(input) = block.get("input") {
                        parts.push(input.to_string());
                        // String values unescaped too, so multi-line text matches as read.
                        collect_strings(input, &mut parts);
                    }
                }
                Some("thinking") => {
                    if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                        parts.push(t.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    parts.join("\n")
}

pub(super) fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|i| collect_strings(i, out)),
        Value::Object(map) => map.values().for_each(|i| collect_strings(i, out)),
        _ => {}
    }
}

/// Whether privacy routing applies (`checked`: any config layer of the request turned it
/// on) and the body holds fingerprinted local-only content. The store is read on a
/// blocking thread. An unreadable fingerprint store counts as private, so nothing leaves
/// by mistake.
pub(super) async fn is_private(shared: &Arc<Shared>, checked: bool, body: &Value) -> bool {
    if !checked {
        return false;
    }
    let text = privacy_text(body);
    let sh = shared.clone();
    let found = tokio::task::spawn_blocking(move || {
        sh.routing.fingerprints(&sh).and_then(|s| s.contains(&text))
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("the fingerprint check stopped: {e}")));
    match found {
        Ok(found) => found.is_some(),
        Err(e) => {
            tracing::warn!(error = %e, "could not check the fingerprints; keeping the request local");
            true
        }
    }
}

/// [`parse`], then the privacy check off the async workers.
pub(super) async fn parse_checked(
    shared: &Arc<Shared>,
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<Parsed, Box<Response<Body>>> {
    let mut p = parse(shared, headers, raw)?;
    p.private = is_private(shared, p.cfg.features.privacy_routing, &p.body).await;
    Ok(p)
}

/// The Claude family (`haiku`, `sonnet`, `opus`) whose model must replace the requested one
/// for `target`, or the target's own model id: `None` when the requested model is already of
/// the target's family.
pub(super) fn cross_family(
    target: &Target,
    requested: &str,
) -> Option<Result<&'static str, String>> {
    if router::alias_from_model(requested) == router::alias_from_model(&target.name) {
        return None;
    }
    Some(match target.name.as_str() {
        "haiku" => Ok("haiku"),
        "sonnet" => Ok("sonnet"),
        "opus" => Ok("opus"),
        other => Err(other.to_owned()),
    })
}

/// Everything about one proxied request that routing needs.
pub(super) struct Parsed {
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Value,
    pub(super) class: RequestClass,
    pub(super) agent_type: Option<String>,
    pub(super) session: Option<String>,
    pub(super) model: String,
    pub(super) private: bool,
    pub(super) cfg: Config,
    /// The run is local-only (`turbid run --local`): this target, and never Anthropic.
    pub(super) local_only: Option<Target>,
}

pub(super) fn parse(
    shared: &Shared,
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<Parsed, Box<Response<Body>>> {
    let headers = header_pairs(headers);
    let Some(run) = authorized(shared, &headers) else {
        return Err(Box::new(error_response(
            401,
            "authentication_error",
            UNAUTHORIZED,
        )));
    };
    let body: Value = serde_json::from_slice(raw).map_err(|_| {
        Box::new(error_response(
            400,
            "invalid_request_error",
            "the request body is not valid JSON",
        ))
    })?;
    if !body.is_object() {
        return Err(Box::new(error_response(
            400,
            "invalid_request_error",
            "the request body must be a JSON object",
        )));
    }
    // The config of the repo the run started in: its routes, mode, pin and privacy.
    let resolved = shared.config_for(run.repo_dir.as_deref()).map_err(|e| {
        tracing::warn!(error = %e, "could not load the run's config");
        Box::new(error_response(
            500,
            "api_error",
            &format!("turbid could not load the config for this run ({e:#}); fix it and retry"),
        ))
    })?;
    let mut cfg = resolved.config.clone();
    // Fail closed: a layer that turned privacy routing on keeps it on for this request.
    cfg.features.privacy_routing = resolved.privacy_checked();
    Ok(Parsed {
        class: class_of(&headers),
        agent_type: header(&headers, "x-claude-code-agent-type").map(str::to_owned),
        session: session_id(&headers, &body),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        // Set by `parse_checked`.
        private: false,
        headers,
        body,
        cfg,
        local_only: run.local_only,
    })
}

/// Routes `p`; `turn` uses up a turn of a live escalation cool-off (see
/// [`crate::routing::decide`]).
pub(super) fn route(shared: &Shared, p: &Parsed, turn: bool) -> Result<Decision, RouteError> {
    crate::routing::decide(
        shared,
        &p.cfg,
        &RouteInput {
            class: p.class,
            agent_type: p.agent_type.as_deref(),
            session: p.session.as_deref(),
            model: &p.model,
            private: p.private,
        },
        turn,
        p.local_only.as_ref(),
    )
}
