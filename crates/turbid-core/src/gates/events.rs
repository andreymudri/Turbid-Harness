//! The gate events `turbid hook` appends to `<data_dir>/gates/events.jsonl`, summed up for
//! `turbid gates report`, `/stats` and the dashboard.

use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GateSummary {
    /// Stop hooks that let a task finish (forced or not).
    pub tasks: u32,
    /// Tasks that finished with no Stop block.
    pub first_try: u32,
    pub mean_diff_lines: f64,
    pub forced: u32,
    /// `hook gate` of blocks and denials, commonest first (ties by name).
    pub top_reasons: Vec<(String, u32)>,
    /// Events read at all (none: there is nothing to show).
    pub events: u32,
}

/// Sums up the events since `since_ms` (unix ms); unreadable lines are skipped.
pub fn summary(lines: &str, since_ms: u64) -> GateSummary {
    let mut s = GateSummary::default();
    let mut diff_total = 0u64;
    let mut reasons: BTreeMap<String, u32> = BTreeMap::new();
    for e in lines
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["time_ms"].as_u64().is_some_and(|t| t >= since_ms))
    {
        s.events += 1;
        let (hook, result) = (
            e["hook"].as_str().unwrap_or(""),
            e["result"].as_str().unwrap_or(""),
        );
        match result {
            "release" | "forced_release" if hook == "stop" => {
                s.tasks += 1;
                diff_total += e["diff_lines"].as_u64().unwrap_or(0);
                if result == "forced_release" {
                    s.forced += 1;
                } else if e["first_try"] == true {
                    s.first_try += 1;
                }
            }
            "block" | "deny" => {
                let gate = e["gate"].as_str().unwrap_or("?");
                *reasons.entry(format!("{hook} {gate}")).or_insert(0) += 1;
            }
            _ => {}
        }
    }
    if s.tasks > 0 {
        s.mean_diff_lines = diff_total as f64 / f64::from(s.tasks);
    }
    let mut top: Vec<(String, u32)> = reasons.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(3);
    s.top_reasons = top;
    s
}

impl GateSummary {
    /// One line for `/stats` and the dashboard; `None` with no events.
    pub fn line(&self) -> Option<String> {
        if self.events == 0 {
            return None;
        }
        let mut out = if self.tasks == 0 {
            "Gates: no task finished yet".to_owned()
        } else {
            format!(
                "Gates: {} tasks, {}% first try, {:.0} diff lines on average, {} forced",
                self.tasks,
                self.first_try * 100 / self.tasks,
                self.mean_diff_lines,
                self.forced
            )
        };
        if !self.top_reasons.is_empty() {
            let r: Vec<String> = self
                .top_reasons
                .iter()
                .map(|(g, n)| format!("{g} ({n})"))
                .collect();
            out.push_str(&format!("; most blocked: {}", r.join(", ")));
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: &str = r#"{"time_ms":5,"hook":"stop","gate":"all","result":"release","diff_lines":99,"first_try":true}
{"time_ms":10,"hook":"pre-tool","gate":"scope","result":"deny"}
{"time_ms":11,"hook":"pre-tool","gate":"pre_write","result":"allow"}
{"time_ms":12,"hook":"stop","gate":"patterns","result":"block","diff_lines":40}
{"time_ms":13,"hook":"stop","gate":"patterns","result":"block","diff_lines":40}
{"time_ms":14,"hook":"stop","gate":"all","result":"release","diff_lines":30,"first_try":false}
not json
{"time_ms":15,"hook":"stop","gate":"all","result":"release","diff_lines":10,"first_try":true}
{"time_ms":16,"hook":"stop","gate":"check","result":"forced_release","diff_lines":20,"first_try":false}
{"time_ms":17,"hook":"post-tool","gate":"lint","result":"block"}
"#;

    #[test]
    fn tasks_first_tries_and_reasons_since_a_time() {
        let s = summary(EVENTS, 10);
        assert_eq!(s.tasks, 3);
        assert_eq!(s.first_try, 1);
        assert_eq!(s.forced, 1);
        assert_eq!(s.mean_diff_lines, 20.0);
        assert_eq!(
            s.top_reasons,
            vec![
                ("stop patterns".to_owned(), 2),
                ("post-tool lint".to_owned(), 1),
                ("pre-tool scope".to_owned(), 1),
            ]
        );
        let line = s.line().unwrap();
        assert!(
            line.contains("3 tasks") && line.contains("33% first try"),
            "{line}"
        );
        assert!(line.contains("stop patterns (2)"), "{line}");
    }

    #[test]
    fn no_events_no_line() {
        assert_eq!(summary("", 0).line(), None);
        assert_eq!(summary(EVENTS, 1000).line(), None);
        let only_blocks = summary(
            r#"{"time_ms":1,"hook":"stop","gate":"budget","result":"block"}"#,
            0,
        );
        assert!(
            only_blocks
                .line()
                .unwrap()
                .starts_with("Gates: no task finished yet")
        );
    }
}
