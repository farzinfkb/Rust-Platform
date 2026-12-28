//! Runs with a model that answers from a script, on paused time.
#![cfg(feature = "runtime")]
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use kit_ai_agent::{
    AbortSignal, ActionRecord, AgentError, AgentRun, AgentSpec, AgentTool, Cause, MAX_CALLS,
    RegistryError, SETTLE, TOOL_TIMED_OUT, TOOL_UNFINISHED, ToolFailure, ToolOutcome, ToolRegistry,
    ToolTraits, run, run_on,
};
use ports::llm_chat::{
    CallMeta, ChatError, ChatMessage, ChatRequest, ChatResponse, ChatRole, ChatStop, ChatUsage,
    ContentPart, LlmChatPort, ModelSelector, Refusal, ToolCall, ToolSpec,
};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

const SECOND: Duration = Duration::from_secs(1);

type Answer = (Duration, Result<ChatResponse, ChatError>);

/// Answers from a script and keeps what it was asked.
#[derive(Default)]
struct Script {
    answers: Mutex<VecDeque<Answer>>,
    asked: Mutex<Vec<ChatRequest>>,
}

impl Script {
    fn of(answers: impl IntoIterator<Item = Result<ChatResponse, ChatError>>) -> Self {
        Self::timed(answers.into_iter().map(|a| (Duration::ZERO, a)))
    }

    fn timed(answers: impl IntoIterator<Item = Answer>) -> Self {
        Script {
            answers: Mutex::new(answers.into_iter().collect()),
            asked: Mutex::default(),
        }
    }

    fn asked(&self) -> Vec<ChatRequest> {
        self.asked.lock().unwrap().clone()
    }

    fn routes(&self) -> Vec<String> {
        self.asked().into_iter().map(|r| r.model.route).collect()
    }
}

#[async_trait]
impl LlmChatPort for Script {
    fn is_configured(&self) -> bool {
        true
    }

    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, ChatError> {
        self.asked.lock().unwrap().push(request);
        let (wait, answer) = self.answers.lock().unwrap().pop_front().unwrap();
        sleep(wait).await;
        answer
    }
}

fn answer(route: &str, parts: Vec<ContentPart>, stop: ChatStop) -> ChatResponse {
    let mut answer = ChatResponse::new(route, parts, stop);
    answer.usage = ChatUsage::new(100, 10);
    answer.usage.cost_micro_usd = Some(7);
    answer.served_model = Some(format!("{route}-1"));
    answer
}

fn says(text: &str) -> Result<ChatResponse, ChatError> {
    Ok(answer(
        "a/one",
        vec![ContentPart::Text(text.into())],
        ChatStop::EndTurn,
    ))
}

fn asks_with(calls: &[(&str, Value)], stop: ChatStop) -> Result<ChatResponse, ChatError> {
    let call = |(i, (name, input)): (usize, &(&str, Value))| {
        ContentPart::ToolCall(ToolCall {
            id: i.to_string(),
            name: (*name).to_owned(),
            input: input.clone(),
        })
    };
    Ok(answer(
        "a/one",
        calls.iter().enumerate().map(call).collect(),
        stop,
    ))
}

fn asks(names: &[&str]) -> Result<ChatResponse, ChatError> {
    let calls: Vec<_> = names.iter().map(|n| (*n, json!({}))).collect();
    asks_with(&calls, ChatStop::ToolUse)
}

/// What a tool of a test does.
#[derive(Clone)]
enum Does {
    Ends(Duration, Result<ToolOutcome, ToolFailure>),
    /// Writes after this time, unless it hears before that the time is over.
    Writes(Duration),
}

struct Tool {
    name: &'static str,
    traits: ToolTraits,
    offered: bool,
    does: Does,
    called: Mutex<Vec<Instant>>,
}

