//! The way of a call through routes, keys and fallbacks, with fake providers.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kit_egress::Secret;
use kit_llm::{
    KeyCheck, KeyContext, KeyError, KeyResolver, ListError, LlmRouter, LlmRouterBuilder,
    MAX_LISTED_MODELS, StaticKeys, TextOnly, core::ProviderId,
};
use kit_tenant::ScopeId;
use ports::{
    llm::{LlmError, LlmMessage, LlmPort, LlmRequest, LlmStopReason},
    llm_chat::{
        CallMeta, ChatError, ChatMessage, ChatRequest, ContactData, LlmChatPort, ModelSelector,
    },
};
use serde_json::{Value, json};
use support::{Fake, Reply, Seen, egress, fake};

const OPENAI: &str = "direct/openai/gpt";
const GROQ: &str = "direct/groq/llama";

fn keys() -> StaticKeys {
    ProviderId::ALL.iter().fold(StaticKeys::new(), |k, &p| {
        k.with(p, Secret::new(format!("key-of-{p}")))
    })
}

fn router_with(fake: &Fake, keys: impl KeyResolver + 'static) -> LlmRouterBuilder {
    let builder = LlmRouter::builder(egress(), Arc::new(keys));
    ProviderId::ALL.iter().fold(builder, |b, &p| {
        b.base_url(p, format!("{}/{p}/", fake.base))
    })
}

fn router(fake: &Fake) -> LlmRouterBuilder {
    router_with(fake, keys())
}

fn ask(route: &str, fallbacks: &[&str]) -> ChatRequest {
    let user = vec![ChatMessage::user("mail a@example.com")];
    let mut request = ChatRequest::new(route, CallMeta::app("test"), user, 100);
    request.model.fallbacks = fallbacks.iter().map(|f| (*f).to_owned()).collect();
    request
}

fn completion(model: &str) -> Value {
    json!({"model": model, "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]})
}

/// Fails for the providers named, and the others answer.
fn failing(status: u16, providers: &'static [&'static str]) -> impl Fn(&Seen) -> Reply {
    move |seen| {
        let fails = providers
            .iter()
            .any(|p| seen.line.starts_with(&format!("POST /{p}/")));
        if fails {
            Reply::Json(status, json!({"error": "no"}))
        } else {
            Reply::Json(200, completion("served"))
        }
    }
}

#[tokio::test]
async fn each_provider_gets_its_own_key_at_its_own_address() {
    let fake = fake(|_| Reply::Json(404, json!({}))).await;
    let router = router(&fake).build();
    for &provider in ProviderId::ALL {
        let route = match provider {
            ProviderId::OpenRouter => "maker/model".to_owned(),
            _ => format!("direct/{provider}/model"),
        };
        let answer = router.chat(ask(&route, &[])).await;
        assert_eq!(answer.unwrap_err(), ChatError::Provider(404), "{provider}");
        let seen = fake.seen().pop().unwrap();
        let (path, header) = match provider {
            ProviderId::Anthropic => ("/messages", "x-api-key: "),
            ProviderId::Google => ("/models/model:generateContent", "x-goog-api-key: "),
            ProviderId::Cohere => ("/v2/chat", "authorization: bearer "),
            _ => ("/chat/completions", "authorization: bearer "),
        };
        assert_eq!(seen.line, format!("POST /{provider}{path}"));
        assert!(
            seen.head.contains(&format!("{header}key-of-{provider}")),
            "{}",
            seen.head
        );
        assert_eq!(seen.head.matches("key-of-").count(), 1);
    }
}

#[tokio::test]
async fn fallbacks_at_the_gateway_travel_in_one_request() {
    let fake = fake(|_| Reply::Json(200, completion("b/two-20260101"))).await;
    let router = router(&fake).build();
    let answer = router
        .chat(ask("a/one", &["b/two", "a/one", OPENAI, "c/three"]))
        .await
        .unwrap();
    assert_eq!(answer.route, "b/two");
    assert_eq!(answer.served_model.as_deref(), Some("b/two-20260101"));
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body["model"], "a/one");
    assert_eq!(seen[0].body["models"], json!(["a/one", "b/two", "c/three"]));
    // Withheld unless asked for.
    let content = seen[0].body["messages"][0]["content"].as_str().unwrap();
    assert!(!content.contains("example.com"));
}

