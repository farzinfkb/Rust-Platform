//! The Telegram webhook with the support channel on: routing of private text to
//! the support port, the sign-in payload untouched, groups and non-text ignored, answers by outcome.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

#[path = "support/source_roles.rs"]
mod source_roles;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    middleware,
};
use http_body_util::BodyExt;
use kit_api::Api;
use mod_auth::{AppMeta, Auth, AuthConfig, Branding, MemorySender, OtpPolicy};
use ports::{
    PgConnection, PortError,
    support::{SupportChannelPort, TelegramInbound, TelegramSupportOutcome},
};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Answers with the queued outcomes and remembers what it was asked (sizes only).
#[derive(Default)]
struct FakePort {
    outcomes: Mutex<Vec<TelegramSupportOutcome>>,
    seen: Mutex<Vec<(i64, i64, i64, String)>>,
}

#[async_trait]
impl SupportChannelPort for FakePort {
    async fn telegram_message(
        &self,
        _: &mut PgConnection,
        m: TelegramInbound,
    ) -> Result<TelegramSupportOutcome, PortError> {
        self.seen
            .lock()
            .unwrap()
            .push((m.update_id, m.chat_id, m.telegram_user_id, m.text));
        Ok(self.outcomes.lock().unwrap().remove(0))
    }
}

struct Env {
    _db: kit_db::testing::TestDb,
    app: Router,
    port: Arc<FakePort>,
}

async fn env(support: bool) -> Env {
    env_with(support, true).await
}

async fn env_with(support: bool, sign_in: bool) -> Env {
    let db = source_roles::test_db().await;
    let cfg = AuthConfig {
        server_key: [7u8; 32],
        production: false,
        secure_cookies: false,
        session_days: 30,
        otp: OtpPolicy::default(),
        otp_channels: vec!["email".into()],
        app: AppMeta {
            name: "Test".into(),
            version: "0".into(),
        },
        branding: Branding {
            name: "Test".into(),
            logo: None,
        },
        locales: vec!["fa".into()],
        features: BTreeMap::new(),
        known_permissions: vec![],
        client_ip_header: "x-real-ip".into(),
        telegram: Some(mod_auth::TelegramConfig {
            bot_username: "test_bot".into(),
            webhook_secret: "hook-secret".into(),
        }),
    };
    kit_jobs::migrate(db.db().pool()).await.unwrap();
    let port = Arc::new(FakePort::default());
    let mut auth = Auth::new(db.db().clone(), cfg, Arc::new(MemorySender::default())).unwrap();
    if !sign_in {
        auth = auth.without_telegram_sign_in();
    }
    if support {
        auth = auth.with_support(
            port.clone(),
            Some("https://shop.example/panel/login".into()),
        );
    }
    kit_http::i18n::register(mod_auth::MESSAGES);
    let app = Api::<Auth>::new()
        .module(mod_auth::routes())
        .router()
        .layer(middleware::from_fn(mod_auth::csrf_layer))
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            mod_auth::session_layer,
        ))
        .with_state(auth);
    Env { _db: db, app, port }
}

impl Env {
    fn queue(&self, o: TelegramSupportOutcome) {
        self.port.outcomes.lock().unwrap().push(o);
    }

    fn calls(&self) -> usize {
        self.port.seen.lock().unwrap().len()
    }