#[async_trait]
impl AgentTool<str> for Tool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn spec(&self, ctx: &str) -> Option<ToolSpec> {
        self.offered
            .then(|| ToolSpec::new("other", format!("for {ctx}"), json!({ "type": "object" })))
    }

    fn traits(&self) -> ToolTraits {
        self.traits
    }

    fn accepts(&self, input: &Value) -> bool {
        input.is_object() && input.get("bad").is_none()
    }

    async fn call(
        &self,
        _ctx: &str,
        call: &ToolCall,
        abort: &AbortSignal,
    ) -> Result<ToolOutcome, ToolFailure> {
        self.called.lock().unwrap().push(Instant::now());
        match self.does.clone() {
            Does::Ends(after, result) => {
                sleep(after).await;
                result.map(|mut outcome| {
                    if let Some(action) = &mut outcome.action {
                        action.tool.clone_from(&call.name);
                    }
                    outcome
                })
            }
            Does::Writes(after) => tokio::select! {
                () = sleep(after) => Ok(ToolOutcome::action(call, true, "written")),
                () = abort.aborted() => {
                    assert!(abort.is_aborted());
                    Err(ToolFailure::Failed("stopped before the write".into()))
                }
            },
        }
    }
}

fn tool(name: &'static str, traits: ToolTraits, does: Does) -> Arc<Tool> {
    Arc::new(Tool {
        name,
        traits,
        offered: true,
        does,
        called: Mutex::default(),
    })
}

fn done(ok: bool, message: &str) -> Result<ToolOutcome, ToolFailure> {
    let call = ToolCall {
        id: String::new(),
        name: String::new(),
        input: json!({}),
    };
    Ok(ToolOutcome::action(&call, ok, message))
}

fn reads(name: &'static str) -> Arc<Tool> {
    let found = Ok(ToolOutcome::text("found"));
    tool(
        name,
        ToolTraits::stepping(),
        Does::Ends(Duration::ZERO, found),
    )
}

fn calls(tool: &Tool) -> usize {
    tool.called.lock().unwrap().len()
}

fn spec() -> AgentSpec {
    let model = ModelSelector {
        route: "a/one".into(),
        fallbacks: vec!["a/two".into(), "a/three".into()],
    };
    let hello = vec![ChatMessage::user("hello")];
    let mut spec = AgentSpec::new(model, CallMeta::app("reply"), hello, 500);
    spec.system = "be kind".into();
    spec
}

fn registry(tools: &[Arc<Tool>]) -> ToolRegistry<str> {
    let tools = tools
        .iter()
        .map(|t| Arc::clone(t) as Arc<dyn AgentTool<str>>);
    ToolRegistry::new(tools.collect()).unwrap()
}

async fn once(llm: &Script, tools: &[Arc<Tool>]) -> Result<AgentRun, Box<AgentError>> {
    run(llm, &registry(tools), "anna", spec()).await
}

async fn with_next(llm: &Script, tools: &[Arc<Tool>]) -> Result<AgentRun, Box<AgentError>> {
    run_on(llm, &registry(tools), "anna", spec()).await
}

