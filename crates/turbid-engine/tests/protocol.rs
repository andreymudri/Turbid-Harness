//! Contract tests: lines recorded from claude 2.1.346 against a mock Messages API (see
//! `tests/fixtures/README.md`) must parse into the variants the chat relies on.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use proptest::prelude::*;
use serde_json::{Value, json};
use turbid_engine::protocol::*;

fn fixture(name: &str) -> Vec<(String, Value)> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{name}: {e}"));
            (
                v["dir"].as_str().unwrap_or_default().to_owned(),
                v["line"].clone(),
            )
        })
        .collect()
}

fn outbound(name: &str) -> Vec<Inbound> {
    fixture(name)
        .into_iter()
        .filter(|(d, _)| d == "out")
        .map(|(_, v)| Inbound::from_value(v))
        .collect()
}

/// Paths a fixture line of each kind must carry: a renamed or moved field fails here.
const REQUIRED: &[(&str, &[&str])] = &[
    (
        "can_use_tool",
        &[
            "/request_id",
            "/request/tool_name",
            "/request/input",
            "/request/permission_suggestions",
            "/request/tool_use_id",
        ],
    ),
    (
        "init_response",
        &[
            "/response/response/commands/0/name",
            "/response/response/commands/0/description",
            "/response/response/models/0/value",
            "/response/response/models/0/displayName",
            "/response/response/current_permission_mode",
        ],
    ),
    (
        "text_delta",
        &["/event/delta/text", "/event/index", "/session_id"],
    ),
    (
        "result",
        &[
            "/session_id",
            "/usage/input_tokens",
            "/usage/output_tokens",
            "/subtype",
        ],
    ),
    ("replay", &["/uuid", "/isReplay", "/message/content"]),
    (
        "system_init",
        &["/session_id", "/model", "/permissionMode", "/cwd", "/tools"],
    ),
];

fn kind(v: &Value) -> Option<&'static str> {
    match v["type"].as_str()? {
        "control_request" if v["request"]["subtype"] == "can_use_tool" => Some("can_use_tool"),
        "control_response" if v.pointer("/response/response/commands").is_some() => {
            Some("init_response")
        }
        "stream_event" if v["event"]["delta"]["type"] == "text_delta" => Some("text_delta"),
        "result" => Some("result"),
        "user" if v["isReplay"] == true => Some("replay"),
        "system" if v["subtype"] == "init" => Some("system_init"),
        _ => None,
    }
}

#[test]
fn every_fixture_line_parses_and_known_kinds_keep_their_fields() {
    let mut seen = std::collections::BTreeSet::new();
    for name in [
        "init.jsonl",
        "turn_tool.jsonl",
        "control.jsonl",
        "mention.jsonl",
    ] {
        for (dir, v) in fixture(name) {
            if dir != "out" {
                continue;
            }
            let parsed = Inbound::from_value(v.clone());
            if let Some(k) = kind(&v) {
                seen.insert(k);
                let req = REQUIRED
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, r)| *r)
                    .unwrap_or(&[]);
                for p in req {
                    assert!(v.pointer(p).is_some(), "{name}: {k} lost {p}: {v}");
                }
                assert!(
                    !matches!(parsed, Inbound::Unknown(_)),
                    "{name}: {k} parsed as Unknown"
                );
            }
        }
    }
    for (k, _) in REQUIRED {
        assert!(seen.contains(k), "no fixture line of kind {k}");
    }
}