    async fn post(&self, secret: &str, update: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/webhooks/telegram")
            .header("x-telegram-bot-api-secret-token", secret)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(update.to_string()))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let st = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

fn private(update_id: i64, text: Option<&str>, lang: &str) -> Value {
    let mut m = json!({"message_id": 1, "chat": {"id": 55, "type": "private"},
        "from": {"id": 55, "is_bot": false, "first_name": "Sara", "language_code": lang}});
    match text {
        Some(t) => m["text"] = json!(t),
        None => m["photo"] = json!([{"file_id": "x"}]),
    }
    json!({"update_id": update_id, "message": m})
}

fn text_of(v: &Value) -> String {
    assert_eq!(v["method"], "sendMessage", "{v}");
    assert_eq!(v["chat_id"], 55);
    v["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn private_text_goes_to_support_and_the_answer_is_only_the_number() {
    let e = env(true).await;
    e.queue(TelegramSupportOutcome::Opened {
        number: "T-100001".into(),
        verified: false,
    });
    let (st, v) = e
        .post("hook-secret", private(9, Some("secret question 123"), "en"))
        .await;
    assert_eq!(st, StatusCode::OK);
    let t = text_of(&v);
    assert!(
        t.contains("T-100001") && t.contains("https://shop.example/panel/login"),
        "{t}"
    );
    assert!(
        !t.contains("secret question"),
        "the bot never repeats the text"
    );
    assert_eq!(
        e.port.seen.lock().unwrap()[0],
        (9, 55, 55, "secret question 123".to_owned())
    );

    // Linked: no sign-in link. Appended: just the number. Language by Telegram's code.
    e.queue(TelegramSupportOutcome::Opened {
        number: "T-100002".into(),
        verified: true,
    });
    let (_, v) = e.post("hook-secret", private(10, Some("x"), "fa")).await;
    let t = text_of(&v);
    assert!(
        t.contains("T-100002") && t.contains("تیکت") && !t.contains("panel/login"),
        "{t}"
    );
    e.queue(TelegramSupportOutcome::Appended {
        number: "T-100002".into(),
        verified: true,
    });
    let (_, v) = e.post("hook-secret", private(11, Some("y"), "ar")).await;
    assert!(text_of(&v).contains("التذكرة"), "{v}");
}

#[tokio::test]
async fn outcomes_without_a_ticket() {
    let e = env(true).await;
    e.queue(TelegramSupportOutcome::Duplicate);
    let (st, v) = e.post("hook-secret", private(1, Some("a"), "en")).await;
    assert_eq!(
        (st, v),
        (StatusCode::OK, Value::Null),
        "a replay is acknowledged silently"
    );
    e.queue(TelegramSupportOutcome::RateLimited);
    let (_, v) = e.post("hook-secret", private(2, Some("a"), "en")).await;
    assert!(text_of(&v).contains("many messages"));
    e.queue(TelegramSupportOutcome::TooLong);
    let (_, v) = e.post("hook-secret", private(3, Some("a"), "en")).await;
    assert!(text_of(&v).contains("too long"));
}

#[tokio::test]
async fn sign_in_payload_groups_bots_and_files_do_not_reach_support() {
    let e = env(true).await;
    // /start <token> stays the sign-in (an unknown token is the old "expired" answer).
    let (st, v) = e
        .post("hook-secret", private(1, Some("/start sometoken"), "fa"))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(text_of(&v).contains("منقضی"));
    // /start alone and /help: the intro, no ticket.
    for (i, t) in ["/start", "/help"].into_iter().enumerate() {
        let (_, v) = e
            .post("hook-secret", private(2 + i as i64, Some(t), "en"))
            .await;
        assert!(text_of(&v).contains("support ticket"));
    }
    // Groups, supergroups, channel posts, bots and edits are ignored.
    for chat in ["group", "supergroup", "channel"] {
        let mut u = private(5, Some("hello"), "en");
        u["message"]["chat"]["type"] = json!(chat);
        let (st, v) = e.post("hook-secret", u).await;
        assert_eq!((st, v), (StatusCode::OK, Value::Null), "{chat}");
    }
    let mut u = private(6, Some("hello"), "en");
    u["message"]["from"]["is_bot"] = json!(true);
    assert_eq!(e.post("hook-secret", u).await.1, Value::Null);
    let u = json!({"update_id": 7, "channel_post": {"chat": {"id": -1, "type": "channel"}, "text": "x"}});
    assert_eq!(e.post("hook-secret", u).await.1, Value::Null);
    let mut u = private(8, Some("edited"), "en");
    u["edited_message"] = u["message"].take();
    assert_eq!(e.post("hook-secret", u).await.1, Value::Null);
    // A photo gets the text-only answer.
    let (_, v) = e.post("hook-secret", private(9, None, "en")).await;
    assert!(text_of(&v).contains("Only text"));
    assert_eq!(e.calls(), 0);
}

#[tokio::test]
async fn the_secret_token_is_still_checked() {
    let e = env(true).await;
    let (st, _) = e.post("wrong", private(1, Some("hi"), "en")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(e.calls(), 0);
}

#[tokio::test]
async fn without_support_the_bot_only_signs_in() {
    let e = env(false).await;
    let (_, v) = e
        .post("hook-secret", private(1, Some("I need help"), "en"))
        .await;
    assert!(text_of(&v).contains("Sign in with Telegram"));
    let (_, v) = e.post("hook-secret", private(3, Some("سلام"), "fa")).await;
    assert!(text_of(&v).contains("ورود"));
    // A file is ignored as before.
    let (st, v) = e.post("hook-secret", private(2, None, "en")).await;
    assert_eq!((st, v), (StatusCode::OK, Value::Null));
    assert_eq!(e.calls(), 0);
}

#[tokio::test]
async fn a_bot_without_sign_in_never_talks_about_it() {
    let e = env_with(true, false).await;
    let link = private(1, Some("/start spring-sale"), "en");
    let (_, plain) = e
        .post("hook-secret", private(2, Some("/start"), "en"))
        .await;
    let (_, v) = e.post("hook-secret", link.clone()).await;
    assert_eq!(text_of(&v), text_of(&plain), "the support introduction");
    assert_eq!(e.calls(), 0);

    let e = env_with(false, false).await;
    for update in [link, private(3, Some("hello"), "en")] {
        let (st, v) = e.post("hook-secret", update).await;
        assert_eq!((st, v), (StatusCode::OK, Value::Null));
    }
}