fn log(actions: &[ActionRecord]) -> Vec<(&str, bool, &str)> {
    actions
        .iter()
        .map(|a| (a.tool.as_str(), a.ok, a.message.as_str()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn an_answer_without_tools_is_one_call() {
    let llm = Script::of([says("hi")]);
    let run = once(&llm, &[]).await.unwrap();
    assert_eq!((run.text.as_str(), run.stop), ("hi", ChatStop::EndTurn));
    assert_eq!(run.usage.input_tokens, Some(100));
    assert_eq!(run.usage.cost_micro_usd, Some(7));
    assert_eq!(run.route.as_deref(), Some("a/one"));
    assert_eq!(run.served_model.as_deref(), Some("a/one-1"));
    let asked = &llm.asked()[0];
    assert_eq!((asked.system.as_str(), asked.max_tokens), ("be kind", 500));
    assert_eq!(asked.model, spec().model);
    assert!(asked.tools.is_empty());
    assert_eq!(asked.options.timeout, Some(SECOND * 30));
}

#[tokio::test(start_paused = true)]
async fn the_model_sees_what_its_tools_found() {
    let llm = Script::of([asks(&["find", "find"]), says("it is blue")]);
    let find = reads("find");
    let hidden = Arc::new(Tool {
        name: "hidden",
        offered: false,
        traits: ToolTraits::stepping().max_steps(9),
        does: Does::Writes(SECOND),
        called: Mutex::default(),
    });
    let run = once(&llm, &[Arc::clone(&find), hidden]).await.unwrap();
    assert_eq!(run.text, "it is blue");
    assert_eq!(run.usage.input_tokens, Some(200));
    assert_eq!(run.usage.cost_micro_usd, Some(14));
    assert_eq!(calls(&find), 2);

    let asked = llm.asked();
    let offered: Vec<_> = asked[0]
        .tools
        .iter()
        .map(|t| (&*t.name, &*t.description))
        .collect();
    assert_eq!(offered, [("find", "for anna")]);
    let [_, called, results] = &asked[1].messages[..] else {
        panic!("{:?}", asked[1].messages);
    };
    assert_eq!((called.role, called.parts.len()), (ChatRole::Assistant, 2));
    assert_eq!(results.role, ChatRole::Tool);
    let ids: Vec<_> = results
        .parts
        .iter()
        .map(|p| match p {
            ContentPart::ToolResult(r) => (&*r.call_id, &*r.name, &*r.text, r.is_error),
            other => panic!("{other:?}"),
        })
        .collect();
    let found = |id| (id, "find", "found", false);
    assert_eq!(ids, [found("0"), found("1")]);
}

#[tokio::test(start_paused = true)]
async fn a_run_has_as_many_steps_as_its_tools_need() {
    let slow = Does::Ends(Duration::ZERO, done(true, "noted"));
    let note = tool("note", ToolTraits::default(), slow);
    let llm = Script::of([asks(&["note"])]);
    let run = once(&llm, &[note]).await.unwrap();
    assert_eq!(log(&run.actions), [("note", true, "noted")]);
    assert_eq!(run.text, "");

    let find = reads("find");
    let llm = Script::of((0..4).map(|_| asks(&["find"])));
    let run = once(&llm, std::slice::from_ref(&find)).await.unwrap();
    assert_eq!((run.text.as_str(), calls(&find)), ("", 4));

    let found = Does::Ends(Duration::ZERO, Ok(ToolOutcome::text("found")));
    let two = tool("two", ToolTraits::stepping().max_steps(2), found);
    let llm = Script::of((0..2).map(|_| asks(&["two"])));
    once(&llm, &[two]).await.unwrap();
    assert_eq!(llm.asked().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_tool_can_end_the_turn() {
    let handed = Does::Ends(Duration::ZERO, done(true, "handed over"));
    let hand_over = tool("hand_over", ToolTraits::stopping(), handed);
    let llm = Script::of([asks(&["find", "hand_over"])]);
    let run = once(&llm, &[reads("find"), hand_over]).await.unwrap();
    assert_eq!(run.stops, ["hand_over"]);

    let ends = done(true, "checking").map(ToolOutcome::ending_the_turn);
    let check = tool(
        "check",
        ToolTraits::stepping(),
        Does::Ends(Duration::ZERO, ends),
    );
    let llm = Script::of([asks(&["check"])]);
    let run = once(&llm, &[check]).await.unwrap();
    assert_eq!(run.stops, ["check"]);
}

#[tokio::test(start_paused = true)]
async fn calls_of_one_answer_run_at_the_same_time() {
    let slow = |name, seconds| {
        let end = Does::Ends(SECOND * seconds, done(true, "ok"));
        tool(name, ToolTraits::default(), end)
    };
    let llm = Script::of([asks(&["b", "a"])]);
    let run = once(&llm, &[slow("a", 2), slow("b", 3)]).await.unwrap();
    assert_eq!(run.duration, SECOND * 3);
    assert_eq!(log(&run.actions), [("b", true, "ok"), ("a", true, "ok")]);
}

#[tokio::test(start_paused = true)]
async fn a_tool_that_failed_is_told_to_the_model() {
    let fails = Err(ToolFailure::Failed("no such order".into()));
    let find = tool(
        "find",
        ToolTraits::stepping(),
        Does::Ends(Duration::ZERO, fails),
    );
    let llm = Script::of([asks(&["find"]), says("I cannot find it")]);
    let run = once(&llm, &[find]).await.unwrap();
    assert_eq!(run.text, "I cannot find it");
    assert_eq!(log(&run.actions), [("find", false, "no such order")]);
    let asked = llm.asked();
    let ContentPart::ToolResult(told) = &asked[1].messages[2].parts[0] else {
        panic!("no result");
    };
    assert_eq!((told.text.as_str(), told.is_error), ("no such order", true));
}

/// The good call of a bad answer does not run either, so the next model starts from nothing.
#[tokio::test(start_paused = true)]
async fn an_answer_with_a_bad_call_runs_nothing_and_goes_to_the_next_model() {
    let ok = ("write", json!({}));
    let bad = [
        asks_with(&[ok.clone(), ("nobody", json!({}))], ChatStop::ToolUse),
        asks_with(&[ok.clone(), ("hidden", json!({}))], ChatStop::ToolUse),
        asks_with(
            &[ok.clone(), ("write", json!({ "bad": 1 }))],
            ChatStop::ToolUse,
        ),
        asks_with(
            &[ok.clone(), ("write", Value::Null)],
            ChatStop::InvalidToolInput,
        ),
        asks_with(std::slice::from_ref(&ok), ChatStop::MaxTokens),
        asks_with(std::slice::from_ref(&ok), ChatStop::Refusal),
        asks(&["write"; MAX_CALLS + 1]),
    ];
    for answer in bad {
        let written = Does::Ends(Duration::ZERO, done(true, "written"));
        let write = tool("write", ToolTraits::default(), written);
        let mut hidden = Arc::into_inner(reads("hidden")).unwrap();
        hidden.offered = false;
        let tools = [Arc::clone(&write), Arc::new(hidden)];
        let failed = once(&Script::of([answer.clone()]), &tools)
            .await
            .unwrap_err();
        assert_eq!(failed.cause, Cause::BadToolCall);
        assert_eq!(failed.usage.output_tokens, Some(10));
        assert_eq!(calls(&write), 0);

        let llm = Script::of([answer, asks(&["write"])]);
        let run = with_next(&llm, &tools).await.unwrap();
        assert_eq!(llm.routes(), ["a/one", "a/two"]);
        assert_eq!(llm.asked()[1].model.fallbacks, ["a/three"]);
        assert_eq!(run.usage.output_tokens, Some(20));
        assert_eq!(calls(&write), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn two_calls_with_one_id_run_nothing() {
    let written = Does::Ends(Duration::ZERO, done(true, "written"));
    let write = tool("write", ToolTraits::default(), written);
    let mut twice = asks(&["write", "write"]).unwrap();
    for part in &mut twice.parts {
        if let ContentPart::ToolCall(call) = part {
            call.id = "same".into();
        }
    }
    let failed = once(&Script::of([Ok(twice)]), std::slice::from_ref(&write))
        .await
        .unwrap_err();
    assert_eq!((failed.cause, calls(&write)), (Cause::BadToolCall, 0));
}

#[tokio::test(start_paused = true)]
async fn two_models_have_the_time_together() {
    let llm = Script::timed([(SECOND * 20, asks(&["nobody"])), (SECOND * 20, says("hi"))]);
    let failed = with_next(&llm, &[]).await.unwrap_err();
    assert_eq!(llm.asked()[1].options.timeout, Some(SECOND * 10));
    assert_eq!(failed.cause, Cause::OutOfTime);
    assert_eq!(failed.duration, SECOND * 30);
    // The second gave no answer, so it is the first one that answered last.
    assert_eq!(failed.route.as_deref(), Some("a/one"));
    assert_eq!(failed.served_model.as_deref(), Some("a/one-1"));
}

/// Somebody was called to the conversation, and that must be known though the run failed.
#[tokio::test(start_paused = true)]
async fn a_run_that_fails_says_which_tool_ended_the_turn() {
    let handed = Does::Ends(Duration::ZERO, done(true, "handed over"));
    let hand_over = tool("hand_over", ToolTraits::stopping(), handed);
    let hangs = Does::Ends(SECOND * 99, done(true, "written"));
    let hangs = tool("hangs", ToolTraits::default(), hangs);
    let llm = Script::of([asks(&["hand_over", "hangs"])]);
    let failed = once(&llm, &[hand_over, hangs]).await.unwrap_err();
    assert_eq!(failed.cause, Cause::OutOfTime);
    assert_eq!(failed.stops[0], "hand_over");
}

#[tokio::test(start_paused = true)]
async fn the_next_model_is_the_one_after_the_model_that_answered() {
    let from = |route: &str| {
        asks(&["nobody"]).map(|mut a| {
            a.route = route.into();
            a
        })
    };
    for (route, next) in [("a/two", "a/three"), ("b/other", "a/two")] {
        let llm = Script::of([from(route), says("hi")]);
        with_next(&llm, &[]).await.unwrap();
        assert_eq!(llm.routes(), ["a/one", next]);
    }
    let llm = Script::of([from("a/three")]);
    let failed = with_next(&llm, &[]).await.unwrap_err();
    assert_eq!(failed.route.as_deref(), Some("a/three"));

    let llm = Script::of([Err(ChatError::Provider(400)), from("a/two")]);
    let failed = with_next(&llm, &[]).await.unwrap_err();
    assert_eq!(llm.routes(), ["a/one", "a/two"]);
    assert_eq!(failed.cause, Cause::BadToolCall);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_done_twice_after_a_change() {
    let late_bad = || Script::of([asks(&["write"]), asks(&["nobody"])]);
    let with = |result| {
        let does = Does::Ends(Duration::ZERO, result);
        [tool("write", ToolTraits::stepping(), does)]
    };
    // It succeeded, so the bad answer after it stays without another model.
    let llm = late_bad();
    let failed = with_next(&llm, &with(done(true, "written")))
        .await
        .unwrap_err();
    assert_eq!(failed.cause, Cause::BadToolCall);
    assert_eq!(log(&failed.actions), [("write", true, "written")]);
    assert_eq!(llm.asked().len(), 2);

    // It could not do it, so another model may.
    let llm = Script::of([asks(&["write"]), asks(&["nobody"]), says("sorry")]);
    let run = with_next(&llm, &with(done(false, "closed"))).await.unwrap();
    assert_eq!(log(&run.actions), [("write", false, "closed")]);
    assert_eq!(run.usage.output_tokens, Some(30));

    // It did a part: the run ends at once.
    let part = Err(ToolFailure::PartialWrite {
        done: "lead made".into(),
        message: "no note".into(),
    });
    let llm = late_bad();
    let failed = with_next(&llm, &with(part)).await.unwrap_err();
    assert_eq!(failed.cause, Cause::PartialWrite);
    assert!(failed.wrote && !failed.may_try_another());
    let said = "lead made, then failed: no note";
    assert_eq!(log(&failed.actions), [("write", false, said)]);
    assert_eq!(llm.asked().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_time_ends_a_call_of_the_model() {
    let llm = Script::timed([(SECOND * 60, says("late"))]);
    let failed = with_next(&llm, &[]).await.unwrap_err();
    assert_eq!(failed.cause, Cause::OutOfTime);
    assert_eq!(failed.duration, SECOND * 30);
    assert_eq!(failed.usage.input_tokens, None);
    assert_eq!(llm.asked().len(), 1);

    // An offered tool can make it longer, never shorter.
    for (time, expected) in [(45, 45), (5, 30)] {
        let traits = ToolTraits::stepping().timeout(SECOND * time);
        let slow = tool("slow", traits, Does::Writes(SECOND));
        let llm = Script::timed([(SECOND * 60, says("late"))]);
        let failed = once(&llm, &[slow]).await.unwrap_err();
        assert_eq!(failed.duration, SECOND * expected);
    }
    let mut long = spec();
    long.timeout = Duration::MAX;
    let llm = Script::of([says("hi")]);
    run(&llm, &registry(&[]), "anna", long).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_call_has_only_the_time_that_is_left() {
    let find = Does::Ends(SECOND * 20, Ok(ToolOutcome::text("found")));
    let find = tool("find", ToolTraits::stepping(), find);
    let llm = Script::of([asks(&["find"]), says("hi")]);
    once(&llm, &[find]).await.unwrap();
    assert_eq!(llm.asked()[1].options.timeout, Some(SECOND * 10));
}

#[tokio::test(start_paused = true)]
async fn tools_under_way_at_the_deadline_may_end() {
    let at = |name, does| tool(name, ToolTraits::stepping(), does);
    let tools = [
        at("lands", Does::Ends(SECOND * 33, done(true, "written"))),
        at("hears", Does::Writes(SECOND * 33)),
        at("hangs", Does::Ends(SECOND * 99, done(true, "written"))),
    ];
    let llm = Script::of([asks(&["hangs", "hears", "lands"])]);
    let failed = with_next(&llm, &tools).await.unwrap_err();
    assert_eq!(failed.cause, Cause::OutOfTime);
    assert_eq!(failed.duration, SECOND * 30 + SETTLE);
    assert!(failed.wrote && !failed.may_try_another());
    let expected = [
        ("hangs", false, TOOL_UNFINISHED),
        ("hears", false, "stopped before the write"),
        ("lands", true, "written"),
    ];
    assert_eq!(log(&failed.actions), expected);

    // Nobody waits when all of them heard it.
    let hears = [at("hears", Does::Writes(SECOND * 33))];
    let llm = Script::of([asks(&["hears"])]);
    let failed = once(&llm, &hears).await.unwrap_err();
    assert_eq!((failed.duration, failed.wrote), (SECOND * 30, false));
}

#[tokio::test(start_paused = true)]
async fn no_tool_starts_after_the_deadline() {
    let write = tool("write", ToolTraits::default(), Does::Writes(SECOND));
    let llm = Script::timed([(SECOND * 30, asks(&["write"]))]);
    let failed = once(&llm, std::slice::from_ref(&write)).await.unwrap_err();
    assert_eq!(failed.cause, Cause::OutOfTime);
    assert_eq!(calls(&write), 0);
    assert_eq!(log(&failed.actions), [("write", false, TOOL_TIMED_OUT)]);
    assert!(!failed.wrote);
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_is_busy_is_asked_once_more() {
    for error in [
        ChatError::Busy,
        ChatError::Provider(429),
        ChatError::Provider(503),
    ] {
        let llm = Script::of([Err(error.clone()), says("hi")]);
        assert_eq!(once(&llm, &[]).await.unwrap().text, "hi");
        let llm = Script::of([Err(error.clone()), Err(error.clone())]);
        let failed = with_next(&llm, &[]).await.unwrap_err();
        assert_eq!(failed.cause, Cause::Chat(error));
    }
    // Not when the time is nearly over.
    let llm = Script::timed([(SECOND * 29, Err(ChatError::Busy))]);
    once(&llm, &[]).await.unwrap_err();
    assert_eq!(llm.asked().len(), 1);
}

/// An application that tries the turn once more in another way has one account of both.
#[tokio::test(start_paused = true)]
async fn a_next_try_keeps_what_the_first_one_did() {
    let refuses = |name| {
        let ends = Err(ToolFailure::Failed("not now".into()));
        tool(
            name,
            ToolTraits::stepping(),
            Does::Ends(Duration::ZERO, ends),
        )
    };
    let failed = || async {
        let llm = Script::of([asks(&["find"]), Err(ChatError::Provider(413))]);
        once(&llm, &[refuses("find")]).await.unwrap_err()
    };
    let llm = Script::of([asks(&["look"]), says("hi")]);
    let next = once(&llm, &[refuses("look")]).await;
    let run = failed().await.then(next).unwrap();
    assert_eq!(run.text, "hi");
    let tools: Vec<_> = run.actions.iter().map(|a| a.tool.as_str()).collect();
    assert_eq!(tools, ["find", "look"]);
    assert_eq!(run.usage.input_tokens, Some(300));

    let again = failed().await.then(Err(failed().await)).unwrap_err();
    assert_eq!((again.actions.len(), again.status()), (2, Some(413)));
    assert_eq!(again.usage.input_tokens, Some(200));
}

#[tokio::test(start_paused = true)]
async fn a_refusal_ends_the_run_and_keeps_what_was_done() {
    let refusal = Refusal {
        code: "budget".into(),
        message: "The budget of today is used up".into(),
        meta: json!({ "rule": 1 }),
    };
    let refused = || Err(ChatError::Refused(refusal.clone()));
    let llm = Script::of([asks(&["find"]), refused()]);
    let failed = with_next(&llm, &[reads("find")]).await.unwrap_err();
    assert_eq!(failed.refused(), Some(&refusal));
    assert_eq!(failed.usage.output_tokens, Some(10));
    assert_eq!(failed.status(), None);
    assert_eq!(llm.asked().len(), 2);

    let llm = Script::of([Err(ChatError::Provider(413))]);
    let failed = with_next(&llm, &[]).await.unwrap_err();
    assert_eq!((failed.status(), failed.refused()), (Some(413), None));
}

#[test]
fn a_registry_has_names_that_providers_take() {
    let make = |names: &[&'static str]| {
        let tools = names.iter().map(|n| reads(n) as Arc<dyn AgentTool<str>>);
        ToolRegistry::new(tools.collect())
    };
    let twice = make(&["a", "a"]).unwrap_err();
    assert_eq!(twice, RegistryError::DuplicateName("a"));
    for name in ["", "with space", "نام"] {
        let refused = make(&[name]).unwrap_err();
        assert_eq!(refused, RegistryError::InvalidName(name));
    }
    assert_eq!(
        format!("{:?}", make(&["a", "b-1"]).unwrap()),
        r#"["a", "b-1"]"#
    );
}

#[tokio::test(start_paused = true)]
async fn debug_has_no_words_of_the_conversation() {
    let secret = "s3cret";
    let part = || {
        Err(ToolFailure::PartialWrite {
            done: secret.into(),
            message: secret.into(),
        })
    };
    let write = tool("write", ToolTraits::default(), Does::Ends(SECOND, part()));
    let call = [("write", json!({ "note": secret }))];
    let llm = Script::of([asks_with(&call, ChatStop::ToolUse)]);
    let failed = once(&llm, &[write]).await.unwrap_err();
    assert!(failed.actions[0].message.contains(secret));
    let run = once(&Script::of([says(secret)]), &[]).await.unwrap();
    let outcome = done(true, secret);
    let mut spec = spec();
    spec.system = secret.into();
    let text = format!(
        "{failed:?} {failed} {run:?} {outcome:?} {spec:?} {:?}",
        part()
    );
    assert!(!text.contains(secret), "{text}");
}

/// A run is awaited inside jobs and handlers, which move between threads.
#[test]
fn a_run_can_move_between_threads() {
    fn moves<T: Send>(_: &T) {}
    let (llm, tools) = (Script::default(), registry(&[]));
    moves(&run_on(&llm, &tools, "anna", spec()));
}