#[test]
fn turn_with_tool_parses_into_typed_variants() {
    let lines = outbound("turn_tool.jsonl");
    let ask = lines
        .iter()
        .find_map(|l| match l {
            Inbound::ControlRequest(ControlRequestIn {
                request: ControlIn::CanUseTool(c),
                ..
            }) => Some(c.clone()),
            _ => None,
        })
        .expect("a can_use_tool request");
    assert_eq!(ask.tool_name, "Write");
    assert_eq!(ask.input["content"], "hi\n");
    assert_eq!(ask.tool_use_id.as_deref(), Some("toolu_01"));
    assert!(!ask.permission_suggestions.is_empty());

    let tool_use = lines.iter().any(|l| {
        matches!(l, Inbound::Assistant(a) if a.message.content.iter().any(|b| matches!(b, ContentBlock::ToolUse { name, .. } if name == "Write")))
    });
    assert!(tool_use, "assistant tool_use block");
    let result = lines.iter().any(|l| {
        matches!(l, Inbound::User(u) if u.message.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if tool_use_id == "toolu_01")))
    });
    assert!(result, "tool_result block");
    let deltas: String = lines
        .iter()
        .filter_map(|l| match l {
            Inbound::StreamEvent(s) => match &s.event {
                StreamEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(deltas.contains("I'll create the file."), "{deltas}");
    assert!(
        lines
            .iter()
            .any(|l| matches!(l, Inbound::Result(r) if r.subtype == "success"))
    );
}

#[test]
fn init_response_gives_commands_models_and_mode() {
    let lines = outbound("init.jsonl");
    let info = lines
        .iter()
        .find_map(|l| match l {
            Inbound::ControlResponse(r) => r.response.result().ok(),
            _ => None,
        })
        .expect("initialize response");
    let info: InitInfo = serde_json::from_value(info).expect("InitInfo");
    assert!(!info.commands.is_empty());
    assert!(
        info.commands
            .iter()
            .any(|c| c.name == "compact" && c.builtin)
    );
    assert!(!info.models.is_empty());
    assert_eq!(info.current_permission_mode.as_deref(), Some("default"));
    let sys = lines
        .iter()
        .find_map(|l| match l {
            Inbound::System(s) => s.init(),
            _ => None,
        })
        .expect("system init");
    assert!(sys.tools.iter().any(|t| t == "Write"));
}

#[test]
fn control_answers_are_matched_by_request_id() {
    let lines = outbound("control.jsonl");
    let answers: Vec<_> = lines
        .iter()
        .filter_map(|l| match l {
            Inbound::ControlResponse(r) => Some(r.response.clone()),
            _ => None,
        })
        .collect();
    let mode = answers.iter().find(|a| a.request_id == "c2").expect("c2");
    assert_eq!(mode.result().expect("ok")["mode"], "plan");
    let model = answers.iter().find(|a| a.request_id == "c3").expect("c3");
    assert!(model.result().is_err(), "set_model against the mock fails");
    assert!(
        answers.iter().any(|a| a.request_id == "c5"),
        "interrupt answered"
    );
}

#[test]
fn unknown_types_and_fields_are_kept_not_rejected() {
    let v = json!({"type": "brand_new_event", "x": 1});
    assert_eq!(Inbound::from_value(v.clone()), Inbound::Unknown(v));
    let v =
        json!({"type": "result", "subtype": "success", "new_field": {"a": 1}, "session_id": "s"});
    assert!(
        matches!(Inbound::from_value(v), Inbound::Result(r) if r.session_id.as_deref() == Some("s"))
    );
    let v = json!({"type": "assistant", "message": {"content": [{"type": "fancy_block"}]}});
    assert!(
        matches!(Inbound::from_value(v), Inbound::Assistant(a) if matches!(a.message.content[0], ContentBlock::Other(_)))
    );
    assert!(Inbound::parse("not json").is_err());
}

#[test]
fn outbound_lines_have_the_recorded_shapes() {
    let allow = out::permission(
        "r1",
        &PermissionAnswer::Allow {
            updated_input: json!({"a": 1}),
            remember: vec![
                json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"}),
            ],
        },
    );
    assert_eq!(allow["response"]["response"]["behavior"], "allow");
    assert_eq!(
        allow["response"]["response"]["updatedPermissions"][0]["mode"],
        "acceptEdits"
    );
    let recorded = fixture("turn_tool.jsonl")
        .into_iter()
        .find(|(d, v)| d == "in" && v["type"] == "control_response")
        .map(|(_, v)| v)
        .expect("recorded answer");
    assert_eq!(
        recorded["response"]["subtype"],
        allow["response"]["subtype"]
    );
    let req = out::control_request(
        "x",
        &ControlOut::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    assert_eq!(
        req["request"],
        json!({"subtype": "set_permission_mode", "mode": "plan"})
    );
    let req = out::control_request("x", &ControlOut::Initialize);
    assert_eq!(req["request"], json!({"subtype": "initialize"}));
    let u = out::user("u1", vec![out::text("hi")]);
    assert_eq!(u["uuid"], "u1");
    assert_eq!(u["message"]["content"][0]["text"], "hi");
}

proptest! {
    #[test]
    fn arbitrary_lines_never_panic(s in ".{0,400}") {
        let _ = Inbound::parse(&s);
    }

    #[test]
    fn truncated_fixture_lines_never_panic(cut in 0usize..4000) {
        for (_, v) in fixture("turn_tool.jsonl") {
            let s = v.to_string();
            let end = s.char_indices().map(|(i, _)| i).take_while(|i| *i <= cut).last().unwrap_or(0);
            let _ = Inbound::parse(&s[..end]);
        }
    }

    #[test]
    fn json_of_any_shape_classifies(t in prop_oneof![Just("system".to_owned()), Just("assistant".to_owned()), Just("user".to_owned()), Just("stream_event".to_owned()), Just("result".to_owned()), Just("control_request".to_owned()), Just("control_response".to_owned()), ".{0,10}"], n in any::<i64>()) {
        let v = json!({"type": t, "message": n, "event": n, "request": n, "response": n, "subtype": n});
        let _ = Inbound::from_value(v);
    }
}
