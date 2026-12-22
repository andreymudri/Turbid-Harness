//! Serving a request from a local backend, through the stream guard.

use super::*;

/// Points `body` at local backend `name`'s model (or lets the backend fill it in).
pub(super) fn set_local_model(body: &mut Value, cfg: &Config, name: &str) {
    if let Some(obj) = body.as_object_mut() {
        match cfg.backends.get(name).and_then(|b| b.model.clone()) {
            Some(m) => {
                obj.insert("model".into(), Value::String(m));
            }
            None => {
                obj.remove("model");
            }
        }
    }
}

impl Job {
    pub(super) async fn local(&mut self, target: &Target, usage: &mut Usage) -> Attempt {
        let name = target.name.clone();
        let (backend, scheduler) = match local_backend(&self.shared, &self.p.cfg, &name) {
            Ok(b) => b,
            Err(m) => {
                tracing::warn!(backend = %name, error = %m, "local target not usable");
                return Attempt::Retry(Failure::overloaded(format!(
                    "local model {name} is unavailable"
                )));
            }
        };
        let features = &self.p.cfg.features;
        let (served_on, dialects_on, prefix_on) = (
            features.served_context,
            features.schema_dialects,
            features.prefix_monitor,
        );
        let configured = self.p.cfg.backends.get(&name).and_then(|b| b.context);
        // What the server really serves, as last learned (no I/O here), even when older
        // than the TTL: after a pause the last value beats no limit at all. A stale one is
        // read again in the background now, without delaying this request, and again
        // (when still stale) after the answer.
        let served = if served_on {
            let (served, stale) = self.shared.served.last_known(&name);
            if stale {
                let shared = self.shared.clone();
                let b = backend.clone();
                let n = name.clone();
                tokio::spawn(async move {
                    shared.served.refresh(&n, b.as_ref()).await;
                });
            }
            served
        } else {
            None
        };
        if served.is_some() {
            self.signals.served_context = served;
            self.signals.served_below_config =
                matches!((configured, served), (Some(c), Some(s)) if s < c);
        }
        let est = estimate_tokens(&self.p.body);
        // A request that cannot fit the local model's window fails up front, with the
        // words Claude Code reacts to ("prompt is too long"), instead of after a long wait
        // for the backend to truncate or refuse it.
        if let Some(limit) = effective_limit(configured, served)
            && est > u64::from(limit)
        {
            let fix = if configured.is_some_and(|c| c > limit) {
                format!(
                    "the server serves only {limit} tokens of context; run /compact or see turbid doctor"
                )
            } else {
                format!("run /compact or raise backends.{name}.context")
            };
            return Attempt::Retry(Failure::invalid(format!(
                "prompt is too long: about {est} tokens > {limit} maximum for local model {name}; {fix}"
            )));
        }
        let session = self.p.session.clone();
        let acquire = scheduler.acquire(priority(self.p.class), session.as_deref());
        let permit = match self.with_pings(acquire).await {
            Err(Gone) => return Attempt::Gone,
            Ok(Err(e)) => {
                return Attempt::Retry(Failure::overloaded(format!(
                    "local model {name} is unavailable ({e})"
                )));
            }
            Ok(Ok(p)) => p,
        };
        let mut base = self.p.body.clone();
        set_local_model(&mut base, &self.p.cfg, &name);
        if let Some(host) = self.plugins.clone() {
            let rewrite = host.request(RequestParams {
                class: self.p.class,
                body: base.clone(),
            });
            if let Ok(Some(new)) = self.with_pings(rewrite).await {
                base = new;
            }
        }
        // The backend gets tool schemas in its dialect; the guard keeps the original ones.
        let dialect = if dialects_on {
            self.p
                .cfg
                .backends
                .get(&name)
                .map(|b| Dialect::for_kind(&b.kind))
        } else {
            None
        };
        let mut learned = match dialect {
            Some(_) => self.shared.quirks.learned(&name),
            None => Vec::new(),
        };
        let mut body = self.local_body(&base, dialect, &learned);
        let min_missed = self.p.cfg.prefix_cache.min_missed_tokens;
        let mut prefix = prefix_on.then(|| {
            self.shared
                .prefix
                .observe(session.as_deref(), &name, &body, min_missed)
        });
        let headers = self.p.headers.clone();
        let mut retried = false;
        let raw = loop {
            // A retry rebuilds the body, so this one can be handed over.
            let call = backend.messages_raw(std::mem::take(&mut body), &headers);
            // `answered`: the backend answered with an error status instead of the call
            // failing; Claude Code then hears only that the model is unavailable.
            let (e, answered) = match self.with_pings(call).await {
                Err(Gone) => return Attempt::Gone,
                Ok(Err(e)) => (e, false),
                Ok(Ok(r)) if (200..300).contains(&r.status) => break r,
                Ok(Ok(r)) => {
                    let status = r.status;
                    let text = r.collect().await.unwrap_or_default();
                    let body = String::from_utf8_lossy(&text).into_owned();
                    (BackendError::Status { status, body }, true)
                }
            };
            // A schema keyword the backend refuses: remember it and try once without it.
            if let Some(keyword) = rejected_schema_keyword(dialect, &e, &learned, retried) {
                tracing::info!(backend = %name, keyword = %keyword, "a local backend rejected a schema keyword; retrying without it");
                if let Err(err) = self.shared.quirks.learn(&name, &keyword) {
                    tracing::warn!(error = %err, "could not save a learned schema keyword");
                }
                learned.push(keyword);
                retried = true;
                body = self.local_body(&base, dialect, &learned);
                if prefix_on {
                    // The server sees the retried body: that is the shape to compare with
                    // next time. This request's estimate stays the one made before sending.
                    let _ =
                        self.shared
                            .prefix
                            .observe(session.as_deref(), &name, &body, min_missed);
                }
                continue;
            }
            self.backend_incident(&name, &e);
            return Attempt::Retry(if answered {
                Failure::overloaded(format!("local model {name} is unavailable"))
            } else {
                reword(&name, &e)
            });
        };
        let attempt = if self.stream {
            self.local_stream(target, raw, usage).await
        } else {
            self.local_json(target, raw, usage).await
        };
        if !matches!(attempt, Attempt::Retry(_)) {
            self.end_answer();
        }
        self.stream_end(target, &attempt).await;
        if let Some(reuse) = prefix.as_mut() {
            if let Some(n) = usage.cache_read {
                PrefixMonitor::reported(reuse, &json!({ "cache_read_input_tokens": n }));
            }
            self.signals.prefix = prefix;
        }
        if served_on {
            let prompt_tokens = usage.prompt_tokens();
            if matches!(attempt, Attempt::Done { .. })
                && prompt_tokens > 0
                && truncation_suspected(prompt_tokens, served, est)
            {
                self.context_truncated(&name, est, prompt_tokens, served, configured);
            }
            // Learn the served context for the next request without delaying this one.
            let shared = self.shared.clone();
            let b = backend.clone();
            let n = name.clone();
            tokio::spawn(async move {
                shared.served.refresh(&n, b.as_ref()).await;
            });
        }
        drop(permit);
        attempt
    }

