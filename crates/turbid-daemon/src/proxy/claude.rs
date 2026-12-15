//! Forwarding a request to Anthropic.

use super::*;

impl Job {
    /// Forwards to Anthropic with the API key. A 429 or 5xx falls back when another
    /// candidate remains; otherwise the answer passes through untouched.
    pub(super) async fn claude(
        &mut self,
        target: &Target,
        last: bool,
        usage: &mut Usage,
    ) -> Attempt {
        let Some(backend) = self.shared.routing.anthropic(&self.p.cfg) else {
            return Attempt::Retry(Failure::overloaded(format!(
                "{target} needs an Anthropic API key; set {} for the daemon",
                self.p.cfg.proxy.api_key_env
            )));
        };
        let mut body = self.p.body.clone();
        let model = match cross_family(target, &self.p.model) {
            None => None,
            Some(Err(id)) => Some(id),
            Some(Ok(family)) => {
                self.shared
                    .routing
                    .claude_model(&self.p.cfg, &backend, family)
                    .await
            }
        };
        if let Some(m) = model
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("model".into(), Value::String(m));
        }
        let mut raw = match call_claude(&backend, body, &self.p.headers).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "Anthropic unreachable");
                return Attempt::Retry(Failure::overloaded(
                    "Anthropic could not be reached; check the network".to_owned(),
                ));
            }
        };
        self.shared.routing.update_quota(&raw.headers);
        let status = raw.status;
        if (status == 429 || status >= 500) && !last {
            let _ = raw.collect().await;
            return Attempt::Retry(Failure::overloaded(format!("Anthropic answered {status}")));
        }
        let is_sse = raw
            .header("content-type")
            .is_some_and(|c| c.starts_with("text/event-stream"));
        if self.sink.head_sent && !(200..300).contains(&status) {
            // Pings already began a 200 stream: pass the error on as an event.
            let bytes = raw.collect().await.unwrap_or_default();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let kind = v
                .pointer("/error/type")
                .and_then(Value::as_str)
                .unwrap_or("api_error");
            let message = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map_or_else(|| format!("Anthropic answered {status}"), str::to_owned);
            let f = Failure {
                status,
                kind: if kind == "overloaded_error" {
                    "overloaded_error"
                } else {
                    "api_error"
                },
                message,
            };
            let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
            return Attempt::Broken(f);
        }
        let mut parser = SseParser::new();
        // Claude's answer, folded from its events when it may be captured.
        let mut answer =
            (self.p.cfg.capture.enabled && (200..300).contains(&status)).then(Assembler::default);
        // An `error` event a 2xx stream carried, passed on to Claude Code.
        let mut streamed_error: Option<Failure> = None;
        // A 2xx stream is held until its first event that is not a ping: when that is an
        // `error`, the next candidate may still take the request.
        let mut held: Vec<Bytes> = Vec::new();
        if is_sse && (200..300).contains(&status) {
            let mut first: Option<(String, Value)> = None;
            while first.is_none() {
                let Some(chunk) = raw.body.next().await else {
                    break;
                };
                let Ok(chunk) = chunk else {
                    held.clear();
                    break;
                };
                for ev in parser.push(&chunk) {
                    let data = event_data(&ev, answer.is_some());
                    usage.see(&ev.event, &data, self.started);
                    if let Some(a) = answer.as_mut() {
                        a.see(&ev.event, &data);
                    }
                    if first.is_none() && ev.event != "ping" {
                        first = Some((ev.event, data));
                    } else if first.is_some() && ev.event == "error" {
                        streamed_error.get_or_insert_with(|| stream_failure(&data));
                    }
                }
                held.push(chunk);
            }
            match first {
                Some((event, data)) if event == "error" => {
                    let f = stream_failure(&data);
                    if !last {
                        return Attempt::Retry(f);
                    }
                    streamed_error.get_or_insert(f);
                }
                Some(_) => {}
                None => {
                    let f = Failure::overloaded(
                        "Anthropic ended its answer before sending anything".to_owned(),
                    );
                    if !last {
                        return Attempt::Retry(f);
                    }
                    if !self.sink.head_sent {
                        let _ = self.sink.fail(&f).await;
                        return Attempt::Broken(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            }
        }
        if self.sink.head(status, raw.headers.clone()).await.is_err() {
            return Attempt::Gone;
        }
        for chunk in held {
            if self.sink.chunk(chunk).await.is_err() {
                return Attempt::Gone;
            }
        }
        let mut kept: Vec<u8> = Vec::new();
        while let Some(chunk) = raw.body.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    let f = Failure::overloaded(format!("the Anthropic stream broke off ({e})"));
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            };
            if is_sse {
                for ev in parser.push(&chunk) {
                    let data = event_data(&ev, answer.is_some());
                    usage.see(&ev.event, &data, self.started);
                    if let Some(a) = answer.as_mut() {
                        a.see(&ev.event, &data);
                    }
                    if ev.event == "error" {
                        streamed_error.get_or_insert_with(|| stream_failure(&data));
                    }
                }
            } else if kept.len() + chunk.len() <= USAGE_SCAN_LIMIT {
                kept.extend_from_slice(&chunk);
            }
            if self.sink.chunk(chunk).await.is_err() {
                return Attempt::Gone;
            }
        }
        self.sink.close();
        if let Some(f) = streamed_error {
            return Attempt::Broken(f);
        }
        let mut whole = None;
        if !is_sse && let Ok(msg) = serde_json::from_slice::<Value>(&kept) {
            usage.see_message(&msg);
            usage.ttft_ms = Some(elapsed_ms(self.started));
            whole = Some(msg);
        }
        if let Some(a) = answer {
            let msg = if is_sse { a.message() } else { whole };
            if let Some(msg) = msg {
                self.capture(&msg);
            }
        }
        Attempt::Done { status }
    }

    /// Saves the request and Claude's answer to the capture store (ADR-012); a failure to
    /// write is only logged.
    pub(super) fn capture(&self, answer: &Value) {
        let store = self.shared.capture_store();
        let store =
            turbid_core::shadow::CaptureStore::new(store.dir, self.p.cfg.capture.max_per_class);
        if let Err(e) = store.save(self.p.class, &self.p.body, answer) {
            tracing::warn!(error = %e, "could not save a capture");
        }
    }
}

/// What an Anthropic `error` event inside a stream says, as a failure.
pub(super) fn stream_failure(data: &Value) -> Failure {
    let kind = data
        .pointer("/error/type")
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    let message = data
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("no message");
    Failure::overloaded(format!("Anthropic sent an error event ({kind}: {message})"))
}

pub(super) async fn call_claude(
    backend: &Arc<dyn Backend>,
    body: Value,
    headers: &[(String, String)],
) -> Result<RawResponse, BackendError> {
    backend.messages_raw(body, headers).await
}