#[tokio::test]
async fn the_next_provider_is_asked_only_when_allowed_and_when_it_may_help() {
    for (status, allowed, asked) in [
        (503, true, 2),
        (429, true, 2),
        (503, false, 1),
        (400, true, 1),
        (401, true, 1),
    ] {
        let fake = fake(failing(status, &["openai"])).await;
        let router = router(&fake).client_fallbacks(allowed).build();
        let answer = router.chat(ask(OPENAI, &[GROQ])).await;
        assert_eq!(fake.seen().len(), asked, "{status} {allowed}");
        if asked == 2 {
            assert_eq!(answer.unwrap().route, GROQ);
        } else {
            assert_eq!(answer.unwrap_err(), ChatError::Provider(status));
        }
    }
}

#[tokio::test]
async fn a_lost_answer_is_not_a_provider_that_was_never_reached() {
    for lost in [|| Reply::Half, || Reply::Close] {
        let fake = fake(move |seen| match seen.line.starts_with("POST /openai/") {
            true => lost(),
            false => Reply::Json(200, completion("served")),
        })
        .await;
        let answer = router(&fake).build().chat(ask(OPENAI, &[])).await;
        assert_eq!(answer.unwrap_err(), ChatError::BadResponse);
        let patient = router(&fake).client_fallbacks(true).build();
        let answer = patient.chat(ask(OPENAI, &[GROQ])).await;
        assert_eq!(answer.unwrap().route, GROQ);
    }
    let nobody = LlmRouter::builder(egress(), Arc::new(keys()));
    let nobody = nobody
        .base_url(ProviderId::OpenAi, "http://127.0.0.1:1")
        .build();
    let answer = nobody.chat(ask(OPENAI, &[])).await;
    assert_eq!(answer.unwrap_err(), ChatError::Transport);
}

#[tokio::test]
async fn a_fallback_without_a_key_does_not_hide_the_failure() {
    let fake = fake(failing(503, &["openai"])).await;
    let keys = StaticKeys::new().with(ProviderId::OpenAi, Secret::new("k"));
    let router = router_with(&fake, keys).client_fallbacks(true).build();
    let answer = router.chat(ask(OPENAI, &[GROQ])).await;
    assert_eq!(answer.unwrap_err(), ChatError::Provider(503));
    let answer = router.chat(ask(GROQ, &[OPENAI])).await;
    assert_eq!(answer.unwrap_err(), ChatError::KeyMissing("groq".into()));
    assert_eq!(fake.seen().len(), 1, "the first model has to have a key");
}

/// Keeps what it was asked and has no key.
type Question = (Option<ScopeId>, ProviderId, String);

#[derive(Clone, Default)]
struct Asked(Arc<Mutex<Vec<Question>>>);

#[async_trait::async_trait]
impl KeyResolver for Asked {
    async fn resolve(&self, call: &KeyContext<'_>) -> Result<Secret, KeyError> {
        let call = (call.scope, call.provider, call.task.to_owned());
        self.0.lock().unwrap().push(call);
        Err(KeyError::Unavailable)
    }
}

#[tokio::test]
async fn the_key_is_found_for_the_tenant_and_the_task() {
    let fake = fake(|_| Reply::Hang).await;
    let asked = Asked::default();
    let router = router_with(&fake, asked.clone()).build();
    let scope = ScopeId::from_uuid("0199c9a0-0000-7000-8000-000000000001".parse().unwrap());
    let mut request = ask(OPENAI, &[]);
    request.meta = CallMeta::of(scope, "reply");
    let answer = router.chat(request).await;
    assert_eq!(answer.unwrap_err(), ChatError::KeysUnavailable);
    let asked = asked.0.lock().unwrap().clone();
    assert_eq!(asked, [(Some(scope), ProviderId::OpenAi, "reply".into())]);
    assert!(fake.seen().is_empty());
}

/// Never answers.
struct Stuck;

