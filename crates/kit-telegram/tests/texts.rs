//! Editable texts: defaults, overrides, cache and the staff API.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::time::Duration;

use axum::{
    Router as AxumRouter,
    body::Body,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use kit_telegram::{LabelWidth, Lang, TextDef, TextKey, TextRegistry, Texts, TextsError};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn db() -> TestDb {
    let t = TestDb::new(&[&kit_telegram::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    t
}

async fn count(t: &TestDb, sql: &'static str) -> i64 {
    kit_db::sqlx::query_scalar(sql)
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

const DEFS: &[TextDef] = &[
    TextDef {
        key: TextKey("menu.buy"),
        fa: "🛒 خرید",
        ar: "🛒 شراء",
        en: "🛒 Buy",
        label: Some(LabelWidth::Half),
        plain_max: None,
        vars: &[],
    },
    TextDef {
        key: TextKey("wallet.balance"),
        fa: "موجودی: {amount}",
        ar: "الرصيد: {amount}",
        en: "Balance: {amount}",
        label: None,
        plain_max: None,
        vars: &["amount"],
    },
];

const ADMIN: u128 = 100;

fn api(texts: &Texts, perms: &[&str]) -> AxumRouter {
    kit_http::i18n::register(kit_telegram::MESSAGES);
    let principal = Principal {
        user_id: Some(Uuid::from_u128(ADMIN).to_string()),
        permissions: perms.iter().map(|s| (*s).to_owned()).collect(),
        ..Default::default()
    };
    let api = Api::<Texts>::new().module(kit_telegram::text_routes());
    api.validate().unwrap();
    api.router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .layer(middleware::from_fn(kit_http::i18n::localize))
        .with_state(texts.clone())
}

async fn call(
    app: &AxumRouter,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let b = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("accept-language", "en");
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn texts_default_override_and_reset() {
    let t = db().await;
    let texts = Texts::new(t.db().clone(), TextRegistry::new(DEFS));
    let key = TextKey("wallet.balance");
    assert_eq!(texts.get(key, Lang::En).await.unwrap(), "Balance: {amount}");

    texts
        .set(
            "wallet.balance",
            Lang::En,
            "You have {amount}",
            Some(Uuid::from_u128(1)),
        )
        .await
        .unwrap();
    assert_eq!(texts.get(key, Lang::En).await.unwrap(), "You have {amount}");
    assert_eq!(texts.get(key, Lang::Fa).await.unwrap(), "موجودی: {amount}");
    assert_eq!(
        texts
            .render(
                key,
                Lang::En,
                &[("amount", "<5>")],
                Some(kit_telegram::ParseMode::Html)
            )
            .await
            .unwrap(),
        "You have &lt;5&gt;"
    );
    // Upsert replaces.
    texts
        .set("wallet.balance", Lang::En, "Now {amount}", None)
        .await
        .unwrap();
    assert_eq!(texts.get(key, Lang::En).await.unwrap(), "Now {amount}");
    assert_eq!(count(&t, "SELECT count(*) FROM tg.texts").await, 1);

    assert!(texts.reset("wallet.balance", Lang::En).await.unwrap());
    assert!(!texts.reset("wallet.balance", Lang::En).await.unwrap());
    assert_eq!(texts.get(key, Lang::En).await.unwrap(), "Balance: {amount}");

    assert!(matches!(
        texts.get(TextKey("nope"), Lang::En).await,
        Err(TextsError::UnknownKey)
    ));
    assert!(matches!(
        texts.set("nope", Lang::En, "x", None).await,
        Err(TextsError::UnknownKey)
    ));
    t.cleanup().await;
}

#[tokio::test]
async fn texts_are_cached_for_the_ttl() {
    let t = db().await;
    let reg = TextRegistry::new(DEFS);
    let cached = Texts::with_ttl(t.db().clone(), reg.clone(), Duration::from_secs(3600));
    let fresh = Texts::with_ttl(t.db().clone(), reg, Duration::ZERO);
    let key = TextKey("menu.buy");
    assert_eq!(cached.get(key, Lang::En).await.unwrap(), "🛒 Buy");
    kit_db::sqlx::query("INSERT INTO tg.texts (key, lang, body) VALUES ('menu.buy', 'en', 'Shop')")
        .execute(t.db().pool())
        .await
        .unwrap();
    assert_eq!(cached.get(key, Lang::En).await.unwrap(), "🛒 Buy");
    assert_eq!(fresh.get(key, Lang::En).await.unwrap(), "Shop");
    // Saving through the store invalidates its own cache.
    cached
        .set("menu.buy", Lang::En, "Store", None)
        .await
        .unwrap();
    assert_eq!(cached.get(key, Lang::En).await.unwrap(), "Store");
    t.cleanup().await;
}

#[tokio::test]
async fn texts_validation_rejects_bad_placeholders_and_long_labels() {
    let t = db().await;
    let texts = Texts::new(t.db().clone(), TextRegistry::new(DEFS));
    assert!(matches!(
        texts
            .set("wallet.balance", Lang::En, "{who} has {amount}", None)
            .await,
        Err(TextsError::Invalid(_))
    ));
    assert!(matches!(
        texts
            .set("menu.buy", Lang::Fa, "یک برچسب بسیار بلند و طولانی", None)
            .await,
        Err(TextsError::Invalid(_))
    ));
    assert!(matches!(
        texts.set("menu.buy", Lang::Fa, " ", None).await,
        Err(TextsError::Invalid(_))
    ));
    assert_eq!(count(&t, "SELECT count(*) FROM tg.texts").await, 0);
    t.cleanup().await;
}

#[tokio::test]
async fn bot_texts_api() {
    let t = db().await;
    let texts = Texts::new(t.db().clone(), TextRegistry::new(DEFS));
    let admin = api(&texts, &["bot_texts.manage"]);

    // Permission is enforced.
    let nobody = api(&texts, &[]);
    assert_eq!(
        call(&nobody, "GET", "/api/v1/admin/bot-texts", None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let path = "/api/v1/admin/bot-texts/menu.buy/en";
    assert_eq!(
        call(&nobody, "DELETE", path, None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &nobody,
            "PUT",
            "/api/v1/admin/bot-texts/menu.buy/en",
            Some(json!({"body": "x"}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    let (s, j) = call(&admin, "GET", "/api/v1/admin/bot-texts", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j["count"], 2);
    assert_eq!(j["results"][0]["key"], "menu.buy");
    assert_eq!(j["results"][0]["label_width"], "half");
    assert_eq!(j["results"][1]["vars"], json!(["amount"]));
    assert_eq!(j["results"][0]["translations"][2]["lang"], "en");
    assert_eq!(j["results"][0]["translations"][2]["default"], "🛒 Buy");
    assert!(j["results"][0]["translations"][2]["override"].is_null());

    let (s, j) = call(
        &admin,
        "GET",
        "/api/v1/admin/bot-texts?prefix=wallet.",
        None,
    )
    .await;
    assert_eq!((s, j["count"].as_i64()), (StatusCode::OK, Some(1)));
    let (s, _) = call(&admin, "GET", "/api/v1/admin/bot-texts?page=3", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Update
    let (s, j) = call(
        &admin,
        "PUT",
        "/api/v1/admin/bot-texts/menu.buy/en",
        Some(json!({"body": "🛍 Shop"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{j}");
    let en = &j["translations"][2];
    assert_eq!(en["override"], "🛍 Shop");
    assert_eq!(en["updated_by"], Uuid::from_u128(ADMIN).to_string());
    assert_eq!(
        texts.get(TextKey("menu.buy"), Lang::En).await.unwrap(),
        "🛍 Shop"
    );

    // Validation: label too long, unknown placeholder, empty.
    let (s, j) = call(
        &admin,
        "PUT",
        "/api/v1/admin/bot-texts/menu.buy/fa",
        Some(json!({"body": "یک برچسب بسیار بلند و طولانی"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        j["error"]["fields"]["body"][0]
            .as_str()
            .unwrap()
            .contains("too long"),
        "{j}"
    );
    let (s, j) = call(
        &admin,
        "PUT",
        "/api/v1/admin/bot-texts/wallet.balance/en",
        Some(json!({"body": "{x}"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        j["error"]["fields"]["body"][0]
            .as_str()
            .unwrap()
            .contains("placeholder")
    );
    let (s, _) = call(
        &admin,
        "PUT",
        "/api/v1/admin/bot-texts/wallet.balance/en",
        Some(json!({"body": ""})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, j) = call(
        &admin,
        "PUT",
        "/api/v1/admin/bot-texts/wallet.balance/en",
        Some(json!({"body": "<b>{amount}"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        j["error"]["fields"]["body"][0]
            .as_str()
            .unwrap()
            .contains("Telegram HTML"),
        "{j}"
    );
    let (s, _) = call(
        &admin,
        "PUT",
        "/api/v1/admin/bot-texts/wallet.balance/en",
        Some(json!({"body": "<b>{amount}</b> &amp; more"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    t.cleanup().await;
}

#[tokio::test]
async fn bot_texts_api_reset_and_unknown_names() {
    let t = db().await;
    let texts = Texts::new(t.db().clone(), TextRegistry::new(DEFS));
    let admin = api(&texts, &["bot_texts.manage"]);
    for key in ["menu.buy", "wallet.balance"] {
        texts.set(key, Lang::En, "Set", None).await.unwrap();
    }

    // Unknown key / language.
    let put = |k: &str, l: &str| format!("/api/v1/admin/bot-texts/{k}/{l}");
    assert_eq!(
        call(
            &admin,
            "PUT",
            &put("nope", "en"),
            Some(json!({"body": "x"}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &admin,
            "PUT",
            &put("menu.buy", "de"),
            Some(json!({"body": "x"}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&admin, "DELETE", &put("nope", "en"), None).await.0,
        StatusCode::NOT_FOUND
    );

    // Reset
    assert_eq!(
        call(&admin, "DELETE", &put("menu.buy", "en"), None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&admin, "DELETE", &put("menu.buy", "en"), None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        texts.get(TextKey("menu.buy"), Lang::En).await.unwrap(),
        "🛒 Buy"
    );
    assert_eq!(
        call(&admin, "DELETE", &put("wallet.balance", "en"), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(count(&t, "SELECT count(*) FROM tg.texts").await, 0);
    t.cleanup().await;
}

/// Stale texts are reloaded by one lookup; the others do not queue up behind the database.
#[tokio::test]
async fn only_one_lookup_reloads_stale_texts() {
    let t = db().await;
    let ttl = Duration::from_millis(50);
    let texts = Texts::with_ttl(t.db().clone(), TextRegistry::new(DEFS), ttl);
    let key = TextKey("menu.buy");
    texts.get(key, Lang::En).await.unwrap();
    tokio::time::sleep(ttl * 2).await;
    let mut tx = t.db().pool().begin().await.unwrap();
    kit_db::sqlx::query("LOCK TABLE tg.texts IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let lookup = || {
        let texts = texts.clone();
        tokio::spawn(async move { texts.get(key, Lang::En).await.unwrap() })
    };
    let reloading = lookup();
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..3 {
        let other = tokio::time::timeout(Duration::from_secs(2), lookup()).await;
        assert_eq!(other.unwrap().unwrap(), "🛒 Buy");
    }
    assert!(!reloading.is_finished());
    tx.commit().await.unwrap();
    assert_eq!(reloading.await.unwrap(), "🛒 Buy");
    t.cleanup().await;
}

#[tokio::test]
async fn the_last_texts_are_served_while_the_database_fails() {
    let t = db().await;
    let texts = |ttl| Texts::with_ttl(t.db().clone(), TextRegistry::new(DEFS), ttl);
    let (used, unused) = (texts(Duration::ZERO), texts(Duration::ZERO));
    let key = TextKey("menu.buy");
    used.set("menu.buy", Lang::En, "Store", None).await.unwrap();
    assert_eq!(used.get(key, Lang::En).await.unwrap(), "Store");
    // An edit just before the failure does not throw the copy away.
    used.set("menu.buy", Lang::Fa, "x", None).await.unwrap();
    kit_db::sqlx::query("DROP TABLE tg.texts")
        .execute(t.db().pool())
        .await
        .unwrap();
    assert_eq!(used.get(key, Lang::En).await.unwrap(), "Store");
    // One that never read them has the defaults.
    assert_eq!(unused.get(key, Lang::En).await.unwrap(), "🛒 Buy");
    t.cleanup().await;
}

#[tokio::test]
async fn a_replaced_label_still_finds_its_button() {
    let t = db().await;
    let texts = Texts::new(t.db().clone(), TextRegistry::new(DEFS));
    let set = |body: &'static str| {
        let texts = texts.clone();
        async move { texts.set("menu.buy", Lang::En, body, None).await.unwrap() }
    };
    // Both see no override before theirs, and still one of them replaces the other's label.
    tokio::join!(set("One"), set("Two"));
    let now = texts.get(TextKey("menu.buy"), Lang::En).await.unwrap();
    let old = if now == "One" { "Two" } else { "One" };
    assert_eq!(
        texts.old_label(old).await.unwrap().as_deref(),
        Some("menu.buy")
    );
    assert_eq!(texts.old_label(&now).await.unwrap(), None);

    texts.reset("menu.buy", Lang::En).await.unwrap();
    assert_eq!(
        texts.old_label(&now).await.unwrap().as_deref(),
        Some("menu.buy")
    );

    // Other texts are not buttons.
    for body in ["A {amount}", "B {amount}"] {
        texts
            .set("wallet.balance", Lang::En, body, None)
            .await
            .unwrap();
    }
    assert_eq!(texts.old_label("A {amount}").await.unwrap(), None);
    t.cleanup().await;
}

/// Both write the row of the text and that of its old label, and must do so in the same order.
#[tokio::test]
async fn an_edit_and_a_reset_of_one_label_do_not_block_each_other() {
    let t = db().await;
    let texts = Texts::new(t.db().clone(), TextRegistry::new(DEFS));
    for _ in 0..40 {
        texts.set("menu.buy", Lang::En, "A", None).await.unwrap();
        let (set, reset) = tokio::join!(
            texts.set("menu.buy", Lang::En, "B", None),
            texts.reset("menu.buy", Lang::En)
        );
        set.unwrap();
        reset.unwrap();
    }
    t.cleanup().await;
}

#[test]
fn debug_output_of_an_error_shows_no_value() {
    let decode = kit_db::sqlx::Error::Decode("PRIVATE".into());
    let shown = format!("{:?}", TextsError::from(decode));
    assert!(!shown.contains("PRIVATE"), "{shown}");
}
