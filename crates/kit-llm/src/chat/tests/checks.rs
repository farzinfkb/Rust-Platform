//! What is refused before anything is sent, and what is taken out.

use ports::llm_chat::{
    ChatError, ChatMessage, ChatRequest, ContentPart, MediaSource, OutputFormat, ToolCall,
    ToolChoice, ToolResult, ToolSpec,
};
use serde_json::json;

use super::super::check::{MAX_MEDIA_BYTES, MAX_PART_BYTES, MAX_TEXT_BYTES, check, withhold};
use super::{ask, bytes, call, call_with, result, schema, sent, state, tool};
use crate::core::ProviderId;

fn refusal(request: &ChatRequest) -> Option<&'static str> {
    match check(request) {
        Ok(_) => None,
        Err(ChatError::InvalidRequest(why)) => Some(why),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn conversations_have_an_order() {
    let user = || ChatMessage::user("a");
    let calls = |ids: &[&str]| ChatMessage::assistant(ids.iter().map(|id| call(id)).collect());
    let results =
        |ids: &[&str]| ChatMessage::tool_results(ids.iter().map(|id| result(id, false)).collect());
    let text = || ChatMessage::assistant(vec![ContentPart::Text("b".into())]);
    for (messages, want) in [
        (vec![user()], None),
        (vec![user(), user()], None),
        (vec![user(), text(), user()], None),
        (vec![user(), calls(&["1", "2"]), results(&["2", "1"])], None),
        (vec![user(), calls(&["1"]), results(&["1"]), user()], None),
        (vec![], Some("the first message must be from the user")),
        (
            vec![text()],
            Some("the first message must be from the user"),
        ),
        (
            vec![user(), text()],
            Some("the last message must not be from the model"),
        ),
        (
            vec![user(), calls(&["1"]), user()],
            Some("a tool call without its result"),
        ),
        (
            vec![user(), calls(&["1", "2"]), results(&["1"])],
            Some("a tool call without its result"),
        ),
        (
            vec![user(), results(&["1"])],
            Some("a tool result without its call"),
        ),
        (
            vec![user(), calls(&["1", "1"]), results(&["1", "1"])],
            Some("two tool calls of one id"),
        ),
        (
            vec![user(), calls(&["1"]), results(&["1", "1"])],
            Some("a tool result without its call"),
        ),
        (
            vec![ChatMessage::user_parts(vec![])],
            Some("a message without parts"),
        ),
        (
            vec![ChatMessage::user_parts(vec![call("1")])],
            Some("a part that does not belong to the role"),
        ),
    ] {
        assert_eq!(refusal(&ask(messages.clone())), want, "{messages:?}");
    }
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let good = || ask(vec![ChatMessage::user("a")]);
    let refused = |change: fn(&mut ChatRequest)| {
        let mut request = good();
        change(&mut request);
        refusal(&request)
    };
    assert_eq!(refusal(&good()), None);
    assert_eq!(refused(|r| r.max_tokens = 0), Some("max_tokens is zero"));
    assert_eq!(
        refused(|r| r.temperature = Some(f32::NAN)),
        Some("temperature")
    );
    assert_eq!(refused(|r| r.temperature = Some(2.1)), Some("temperature"));
    let many = refused(|r| r.model.fallbacks = vec!["a/b".into(); 9]);
    assert_eq!(many, Some("too many fallbacks"));
    let twice = refused(|r| r.tools = vec![tool("a"), tool("a")]);
    assert_eq!(twice, Some("two tools of one name"));
    let long = refused(|r| r.tools = vec![tool(&"a".repeat(65))]);
    assert_eq!(long, Some("the name of a tool"));
    let shape = refused(|r| {
        r.tools = vec![tool("a")];
        r.tools[0].input_schema = json!([]);
    });
    assert_eq!(shape, Some("the schema of a tool"));
    let none = refused(|r| r.tool_choice = ToolChoice::Required);
    assert_eq!(none, Some("no tools to choose from"));
    let absent = refused(|r| {
        r.tools = vec![tool("a")];
        r.tool_choice = ToolChoice::Named("b".into());
    });
    assert_eq!(absent, Some("the chosen tool is not there"));
    let both = refused(|r| {
        r.tools = vec![tool("a")];
        r.tool_choice = ToolChoice::Required;
        r.output = schema();
    });
    assert_eq!(both, Some("a forced tool and a structured answer"));
    let same = refused(|r| {
        r.tools = vec![tool("a")];
        r.output = OutputFormat::ForcedTool(tool("a"));
    });
    assert_eq!(same, Some("two tools of one name"));
}

#[test]
fn files_and_text_have_limits() {
    let image = |mime: &str, source| ContentPart::Image {
        mime: mime.into(),
        source,
    };
    let of = |bytes: usize| MediaSource::Bytes(vec![0; bytes].into());
    let parts = |parts| refusal(&ask(vec![ChatMessage::user_parts(parts)]));
    assert_eq!(parts(vec![image("image/png", of(MAX_PART_BYTES))]), None);
    assert_eq!(
        parts(vec![image("image/png", of(MAX_PART_BYTES + 1))]),
        Some("file too large")
    );
    let half = of(MAX_MEDIA_BYTES / 2);
    let two = || vec![image("image/png", half.clone()); 2];
    assert_eq!(parts(two()), None);
    let mut three = two();
    three.push(image("image/png", of(1)));
    assert_eq!(parts(three), Some("files too large"));
    assert_eq!(
        parts(vec![image("image/png", of(0))]),
        Some("an empty file")
    );
    assert_eq!(
        parts(vec![image("image/svg+xml", of(1))]),
        Some("the type of a picture")
    );
    let plain = MediaSource::Url("http://example.com/a.png".into());
    assert_eq!(
        parts(vec![image("image/png", plain)]),
        Some("the address of a file")
    );
    let mut request = ask(vec![ChatMessage::user("a".repeat(MAX_TEXT_BYTES))]);
    assert_eq!(refusal(&request), Some("text too large"));
    request.system.clear();
    assert_eq!(refusal(&request), None);

    // What is no text of a message counts as well.
    let big = || json!({"x": "a".repeat(MAX_TEXT_BYTES)});
    let with_state = vec![
        ChatMessage::assistant(vec![state("anthropic", big())]),
        ChatMessage::user("b"),
    ];
    let with_call = vec![
        ChatMessage::assistant(vec![call_with("1", big())]),
        ChatMessage::tool_results(vec![result("1", false)]),
    ];
    for rest in [with_state, with_call] {
        let messages = [vec![ChatMessage::user("a")], rest].concat();
        assert_eq!(refusal(&ask(messages)), Some("text too large"));
    }
    let mut request = ask(vec![ChatMessage::user("a")]);
    request.tools = vec![ToolSpec::new("find", "", big())];
    assert_eq!(refusal(&request), Some("text too large"));
    request.tools.clear();
    request.output = OutputFormat::ForcedTool(ToolSpec::new("find", "", big()));
    assert_eq!(refusal(&request), Some("text too large"));
}

#[test]
fn contact_details_leave_every_text() {
    let mut request = ask(vec![
        ChatMessage::user_parts(vec![
            ContentPart::Text("mail a@example.com".into()),
            ContentPart::Pdf {
                name: Some("a@example.com.pdf".into()),
                source: bytes(),
            },
        ]),
        ChatMessage::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: "c1".into(),
            name: "find".into(),
            input: json!({"to": [{"mail": "a@example.com"}], "id": 7}),
        })]),
        ChatMessage::tool_results(vec![ToolResult {
            text: "a@example.com".into(),
            ..result("c1", false)
        }]),
    ]);
    request.system = "Ask a@example.com".into();
    withhold(&mut request);
    let body = sent(ProviderId::OpenAi, &request).unwrap().to_string();
    assert!(!body.contains("example.com"), "{body}");
}