#[async_trait::async_trait]
impl KeyResolver for Stuck {
    async fn resolve(&self, _call: &KeyContext<'_>) -> Result<Secret, KeyError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn finding_the_key_has_a_limit_of_time() {
    let fake = fake(|_| Reply::Hang).await;
    let router = router_with(&fake, Stuck).max_concurrent(1).build();
    let mut request = ask(OPENAI, &[]);
    request.options.timeout = Some(Duration::from_millis(50));
    for _ in 0..2 {
        let answer = router.chat(request.clone()).await;
        assert_eq!(answer.unwrap_err(), ChatError::KeysUnavailable);
    }
    assert!(fake.seen().is_empty());
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let fake = fake(|_| Reply::Json(307, json!({}))).await;
    let answer = router(&fake).build().chat(ask(OPENAI, &[])).await;
    assert_eq!(answer.unwrap_err(), ChatError::Provider(307));
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn what_cannot_be_sent_is_refused_at_once() {
    let fake = fake(|_| Reply::Json(200, completion("m"))).await;
    let none = router_with(&fake, StaticKeys::new()).build();
    assert!(!none.is_configured());
    let answer = none.chat(ask(OPENAI, &[])).await;
    assert_eq!(answer.unwrap_err(), ChatError::NotConfigured);

    let closed = router(&fake).build();
    for route in ["", "model", "direct/nobody/m"] {
        let answer = closed.chat(ask(route, &[])).await;
        let want = ChatError::InvalidRequest("model route");
        assert_eq!(answer.unwrap_err(), want, "{route}");
    }
    let mut open = ask(OPENAI, &[]);
    open.options.contact_data = ContactData::Allowed;
    let answer = closed.chat(open.clone()).await;
    let want = ChatError::InvalidRequest("contact data not permitted");
    assert_eq!(answer.unwrap_err(), want);
    assert!(fake.seen().is_empty());

    let router = router(&fake).allow_contact_data(true).build();
    router.chat(open).await.unwrap();
    let content = fake.seen()[0].body["messages"][0]["content"].clone();
    assert_eq!(content, "mail a@example.com");
}

#[tokio::test]
async fn calls_have_a_limit_of_time_and_number() {
    let fake = fake(|_| Reply::Hang).await;
    let router = Arc::new(router(&fake).max_concurrent(1).build());
    let mut request = ask(OPENAI, &[]);
    request.options.timeout = Some(Duration::from_millis(700));
    let first = tokio::spawn({
        let (router, request) = (router.clone(), request.clone());
        async move { router.chat(request).await }
    });
    while fake.seen().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let second = router.chat(request.clone()).await;
    assert_eq!(second.unwrap_err(), ChatError::Busy);
    let first = first.await.unwrap();
    assert_eq!(first.unwrap_err(), ChatError::Timeout);
    // The place is free again.
    assert_eq!(router.chat(request).await.unwrap_err(), ChatError::Timeout);
}

#[tokio::test]
async fn an_answer_has_a_limit_and_must_be_readable() {
    let fake = fake(|seen| {
        let long = "x".repeat(2 << 20);
        let body = match seen.body["model"].as_str() {
            Some("long") => completion(&long),
            _ => json!("odd"),
        };
        Reply::Json(200, body)
    })
    .await;
    let router = router(&fake).build();
    for model in ["long", "odd"] {
        let answer = router
            .chat(ask(&format!("direct/openai/{model}"), &[]))
            .await;
        assert_eq!(answer.unwrap_err(), ChatError::BadResponse, "{model}");
    }
}

#[tokio::test]
async fn the_simple_port_gets_text() {
    let fake = fake(|seen| {
        let mut body = completion("m");
        if let Some(tool) = seen.body.pointer("/tools/0/function/name") {
            let call = json!({"id": "1", "function": {"name": tool, "arguments": "{\"ok\":true}"}});
            body["choices"][0]["message"] = json!({"content": null, "tool_calls": [call]});
        }
        Reply::Json(200, body)
    })
    .await;
    let selector = |route: &str| ModelSelector {
        route: route.into(),
        fallbacks: Vec::new(),
    };
    let chat = Arc::new(router(&fake).build());
    let simple = TextOnly::new(chat.clone(), selector(GROQ), CallMeta::app("test"));
    assert!(simple.is_configured());
    let ask = || LlmRequest::new("s", vec![LlmMessage::user("hi")], 10);
    let answer = simple.complete(ask()).await.unwrap();
    assert_eq!(answer.text, "hi");
    assert_eq!(answer.stop_reason, LlmStopReason::EndTurn);
    let mut structured = ask();
    structured.response_format = Some(json!({"type": "object"}));
    let answer = simple.complete(structured).await.unwrap();
    assert_eq!(answer.text, "{\"ok\":true}");
    assert_eq!(answer.stop_reason, LlmStopReason::EndTurn);
    let simple = TextOnly::new(chat, selector("bad"), CallMeta::app("test"));
    let refused = simple.complete(ask()).await.unwrap_err();
    assert_eq!(refused, LlmError::InvalidRequest("model route"));
}

#[tokio::test]
async fn keys_are_checked() {
    let fake = fake(|seen| {
        let bad = seen.head.contains("bad-key");
        let path = seen.line.strip_prefix("GET /").unwrap();
        let (provider, path) = path.split_once('/').unwrap();
        match (provider, bad) {
            _ if seen.head.contains("down") => Reply::Json(500, json!({})),
            _ if seen.head.contains("limited") => Reply::Json(403, json!({})),
            ("google" | "xai", true) => Reply::Json(400, json!({})),
            (_, true) => Reply::Json(401, json!({})),
            ("openrouter", _) if path == "key" => {
                Reply::Json(200, json!({"data": {"limit": 10.5, "usage": 0.000001}}))
            }
            _ => Reply::Json(200, json!({"data": []})),
        }
    })
    .await;
    let router = router(&fake).build();
    for &provider in ProviderId::ALL.iter().filter(|p| **p != ProviderId::Cohere) {
        let money = (provider == ProviderId::OpenRouter).then_some((10_500_000, 1));
        let good = router.check_key(provider, &Secret::new("good")).await;
        let want = KeyCheck::Ok {
            limit_micro_usd: money.map(|m| m.0),
            usage_micro_usd: money.map(|m| m.1),
        };
        assert_eq!(good, want, "{provider}");
        for (key, want) in [
            ("bad-key", KeyCheck::Invalid),
            ("no\nheader", KeyCheck::Invalid),
            ("down", KeyCheck::Unreachable),
            ("limited", KeyCheck::NotPermitted),
        ] {
            let check = router.check_key(provider, &Secret::new(key)).await;
            assert_eq!(check, want, "{provider} {key}");
        }
    }
}

#[tokio::test]
async fn cohere_says_whether_a_key_is_valid() {
    let fake = fake(|seen| {
        assert_eq!(seen.line, "POST /cohere/v1/check-api-key");
        let valid = seen.head.contains("bearer good");
        Reply::Json(200, json!({"valid": valid}))
    })
    .await;
    let router = router(&fake).build();
    let check = |key: &'static str| {
        let router = &router;
        async move {
            router
                .check_key(ProviderId::Cohere, &Secret::new(key))
                .await
        }
    };
    assert!(matches!(check("good").await, KeyCheck::Ok { .. }));
    assert_eq!(check("bad").await, KeyCheck::Invalid);
}

#[tokio::test]
async fn models_are_listed_by_name() {
    let fake = fake(|seen| {
        let body = match seen.line.as_str() {
            "GET /google/models?pageSize=1000" => json!({"models": [
                {"name": "models/g-2", "displayName": "beta", "supportedGenerationMethods": ["generateContent"]},
                {"name": "models/g-1", "displayName": "Alpha", "supportedGenerationMethods": ["generateContent"]},
                {"name": "models/embed", "supportedGenerationMethods": ["embedContent"]},
            ]}),
            "GET /togetherai/models" => json!([
                {"id": "a/chat", "type": "chat"}, {"id": "a/plain"}, {"id": "a/image", "type": "image"},
            ]),
            "GET /openai/models" => {
                let rows = (0..600).map(|n| json!({"id": format!("m{n:03}")}));
                json!({"data": rows.chain([json!({"id": "m000"}), json!({"id": "bad id"})]).collect::<Vec<_>>()})
            }
            "GET /openrouter/models" => json!({"data": [{"id": "a/b", "name": "A: B"}]}),
            "GET /groq/models" => json!({"data": null}),
            "GET /xai/models" => return Reply::Json(403, json!({})),
            _ => return Reply::Json(401, json!({})),
        };
        Reply::Json(200, body)
    })
    .await;
    let router = router(&fake).build();
    let key = Secret::new("k");
    let list = |provider| {
        let (router, key) = (&router, &key);
        async move {
            let list = router.list_models(provider, key).await?;
            Ok::<_, ListError>(
                list.into_iter()
                    .map(|m| (m.route, m.name))
                    .collect::<Vec<_>>(),
            )
        }
    };
    let pair = |route: &str, name: &str| (route.to_owned(), name.to_owned());
    assert_eq!(
        list(ProviderId::Google).await.unwrap(),
        [
            pair("direct/google/g-1", "Alpha"),
            pair("direct/google/g-2", "beta")
        ]
    );
    let together = list(ProviderId::TogetherAi).await.unwrap();
    assert_eq!(together.len(), 2);
    assert_eq!(together[0].1, "a/chat");
    let openai = list(ProviderId::OpenAi).await.unwrap();
    assert_eq!(openai.len(), MAX_LISTED_MODELS);
    assert_eq!(openai[1], pair("direct/openai/m001", "m001"));
    let gateway = list(ProviderId::OpenRouter).await.unwrap();
    assert_eq!(gateway, [pair("a/b", "A: B")]);
    let groq = list(ProviderId::Groq).await;
    assert_eq!(groq.unwrap_err(), ListError::Unreachable);
    let xai = list(ProviderId::Xai).await;
    assert_eq!(xai.unwrap_err(), ListError::NotPermitted);
    let mistral = list(ProviderId::Mistral).await;
    assert_eq!(mistral.unwrap_err(), ListError::InvalidKey);
}