    /// `base` with its tool schemas normalized for `dialect` (unchanged without one);
    /// notes the dropped keywords for the trace.
    pub(super) fn local_body(
        &mut self,
        base: &Value,
        dialect: Option<Dialect>,
        learned: &[String],
    ) -> Value {
        let mut body = base.clone();
        if let Some(d) = dialect
            && let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut)
        {
            let describe = self.p.cfg.schema_dialects.describe_dropped;
            self.signals.schema_dropped = normalize(tools, d, learned, describe);
        }
        body
    }

    /// The answer's input tokens suggest the server cut the prompt: mark the trace, forget
    /// the served context so it is read again, and record a `context_truncated` incident
    /// holding numbers only.
    pub(super) fn context_truncated(
        &mut self,
        name: &str,
        estimate: u64,
        input_tokens: u32,
        served: Option<u32>,
        configured: Option<u32>,
    ) {
        self.signals.truncation_suspected = true;
        self.shared.served.invalidate(name);
        self.shared.record_incident_traced(
            IncidentKind::ContextTruncated,
            &format!("{name} context_truncated"),
            &format!("local model {name}: a local server cut a prompt to its served context"),
            || {
                Some(json!({
                    "estimate": estimate,
                    "input_tokens": input_tokens,
                    "served": served,
                    "configured": configured,
                    "local_only": self.kept_local(),
                }))
            },
            Some(&self.trace_id),
        );
    }

    /// A local backend error that is not a reworded context overflow nor an unreachable
    /// server: an incident with the redacted request, the status and the redacted error.
    pub(super) fn backend_incident(&self, name: &str, e: &BackendError) {
        let (status, signature, error) = match e {
            BackendError::ContextExceeded { .. } | BackendError::Unreachable(_) => return,
            BackendError::Status { status, body } => {
                (json!(status), format!("{name} {status}"), body.as_str())
            }
            BackendError::Invalid(m) => (Value::Null, format!("{name} invalid"), m.as_str()),
        };
        // Error bodies may quote the prompt: only their redacted JSON shape is kept.
        let error = crate::infer::redacted_error(error);
        self.shared.record_incident_traced(
            IncidentKind::BackendError,
            &signature,
            &format!("local backend {name} failed: {signature}"),
            || {
                Some(json!({
                    "request": redact(&self.p.body),
                    "status": status,
                    "error": error,
                    "local_only": self.kept_local(),
                }))
            },
            Some(&self.trace_id),
        );
    }

    /// A guard for this request: its `tools`, `[escalation]` limits, and the tool calls of
    /// the conversation so far.
    pub(super) fn guard(&self) -> Guard {
        let tools = self.tools();
        let mut g = Guard::new(&tools, GuardLimits::from_escalation(&self.p.cfg.escalation));
        if let Some(messages) = self.p.body.get("messages").and_then(Value::as_array) {
            g.seed(messages);
        }
        match self.risk_policy() {
            Some(policy) => g.with_command_risk(policy),
            None => g,
        }
    }

    /// The command-risk check for this request's local answer (`features.command_risk`):
    /// Claude Code's `Bash` and `PowerShell` plus `command_risk.extra_tools`, in the working directory the
    /// system prompt names.
    pub(super) fn risk_policy(&self) -> Option<RiskPolicy> {
        if !self.p.cfg.features.command_risk {
            return None;
        }
        let cfg = &self.p.cfg.command_risk;
        let mut tools = vec!["Bash".to_owned(), "PowerShell".to_owned()];
        tools.extend(cfg.extra_tools.iter().cloned());
        Some(RiskPolicy {
            action: cfg.action,
            tools,
            workspace: self.p.body.get("system").and_then(workspace_from_system),
        })
    }

    pub(super) fn tools(&self) -> Vec<Value> {
        self.p
            .body
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    /// The Claude target a cool-off sends this session to: the route's first Claude
    /// candidate, else `claude:<requested family>`.
    pub(super) fn claude_target(&self) -> Target {
        std::iter::once(&self.decision.target)
            .chain(&self.decision.fallbacks)
            .find(|t| t.kind == TargetKind::Claude)
            .cloned()
            .unwrap_or_else(|| Target {
                kind: TargetKind::Claude,
                name: router::alias_from_model(&self.p.model),
            })
    }

    /// Whether this request was pinned to a local model or came from a local-only run: the
    /// user wants it kept on this machine, so its incidents stay out of `turbid improve`.
    pub(super) fn kept_local(&self) -> bool {
        self.p.local_only.is_some()
            || self.decision.rule == "pin"
            || self.decision.rule == crate::routing::LOCAL_ONLY_RULE
    }

    /// Starts a cool-off of `escalation.cooloff_turns` turns sending this session's
    /// requests of this class to Claude, and broadcasts `Escalated`. Nothing happens
    /// without a session, with 0 turns, for local-only content, or for a pinned request:
    /// a pin is the user's choice and is never overridden. Returns the turns.
    pub(super) fn start_cooloff(&mut self, from: &Target, reason: &str) -> Option<u32> {
        let turns = self.p.cfg.escalation.cooloff_turns;
        let session = self.p.session.clone()?;
        if turns == 0
            || self.p.private
            || kept_local(&self.shared, &self.p)
            || self.decision.rule == "pin"
            || self.decision.rule == crate::routing::LOCAL_ONLY_RULE
        {
            return None;
        }
        let to = self.claude_target();
        lock(&self.shared.cooloffs).start(Some(&session), self.p.class, turns, to.clone());
        tracing::info!(session = %session, from = %from, to = %to, turns, "escalated to Claude");
        self.shared.broadcast(Event::Escalated {
            session: Some(session),
            class: self.p.class,
            from: from.clone(),
            to: to.clone(),
            reason: reason.to_owned(),
        });
        self.escalated = Some(to);
        Some(turns)
    }

    /// Tells the `stream_end` plugins how a local answer ended; one asking to escalate
    /// starts a cool-off (unless this request already started one).
    pub(super) async fn stream_end(&mut self, target: &Target, attempt: &Attempt) {
        let Some(host) = self.plugins.clone() else {
            return;
        };
        let verdict = match attempt {
            Attempt::Done { .. } if self.repaired => "repaired",
            Attempt::Done { .. } => "ok",
            Attempt::Gone => "gone",
            Attempt::Retry(_) | Attempt::Broken(_) => "failed",
        };
        let escalate = host
            .stream_end(StreamEndParams {
                trace_id: self.trace_id.clone(),
                class: self.p.class,
                target: target.clone(),
                verdict: verdict.to_owned(),
                guard: self.guard_note.clone(),
            })
            .await;
        if escalate && self.escalated.is_none() {
            self.start_cooloff(target, "a stream_end plugin asked to escalate");
        }
    }

    /// The guard rejected a local answer: record a `guard_failure` incident; before any
    /// content reached Claude Code the next candidate may try, after it the stream ends
    /// with an `error` event and a cool-off starts.
    pub(super) async fn guard_failed(
        &mut self,
        target: &Target,
        f: GuardFailure,
        content_sent: bool,
    ) -> Attempt {
        let name = &target.name;
        self.guard_note = Some(f.to_string());
        self.repaired = false;
        self.shared.record_incident_traced(
            IncidentKind::GuardFailure,
            &format!("{name}: {f}"),
            &format!("local model {name}: {f}"),
            || {
                Some(json!({
                    "request": redact(&self.p.body),
                    "failure": serde_json::to_value(&f).unwrap_or(Value::Null),
                    "local_only": self.kept_local(),
                }))
            },
            Some(&self.trace_id),
        );
        let what = failure_phrase(&f);
        if !content_sent {
            return Attempt::Retry(Failure::overloaded(format!(
                "local model {name} produced {what}"
            )));
        }
        let message = match self.start_cooloff(target, &format!("guard: {f}")) {
            Some(turns) => format!(
                "local model {name} produced {what}; Turbid will use Claude for the next {turns} turns"
            ),
            None => format!("local model {name} produced {what}"),
        };
        let failure = Failure::overloaded(message);
        let _ = self
            .sink
            .chunk(error_event(failure.kind, &failure.message))
            .await;
        Attempt::Broken(failure)
    }

    /// Sends what the guard released. `message_start` (and pings) wait in `pending` until
    /// the first content event, so a failure before content can still fall back; frames
    /// released together (a held tool block) go out as one chunk.
    pub(super) async fn forward(
        &mut self,
        outs: Vec<GuardOut>,
        pending: &mut Vec<Bytes>,
        content_sent: &mut bool,
        stopped: &mut bool,
    ) -> Flow {
        let mut batch: Vec<u8> = Vec::new();
        let mut failed = None;
        for o in outs {
            let (event, mut data) = match o {
                GuardOut::Emit(e, d) => (e, d),
                GuardOut::Fail(f) => {
                    failed = Some(f);
                    break;
                }
            };
            if event == "message_start"
                && !self.p.model.is_empty()
                && let Some(m) = data.get_mut("message").and_then(Value::as_object_mut)
            {
                m.insert("model".into(), Value::String(self.p.model.clone()));
            }
            let frame = sse_frame(&event, &data.to_string());
            if event == "message_stop" {
                *stopped = true;
            }
            if !*content_sent {
                if event == "message_start" || event == "ping" {
                    pending.push(frame);
                    continue;
                }
                *content_sent = true;
                for p in pending.drain(..) {
                    batch.extend_from_slice(&p);
                }
            }
            batch.extend_from_slice(&frame);
        }
        if !batch.is_empty()
            && (self.sink.sse_head().await.is_err()
                || self.sink.chunk(Bytes::from(batch)).await.is_err())
        {
            return Flow::Gone;
        }
        match failed {
            Some(f) => Flow::Fail(f),
            None => Flow::Go,
        }
    }

    /// Re-frames a local SSE stream event by event through the guard, putting the
    /// requested model name into `message_start` and sending pings over silences.
    pub(super) async fn local_stream(
        &mut self,
        target: &Target,
        mut raw: RawResponse,
        usage: &mut Usage,
    ) -> Attempt {
        let name = target.name.clone();
        let mut guard = self.guard();
        let mut parser = SseParser::new();
        let mut pending: Vec<Bytes> = Vec::new();
        let mut content_sent = false;
        let mut stopped = false;
        let mut unparsed: HashSet<String> = HashSet::new();
        loop {
            let next = match tokio::time::timeout(PING_EVERY, raw.body.next()).await {
                Err(_) => {
                    if self.sink.ping().await.is_err() {
                        return Attempt::Gone;
                    }
                    continue;
                }
                Ok(n) => n,
            };
            let chunk = match next {
                None => break,
                Some(Ok(c)) => c,
                Some(Err(e)) => {
                    self.backend_incident(&name, &e);
                    let f = reword(&name, &e);
                    if !content_sent {
                        return Attempt::Retry(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            };
            for ev in parser.push(&chunk) {
                let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                let kind = if ev.event.is_empty() {
                    data.get("type").and_then(Value::as_str).unwrap_or_default()
                } else {
                    ev.event.as_str()
                };
                if kind == "error" {
                    let f = Failure::overloaded(format!("local model {name} is unavailable"));
                    if !content_sent {
                        return Attempt::Retry(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
                if !KNOWN_EVENTS.contains(&kind) && unparsed.insert(kind.to_owned()) {
                    // The backend named this event: only a short plain name is shown.
                    let shown = safe_name(kind, "event");
                    self.shared.record_incident_traced(
                        IncidentKind::UnparsedEvent,
                        &format!("{name} sse {shown}"),
                        &format!("local backend {name} sent the unknown SSE event {shown}"),
                        || {
                            Some(json!({
                                "event": shown,
                                "data": redact(&data),
                                "local_only": self.kept_local(),
                            }))
                        },
                        Some(&self.trace_id),
                    );
                }
                usage.see(kind, &data, self.started);
                let outs = guard.push(&ev.event, &data);
                // Kept after every event: a later early return must not lose a block.
                self.signals.command_risk = guard.command_risk();
                match self
                    .forward(outs, &mut pending, &mut content_sent, &mut stopped)
                    .await
                {
                    Flow::Go => {}
                    Flow::Gone => return Attempt::Gone,
                    Flow::Fail(f) => return self.guard_failed(target, f, content_sent).await,
                }
                // The backend is busy but the guard is holding what it sent (and
                // `message_start` waits for content): keep Claude Code's connection alive.
                if self.sink.last_sent.elapsed() >= PING_EVERY && self.sink.ping().await.is_err() {
                    return Attempt::Gone;
                }
            }
        }
        let outs = guard.finish();
        self.signals.command_risk = guard.command_risk();
        match self
            .forward(outs, &mut pending, &mut content_sent, &mut stopped)
            .await
        {
            Flow::Go => {}
            Flow::Gone => return Attempt::Gone,
            Flow::Fail(f) => return self.guard_failed(target, f, content_sent).await,
        }
        if stopped {
            self.note_verdict(guard.verdict());
            return Attempt::Done { status: 200 };
        }
        let f = Failure::overloaded(format!("local model {name} ended its answer early"));
        if !content_sent {
            return Attempt::Retry(f);
        }
        let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
        Attempt::Broken(f)
    }

    /// Keeps a served answer's guard verdict for the trace.
    pub(super) fn note_verdict(&mut self, v: GuardVerdict) {
        match v {
            GuardVerdict::Ok => {}
            GuardVerdict::Repaired(detail) => {
                self.guard_note = Some(detail);
                self.repaired = true;
            }
            GuardVerdict::Failed(f) => self.guard_note = Some(f.to_string()),
        }
    }

    /// A whole local JSON answer, checked by the guard's rules (a leaked tool call is
    /// repaired, a failure falls back) and with the requested model name put back.
    pub(super) async fn local_json(
        &mut self,
        target: &Target,
        raw: RawResponse,
        usage: &mut Usage,
    ) -> Attempt {
        let name = target.name.clone();
        let bytes = match raw.collect().await {
            Ok(b) => b,
            Err(e) => return Attempt::Retry(reword(&name, &e)),
        };
        let Ok(mut msg) = serde_json::from_slice::<Value>(&bytes) else {
            self.backend_incident(
                &name,
                &BackendError::Invalid("the answer is not JSON".to_owned()),
            );
            return Attempt::Retry(Failure::overloaded(format!(
                "local model {name} is unavailable"
            )));
        };
        let tools = self.tools();
        match check_message(&tools, &msg) {
            GuardVerdict::Failed(f) => return self.guard_failed(target, f, false).await,
            GuardVerdict::Repaired(detail) => {
                repair_message(&tools, &mut msg);
                self.note_verdict(GuardVerdict::Repaired(detail));
            }
            GuardVerdict::Ok => {}
        }
        if let Some(policy) = self.risk_policy() {
            self.signals.command_risk = screen_message(&mut msg, &policy);
        }
        usage.see_message(&msg);
        usage.ttft_ms = Some(elapsed_ms(self.started));
        if !self.p.model.is_empty()
            && let Some(obj) = msg.as_object_mut()
        {
            obj.insert("model".into(), Value::String(self.p.model.clone()));
        }
        let headers = vec![("content-type".into(), "application/json".into())];
        if self.sink.head(200, headers).await.is_err()
            || self.sink.chunk(Bytes::from(msg.to_string())).await.is_err()
        {
            return Attempt::Gone;
        }
        Attempt::Done { status: 200 }
    }
}