#[test]
fn contact_details_leave_the_input_and_the_description_of_tools() {
    let input = json!({
        "a@example.com": 1, "b@example.com": 2, "phone": 989_121_234_567_u64, "low": -989_121_234_567_i64,
        "count": 12_345_678, "price": 12_345_678_901.5, "list": ["www.example.com"], "note": "fine",
    });
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![call_with("1", input)]),
        ChatMessage::tool_results(vec![result("1", false)]),
    ]);
    let described = |name| {
        let schema = json!({"$schema": "https://json-schema.org/draft/2020-12/schema"});
        ToolSpec::new(name, "Ask a@example.com", schema)
    };
    request.tools = vec![described("find")];
    request.output = OutputFormat::ForcedTool(described("reply"));
    withhold(&mut request);

    let ContentPart::ToolCall(call) = &request.messages[1].parts[0] else {
        panic!("no call");
    };
    assert_eq!(call.input["phone"], "[number]");
    assert_eq!(call.input["low"], "[number]");
    assert_eq!(call.input["count"], 12_345_678);
    assert_eq!(call.input["price"], 12_345_678_901.5);
    assert_eq!(call.input["list"], json!(["[link]"]));
    assert_eq!(call.input["note"], "fine");
    assert_eq!(call.input.as_object().unwrap().len(), 8, "no field is lost");
    assert!(!call.input.to_string().contains("example.com"));
    let OutputFormat::ForcedTool(reply) = &request.output else {
        panic!("no tool");
    };
    for tool in [&request.tools[0], reply] {
        assert_eq!(tool.description, "Ask [email]");
        assert!(
            tool.input_schema["$schema"]
                .as_str()
                .unwrap()
                .starts_with("https://")
        );
    }
}

#[test]
fn reasoning_behind_a_text_that_changed_is_left_out() {
    let signed = |n: u8| state("anthropic", json!({"type": "thinking", "signature": n}));
    let text = |text: &str| ContentPart::Text(text.into());
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![
            signed(1),
            text("Mail a@example.com"),
            signed(2),
            state("google", json!("s")),
        ]),
        ChatMessage::user("b"),
        ChatMessage::assistant(vec![signed(3), text("Fine"), signed(4)]),
        ChatMessage::user("c"),
    ]);
    withhold(&mut request);
    assert_eq!(
        request.messages[1].parts,
        [signed(1), text("Mail [email]"), state("google", json!("s"))]
    );
    assert_eq!(
        request.messages[3].parts,
        [signed(3), text("Fine"), signed(4)]
    );
}
