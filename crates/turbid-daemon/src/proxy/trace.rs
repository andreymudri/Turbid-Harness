//! The trace each request leaves.

use super::*;

impl Job {
    pub(super) fn finish(
        &self,
        served: &Target,
        failed: &[(Target, Failure)],
        usage: &Usage,
        status: u16,
        detail: Option<String>,
    ) {
        let mut t = trace_base(&self.p, self.started, &self.trace_id);
        t.rule = Some(self.decision.rule.clone());
        t.tokens_in = usage.tokens_in;
        t.tokens_out = usage.tokens_out;
        t.ttft_ms = usage.ttft_ms;
        let ok = (200..300).contains(&status);
        if served.kind == TargetKind::Local && ok {
            let pricing = &self.p.cfg.pricing;
            t.cost_avoided_usd = f64::from(usage.tokens_in) * pricing.reference_input_per_mtok
                / 1e6
                + f64::from(usage.tokens_out) * pricing.reference_output_per_mtok / 1e6;
        }
        t.guard = self.guard_note.clone();
        t.signals = self.signals.clone();
        let mut reason = self.decision.reason.clone();
        match failed.first() {
            None => {
                t.target = served.to_string();
                t.verdict = match (ok, self.repaired) {
                    (true, true) => Verdict::Repaired,
                    (true, false) => Verdict::Ok,
                    (false, _) => Verdict::Failed,
                };
                t.detail = detail;
            }
            Some((first, _)) => {
                for (ft, f) in failed {
                    reason.push_str(&format!("; {ft} failed ({})", f.message));
                }
                reason.push_str(&format!("; fell back to {served}"));
                t.target = first.to_string();
                t.verdict = if ok {
                    Verdict::Escalated
                } else {
                    Verdict::Failed
                };
                t.escalated_to = Some(served.to_string());
                t.detail = Some(
                    failed
                        .iter()
                        .map(|(ft, f)| format!("{ft}: {}", f.message))
                        .collect::<Vec<_>>()
                        .join("; "),
                );
            }
        }
        t.reason = reason;
        record(&self.shared, t);
    }

    pub(super) fn finish_failed(
        &self,
        failed: &[(Target, Failure)],
        usage: &Usage,
        last: Option<Target>,
    ) {
        let mut t = trace_base(&self.p, self.started, &self.trace_id);
        t.rule = Some(self.decision.rule.clone());
        t.tokens_in = usage.tokens_in;
        t.tokens_out = usage.tokens_out;
        t.ttft_ms = usage.ttft_ms;
        t.guard = self.guard_note.clone();
        t.signals = self.signals.clone();
        // A turn the guard ended mid-stream that started a cool-off is an escalation.
        t.verdict = match &self.escalated {
            Some(to) => {
                t.escalated_to = Some(to.to_string());
                Verdict::Escalated
            }
            None => Verdict::Failed,
        };
        let first = failed
            .first()
            .map(|(t, _)| t.clone())
            .or(last)
            .unwrap_or_else(|| self.decision.target.clone());
        t.target = first.to_string();
        let mut reason = self.decision.reason.clone();
        for (ft, f) in failed {
            reason.push_str(&format!("; {ft} failed ({})", f.message));
        }
        t.reason = reason;
        t.detail = Some(
            failed
                .iter()
                .map(|(ft, f)| format!("{ft}: {}", f.message))
                .collect::<Vec<_>>()
                .join("; "),
        );
        record(&self.shared, t);
    }
}

/// A trace for `p` with no outcome yet, with id `id`. Metadata only.
pub(super) fn trace_base(p: &Parsed, started: Instant, id: &str) -> TraceRecord {
    TraceRecord {
        id: id.to_owned(),
        ts_ms: now_ms(),
        session: p.session.clone(),
        class: p.class,
        agent_type: p.agent_type.clone(),
        origin: Some("proxy".to_owned()),
        target: String::new(),
        rule: None,
        reason: String::new(),
        tokens_in: 0,
        tokens_out: 0,
        ttft_ms: None,
        duration_ms: elapsed_ms(started),
        verdict: Verdict::Ok,
        detail: None,
        escalated_to: None,
        cost_avoided_usd: 0.0,
        guard: None,
        signals: Default::default(),
    }
}

pub(super) fn record(shared: &Shared, t: TraceRecord) {
    if let Err(e) = lock(&shared.traces).insert(&t) {
        tracing::warn!(error = %e, "could not write a trace");
    }
    shared.broadcast(Event::Trace(t));
}
