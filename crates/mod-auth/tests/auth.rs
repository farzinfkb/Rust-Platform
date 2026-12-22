#[path = "support/source_roles.rs"]
mod source_roles;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, Response, StatusCode, header},
    middleware,
};
use http_body_util::BodyExt;
use kit_api::Api;
use mod_auth::{AppMeta, Auth, AuthConfig, Branding, Identifier, MemorySender, OtpPolicy};
use ports::{PgConnection, PortError, kyc::KycPort};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Env {
    _db: kit_db::testing::TestDb,
    auth: Auth,
    app: Router,
    sender: Arc<MemorySender>,
}

async fn env() -> Env {
    env_with_channels(&["email", "sms"]).await
}

/// KYC stand-in the test can change: one level for everybody, or broken.
#[derive(Default)]
struct FakeKyc {
    level: std::sync::atomic::AtomicU8,
    broken: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl KycPort for FakeKyc {
    async fn level(&self, _conn: &mut PgConnection, _user: kit_db::Uuid) -> Result<u8, PortError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.broken.load(SeqCst) {
            return Err(PortError("broken".into()));
        }
        Ok(self.level.load(SeqCst))
    }
}

async fn env_with_channels(channels: &[&str]) -> Env {
    env_full(channels, None).await
}

async fn env_full(channels: &[&str], kyc: Option<Arc<FakeKyc>>) -> Env {
    env_build(channels, kyc, None).await
}

/// Media stand-in: a table of uploads (id, owner, purpose, status, public).
#[derive(Default)]
struct FakeMedia {
    rows: std::sync::Mutex<Vec<(kit_db::Uuid, kit_db::Uuid, String, String)>>,
    /// Ids `retire_owned` really retired.
    retired: std::sync::Mutex<Vec<kit_db::Uuid>>,
}

impl FakeMedia {
    fn add(&self, owner: kit_db::Uuid, purpose: &str, status: &str) -> kit_db::Uuid {
        let id = kit_db::new_id();
        self.rows
            .lock()
            .expect("rows")
            .push((id, owner, purpose.into(), status.into()));
        id
    }
    fn set_status(&self, id: kit_db::Uuid, status: &str) {
        for r in self.rows.lock().expect("rows").iter_mut() {
            if r.0 == id {
                r.3 = status.into();
            }
        }
    }
}

#[async_trait]
impl ports::media::MediaLookupPort for FakeMedia {
    async fn attachable(
        &self,
        _conn: &mut PgConnection,
        owner: kit_db::Uuid,
        purpose: &str,
        ids: &[kit_db::Uuid],
    ) -> Result<Vec<kit_db::Uuid>, PortError> {
        let rows = self.rows.lock().expect("rows");
        Ok(ids
            .iter()
            .copied()
            .filter(|i| {
                rows.iter()
                    .any(|r| r.0 == *i && r.1 == owner && r.2 == purpose && r.3 == "ready")
            })
            .collect())
    }

    async fn ready_of_purpose(
        &self,
        _conn: &mut PgConnection,
        _purpose: &str,
        _id: kit_db::Uuid,
    ) -> Result<bool, PortError> {
        Ok(false)
    }

    async fn retire_owned(
        &self,
        _conn: &mut PgConnection,
        owner: kit_db::Uuid,
        purpose: &str,
        id: kit_db::Uuid,
    ) -> Result<bool, PortError> {
        let mut rows = self.rows.lock().expect("rows");
        for r in rows.iter_mut() {
            if r.0 == id && r.1 == owner && r.2 == purpose && r.3 != "deleted" {
                r.3 = "deleted".into();
                self.retired.lock().expect("retired").push(id);
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn public_urls(
        &self,
        _conn: &mut PgConnection,
        ids: &[kit_db::Uuid],
    ) -> Result<std::collections::HashMap<kit_db::Uuid, String>, PortError> {
        let rows = self.rows.lock().expect("rows");
        Ok(ids
            .iter()
            .filter(|i| rows.iter().any(|r| r.0 == **i && r.3 == "ready"))
            .map(|i| (*i, format!("https://cdn.test/{i}.png")))
            .collect())
    }
}

async fn env_build(
    channels: &[&str],
    kyc: Option<Arc<FakeKyc>>,
    media: Option<Arc<FakeMedia>>,
) -> Env {
    let db = source_roles::test_db().await;
    let sender = Arc::new(MemorySender::default());
    let cfg = AuthConfig {
        server_key: [7u8; 32],
        production: false,
        secure_cookies: false,
        session_days: 30,
        otp: OtpPolicy::default(),
        otp_channels: channels.iter().map(|c| (*c).to_owned()).collect(),
        app: AppMeta {
            name: "Test".into(),
            version: "0".into(),
        },
        branding: Branding {
            name: "Test Brand".into(),
            logo: None,
        },
        locales: vec!["fa".into(), "en".into()],
        features: BTreeMap::from([("guest_cart".into(), true)]),
        known_permissions: vec!["admin.access".into(), "orders.view".into()],
        client_ip_header: "x-real-ip".into(),
        telegram: Some(mod_auth::TelegramConfig {
            bot_username: "test_bot".into(),
            webhook_secret: "hook-secret".into(),
        }),
    };
    kit_jobs::migrate(db.db().pool()).await.expect("kit_jobs");
    let mut auth = Auth::new(db.db().clone(), cfg, sender.clone()).expect("auth");
    if let Some(k) = kyc {
        auth = auth.with_kyc(k);
    }
    if let Some(m) = media {
        auth = auth.with_media(m);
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
        .with_state(auth.clone());
    Env {
        _db: db,
        auth,
        app,
        sender,
    }
}

/// Minimal cookie jar + CSRF client.
#[derive(Default)]
struct Client {
    cookies: BTreeMap<String, String>,
    /// Client address sent in the proxy header; `10.0.0.1` when unset.
    ip: Option<String>,
}

impl Client {
    fn absorb(&mut self, resp: &Response<Body>) {
        for v in resp.headers().get_all(header::SET_COOKIE) {
            let s = v.to_str().expect("ascii");
            let (kv, _) = s.split_once(';').unwrap_or((s, ""));
            let (k, v) = kv.split_once('=').expect("k=v");
            if v.is_empty() {
                self.cookies.remove(k);
            } else {
                self.cookies.insert(k.into(), v.into());
            }
        }
    }

    async fn call(
        &mut self,
        app: &Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, Response<()>) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("x-real-ip", self.ip.as_deref().unwrap_or("10.0.0.1"));
        if !self.cookies.is_empty() {
            let c: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            b = b.header(header::COOKIE, c.join("; "));
        }
        if let Some(t) = self.cookies.get("csrftoken") {
            b = b.header("x-csrftoken", t);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .expect("request");
        let resp = app.clone().oneshot(req).await.expect("response");
        self.absorb(&resp);
        let (parts, body) = resp.into_parts();
        let bytes = body.collect().await.expect("body").to_bytes();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json")
        };
        (parts.status, v, Response::from_parts(parts, ()))
    }
}

#[tokio::test]
async fn otp_sign_in_creates_account_and_session() {
    let e = env().await;
    let mut c = Client::default();

    // No CSRF cookie yet -> refused.
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "09121234567"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "csrf_failed");

    let (st, cfg, _) = c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cfg["branding"]["name"], "Test Brand");
    assert!(c.cookies.contains_key("csrftoken"));

    let (st, _, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "۰۹۱۲ ۱۲۳ ۴۵۶۷"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v,
        json!({"cooldown_seconds": 60, "expires_in": 120, "length": 6, "channel": "sms"})
    );

    // Cooldown.
    let (st, v, resp) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "09121234567"})),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "rate_limited");
    assert!(resp.headers().contains_key(header::RETRY_AFTER));

    let id = Identifier::Phone("+989121234567".into());
    let code = e.sender.last_code(&id).expect("code sent");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"phone": "09121234567", "code": wrong})),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"]["code"], "otp_invalid");
    assert_eq!(v["error"]["fields"]["code"][0], "کد واردشده درست نیست.");

    let csrf_before = c.cookies["csrftoken"].clone();
    let (st, me, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"phone": "09121234567", "code": code})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["phone"], "09121234567");
    assert_eq!(me["user"]["name"], "0912***4567");
    assert_eq!(me["roles"], json!(["customer"]));
    assert_eq!(me["features"]["guest_cart"], true);
    assert!(c.cookies.contains_key("sessionid"));
    assert_ne!(c.cookies["csrftoken"], csrf_before, "csrf rotated on login");

    // Code is single use.
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"phone": "09121234567", "code": code})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );

    let (st, me2, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me2["user"]["id"], me["user"]["id"]);
    assert_eq!(me2["session_kind"], "customer");

    let (st, _, _) = c.call(&e.app, "POST", "/api/v1/auth/logout", None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn otp_attempts_are_capped_and_identifiers_validated() {
    let e = env().await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "021-1234"})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("identifier_invalid"))
    );
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"nope": 1})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed"))
    );

    c.call(
        &e.app,
        "POST",
        "/api/v1/auth/otp/request",
        Some(json!({"email": "A@Example.com"})),
    )
    .await;
    let code = e
        .sender
        .last_code(&Identifier::Email("a@example.com".into()))
        .expect("code");
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..5 {
        c.call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"email": "a@example.com", "code": wrong})),
        )
        .await;
    }
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"email": "a@example.com", "code": code})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );
}

fn totp_now(uri: &str) -> String {
    let secret_b32 = uri
        .split("secret=")
        .nth(1)
        .expect("secret")
        .split('&')
        .next()
        .expect("value");
    // Base32 decode.
    let mut bits = 0u32;
    let mut buf = 0u32;
    let mut secret = Vec::new();
    for ch in secret_b32.bytes() {
        let v = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .iter()
            .position(|c| *c == ch)
            .expect("b32") as u32;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            secret.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    use hmac_test::totp;
    totp(&secret)
}

mod hmac_test {
    // Independent TOTP implementation for the test (RFC 6238), via the crate's dependencies.
    pub fn totp(secret: &[u8]) -> String {
        use hmac::{Hmac, Mac};
        let step = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs()
            / 30;
        let mut mac = <Hmac<sha1::Sha1> as Mac>::new_from_slice(secret).expect("key");
        mac.update(&step.to_be_bytes());
        let h = mac.finalize().into_bytes();
        let o = (h[19] & 0xf) as usize;
        let n = (u32::from(h[o] & 0x7f) << 24)
            | (u32::from(h[o + 1]) << 16)
            | (u32::from(h[o + 2]) << 8)
            | u32::from(h[o + 3]);
        format!("{:06}", n % 1_000_000)
    }
}

#[tokio::test]
async fn staff_password_then_totp_and_customer_sessions_get_no_staff_perms() {
    let e = env().await;
    let created = mod_auth::create_staff(
        &e.auth,
        "Boss@Example.com",
        "correct horse battery",
        &["owner"],
    )
    .await
    .expect("staff");
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;

    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "boss@example.com", "password": "wrong password!"})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("credentials_invalid")
        )
    );
    let (st2, v2, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "nobody@example.com", "password": "x"})),
        )
        .await;
    assert_eq!((st2, &v2), (st, &v), "unknown e-mail answers the same");

    let (st, ch, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "boss@example.com", "password": "correct horse battery"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{ch}");
    assert_eq!(ch["totp_required"], true);
    let challenge = ch["challenge"].as_str().expect("challenge").to_string();

    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": "000000"})),
        )
        .await;
    if st == StatusCode::OK {
        panic!("000000 happened to be valid; rerun");
    }
    assert_eq!(v["error"]["code"], "totp_invalid");

    let code = totp_now(&created.otpauth_uri);
    let (st, me, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": code})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["roles"], json!(["owner"]));
    assert_eq!(me["permissions"], json!(["admin.access", "orders.view"]));
    let (st, me_again, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me_again["permissions"], me["permissions"]);

    // Challenge is single use.
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": code})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("challenge_expired"))
    );

    // The same person signing in by e-mail OTP gets a customer session without staff permissions.
    let mut c2 = Client::default();
    c2.call(&e.app, "GET", "/api/v1/public/config", None).await;
    c2.call(
        &e.app,
        "POST",
        "/api/v1/auth/otp/request",
        Some(json!({"email": "boss@example.com"})),
    )
    .await;
    let code = e
        .sender
        .last_code(&Identifier::Email("boss@example.com".into()))
        .expect("code");
    let (st, me, _) = c2
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"email": "boss@example.com", "code": code})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["user"]["id"], created.user_id.to_string());
    assert_eq!(me["permissions"], json!([]));
    assert_eq!(me["roles"], json!([]));
}

async fn webhook(app: &Router, secret: &str, update: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/webhooks/telegram")
        .header("x-telegram-bot-api-secret-token", secret)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(update.to_string()))
        .expect("request");
    let resp = app.clone().oneshot(req).await.expect("response");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn start_update(token: &str, from: i64) -> Value {
    json!({"update_id": 1, "message": {"message_id": 1, "text": format!("/start {token}"),
        "chat": {"id": from, "type": "private"},
        "from": {"id": from, "is_bot": false, "first_name": "Sara", "last_name": "K"}}})
}

#[tokio::test]
async fn telegram_sign_in_via_bot() {
    let e = env().await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let (st, started, _) = c
        .call(&e.app, "POST", "/api/v1/auth/telegram/start", None)
        .await;
    assert_eq!(st, StatusCode::OK, "{started}");
    let token = started["token"].as_str().expect("token").to_owned();
    assert_eq!(
        started["deep_link"],
        format!("https://t.me/test_bot?start={token}")
    );
    assert!(c.cookies.contains_key("tg_login"));
    let status = format!("/api/v1/auth/telegram/status?token={token}");

    let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(
        (st, v["status"].as_str()),
        (StatusCode::OK, Some("pending"))
    );

    // Another browser (no binding cookie) cannot collect the login.
    let mut thief = Client::default();
    let (st, _, _) = thief.call(&e.app, "GET", &status, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Webhook: wrong secret refused (and needs no CSRF token), right secret confirms.
    let (st, _) = webhook(&e.app, "nope", start_update(&token, 777)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, reply) = webhook(&e.app, "hook-secret", start_update(&token, 777)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reply["method"], "sendMessage");
    assert_eq!(reply["chat_id"], 777);
    let (_, reply) = webhook(&e.app, "hook-secret", start_update(&token, 888)).await;
    assert!(
        reply["text"].as_str().unwrap_or("").contains("منقضی"),
        "token is single-use: {reply}"
    );

    let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!((st, v["status"].as_str()), (StatusCode::OK, Some("done")));
    assert!(!c.cookies.contains_key("tg_login"));
    let (st, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["name"], "Sara K");

    // Collected once only.
    let (st, _, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // A second login with the same Telegram account reuses the user.
    let (_, started, _) = c
        .call(&e.app, "POST", "/api/v1/auth/telegram/start", None)
        .await;
    let t2 = started["token"].as_str().expect("token").to_owned();
    webhook(&e.app, "hook-secret", start_update(&t2, 777)).await;
    c.call(
        &e.app,
        "GET",
        &format!("/api/v1/auth/telegram/status?token={t2}"),
        None,
    )
    .await;
    let users: i64 =
        kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.identities WHERE kind = 'telegram'")
            .fetch_one(e.auth.db().pool())
            .await
            .expect("count");
    assert_eq!(users, 1);
    // One link event for the one new account (decisions §112): ids only, no Telegram id.
    let events: Vec<kit_db::sqlx::types::JsonValue> = kit_db::sqlx::query_scalar(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = 'auth.telegram_linked'",
    )
    .fetch_all(e.auth.db().pool())
    .await
    .expect("events");
    assert_eq!(events.len(), 1);
    assert!(!events[0].to_string().contains("777"), "{}", events[0]);
}

/// Signs `c` in with the phone's OTP; clears rate limits first so one test can sign in often.
async fn sign_in(e: &Env, c: &mut Client, phone: &str, intl: &str, ua: &str) -> Value {
    kit_db::sqlx::query("DELETE FROM auth.rate_limits")
        .execute(e._db.db().pool())
        .await
        .expect("reset limits");
    let (st, _, _) = c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": phone})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let code = e
        .sender
        .last_code(&Identifier::Phone(intl.into()))
        .expect("code sent");
    let (st, me) = c
        .call_ua(
            &e.app,
            "/api/v1/auth/otp/verify",
            json!({"phone": phone, "code": code}),
            ua,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    me
}

impl Client {
    /// POST with a User-Agent (only the session-creating call needs one).
    async fn call_ua(
        &mut self,
        app: &Router,
        path: &str,
        body: Value,
        ua: &str,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method("POST")
            .uri(path)
            .header("x-real-ip", self.ip.as_deref().unwrap_or("10.0.0.1"))
            .header(header::USER_AGENT, ua)
            .header(header::CONTENT_TYPE, "application/json");
        let c: Vec<String> = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        b = b.header(header::COOKIE, c.join("; "));
        if let Some(t) = self.cookies.get("csrftoken") {
            b = b.header("x-csrftoken", t);
        }
        let resp = app
            .clone()
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        self.absorb(&resp);
        let status = resp.status();
        let bytes = resp.into_body().collect().await.expect("body").to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test]
async fn users_list_and_end_their_own_sessions_only() {
    let e = env().await;
    let android =
        "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 Chrome/131.0 Mobile Safari/537.36";
    let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) Version/18.1 Mobile/15E148 Safari/604.1";
    let (mut phone, mut laptop, mut tablet, mut other) = (
        Client::default(),
        Client::default(),
        Client::default(),
        Client::default(),
    );
    sign_in(&e, &mut phone, "09121234567", "+989121234567", android).await;
    sign_in(&e, &mut laptop, "09121234567", "+989121234567", iphone).await;
    sign_in(&e, &mut tablet, "09121234567", "+989121234567", iphone).await;
    sign_in(&e, &mut other, "09351112233", "+989351112233", android).await;

    let (st, list, _) = phone.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let list = list.as_array().expect("array").clone();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["current"], true);
    assert_eq!(list[0]["device"], "Chrome · Android");
    assert_eq!(list[1]["device"], "Safari · iOS");
    assert!(list[1..].iter().all(|s| s["current"] == false));

    // Another user's session id is a 404; the current one must use logout.
    let (_, theirs, _) = other.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    let theirs_id = theirs[0]["id"].as_str().expect("id").to_owned();
    let (st, _, _) = phone
        .call(
            &e.app,
            "POST",
            &format!("/api/v1/me/sessions/{theirs_id}/revoke"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let me_id = list[0]["id"].as_str().expect("id");
    let (st, v, _) = phone
        .call(
            &e.app,
            "POST",
            &format!("/api/v1/me/sessions/{me_id}/revoke"),
            None,
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("session_current"))
    );
    let (st, _, _) = phone
        .call(
            &e.app,
            "POST",
            "/api/v1/me/sessions/not-a-uuid/revoke",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Ending the laptop signs it out; a second call is still fine.
    let (_, own, _) = laptop
        .call(&e.app, "GET", "/api/v1/me/sessions", None)
        .await;
    let laptop_id = own
        .as_array()
        .expect("array")
        .iter()
        .find(|s| s["current"] == true)
        .expect("current")["id"]
        .as_str()
        .expect("id")
        .to_owned();
    for _ in 0..2 {
        let (st, _, _) = phone
            .call(
                &e.app,
                "POST",
                &format!("/api/v1/me/sessions/{laptop_id}/revoke"),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
    }
    let (_, me_laptop, _) = laptop.call(&e.app, "GET", "/api/v1/me", None).await;
    let (st, _, _) = laptop
        .call(&e.app, "GET", "/api/v1/me/sessions", None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{me_laptop}");

    // "Sign out everywhere else" ends the tablet but neither this phone nor the other user.
    let (st, v, _) = phone
        .call(&e.app, "POST", "/api/v1/me/sessions/revoke-others", None)
        .await;
    assert_eq!((st, v["revoked"].as_u64()), (StatusCode::OK, Some(1)));
    let (st, _, _) = tablet.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _, _) = phone.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = other.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    let _ = &e.auth;
}

async fn session_ids(e: &Env, c: &mut Client) -> Vec<(String, bool)> {
    let (st, list, _) = c.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    list.as_array()
        .expect("array")
        .iter()
        .map(|s| {
            (
                s["id"].as_str().expect("id").to_owned(),
                s["current"] == true,
            )
        })
        .collect()
}

#[tokio::test]
async fn delete_ends_one_of_my_sessions_and_the_cookie_dies_at_once() {
    let e = env().await;
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Firefox/133.0";
    let (mut a, mut b, mut other) = (Client::default(), Client::default(), Client::default());
    b.ip = Some("2001:db8:1:2:3:4:5:6".into());
    sign_in(&e, &mut a, "09121234567", "+989121234567", ua).await;
    sign_in(&e, &mut b, "09121234567", "+989121234567", ua).await;
    sign_in(&e, &mut other, "09351112233", "+989351112233", ua).await;

    // The list carries a device label and a masked network, nothing finer.
    let (_, list, _) = a.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    let list = list.as_array().expect("array");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["current"], true);
    assert_eq!(list[0]["ip"], "10.0.0.0/24");
    assert_eq!(list[1]["ip"], "2001:db8:1::/48");
    assert_eq!(list[0]["device"], "Firefox · Windows");
    for s in list {
        for key in [
            "id",
            "kind",
            "created_at",
            "last_seen_at",
            "current",
            "ip",
            "device",
        ] {
            assert!(s.get(key).is_some(), "{key}");
        }
    }
    let raw = list.iter().map(Value::to_string).collect::<String>();
    assert!(
        !raw.contains("10.0.0.1") && !raw.contains("2001:db8:1:2"),
        "full address leaked"
    );
    let stored: Vec<Option<String>> =
        kit_db::sqlx::query_scalar("SELECT ip_prefix FROM auth.sessions ORDER BY created_at")
            .fetch_all(e.auth.db().pool())
            .await
            .expect("prefixes");
    assert!(
        stored
            .iter()
            .flatten()
            .all(|p| p.ends_with("/24") || p.ends_with("/48"))
    );

    // Cross-user: another user's id is a 404 and that session survives.
    let theirs = session_ids(&e, &mut other).await[0].0.clone();
    let (st, _, _) = a
        .call(
            &e.app,
            "DELETE",
            &format!("/api/v1/me/sessions/{theirs}"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = other.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    // The same for an unknown id and a malformed one; the current session needs logout.
    for id in [kit_db::new_id().to_string(), "nope".to_owned()] {
        let (st, _, _) = a
            .call(&e.app, "DELETE", &format!("/api/v1/me/sessions/{id}"), None)
            .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{id}");
    }
    let ids = session_ids(&e, &mut a).await;
    let mine = ids.iter().find(|s| s.1).expect("current").0.clone();
    let (st, v, _) = a
        .call(
            &e.app,
            "DELETE",
            &format!("/api/v1/me/sessions/{mine}"),
            None,
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("session_current"))
    );

    // Deleting the other device: 204, and its cookie answers 401 on the very next request.
    let b_id = session_ids(&e, &mut b)
        .await
        .into_iter()
        .find(|s| s.1)
        .expect("b")
        .0;
    let (st, _, _) = b.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = a
        .call(
            &e.app,
            "DELETE",
            &format!("/api/v1/me/sessions/{b_id}"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    for path in ["/api/v1/me", "/api/v1/me/sessions"] {
        let (st, _, _) = b.call(&e.app, "GET", path, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (st, _, _) = b
        .call(&e.app, "PATCH", "/api/v1/me", Some(json!({"locale": "en"})))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // It is gone from the list, and deleting it again is a no-op success.
    assert_eq!(session_ids(&e, &mut a).await.len(), 1);
    let (st, _, _) = a
        .call(
            &e.app,
            "DELETE",
            &format!("/api/v1/me/sessions/{b_id}"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    // Without a session nothing is reachable; without CSRF nothing is changed.
    let mut anon = Client::default();
    for (m, p) in [
        ("GET", "/api/v1/me/sessions".to_owned()),
        ("DELETE", format!("/api/v1/me/sessions/{mine}")),
        ("POST", "/api/v1/me/sessions/revoke-others".to_owned()),
    ] {
        let (st, _, _) = anon.call(&e.app, m, &p, None).await;
        assert!(
            st == StatusCode::UNAUTHORIZED || st == StatusCode::FORBIDDEN,
            "{m} {p} {st}"
        );
    }
}

#[tokio::test]
async fn session_network_is_refreshed_only_with_the_throttled_write() {
    let e = env().await;
    let mut a = Client::default();
    sign_in(
        &e,
        &mut a,
        "09121234567",
        "+989121234567",
        "Mozilla/5.0 Chrome/131.0",
    )
    .await;
    a.ip = Some("198.51.100.9".into());
    // Within five minutes nothing is written.
    let (st, _, _) = a.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    let (_, list, _) = a.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    assert_eq!(list[0]["ip"], "10.0.0.0/24");
    // After five minutes of silence the next request refreshes last_seen_at and the network.
    kit_db::sqlx::query("UPDATE auth.sessions SET last_seen_at = now() - interval '10 minutes'")
        .execute(e.auth.db().pool())
        .await
        .expect("age");
    let (st, _, _) = a.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    let (_, list, _) = a.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    assert_eq!(list[0]["ip"], "198.51.100.0/24");
    // A request with no usable address keeps the stored prefix.
    a.ip = Some("not-an-ip".into());
    kit_db::sqlx::query("UPDATE auth.sessions SET last_seen_at = now() - interval '10 minutes'")
        .execute(e.auth.db().pool())
        .await
        .expect("age");
    let (st, _, _) = a.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    let (_, list, _) = a.call(&e.app, "GET", "/api/v1/me/sessions", None).await;
    assert_eq!(list[0]["ip"], "198.51.100.0/24");
}

async fn patch_me(e: &Env, c: &mut Client, body: Value) -> (StatusCode, Value) {
    let (st, v, _) = c.call(&e.app, "PATCH", "/api/v1/me", Some(body)).await;
    (st, v)
}

#[tokio::test]
async fn patch_me_edits_only_display_name_and_locale() {
    let e = env().await;
    let mut c = Client::default();
    sign_in(
        &e,
        &mut c,
        "09121234567",
        "+989121234567",
        "Mozilla/5.0 Chrome/131.0",
    )
    .await;
    let mut other = Client::default();
    sign_in(
        &e,
        &mut other,
        "09351112233",
        "+989351112233",
        "Mozilla/5.0 Chrome/131.0",
    )
    .await;

    let (st, me) = patch_me(
        &e,
        &mut c,
        json!({"display_name": "  سارا\u{200c}احمدی  ", "locale": "ar"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["name"], "سارا\u{200c}احمدی");
    assert_eq!(me["user"]["locale"], "ar");
    assert_eq!(me["user"]["phone"], "09121234567");
    // One field at a time; the other stays. An empty patch is a no-op.
    let (st, me) = patch_me(&e, &mut c, json!({"locale": "en"})).await;
    assert_eq!(
        (
            st,
            me["user"]["locale"].as_str(),
            me["user"]["name"].as_str()
        ),
        (StatusCode::OK, Some("en"), Some("سارا\u{200c}احمدی"))
    );
    let (st, me) = patch_me(&e, &mut c, json!({})).await;
    assert_eq!(
        (st, me["user"]["locale"].as_str()),
        (StatusCode::OK, Some("en"))
    );
    let (st, me) = patch_me(&e, &mut c, json!({"display_name": null, "locale": null})).await;
    assert_eq!(
        (st, me["user"]["locale"].as_str()),
        (StatusCode::OK, Some("en"))
    );
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(me["user"]["name"], "سارا\u{200c}احمدی");

    // Everything else is refused (422) and nothing is written: even next to valid fields.
    let before: (Option<String>, Option<String>) =
        kit_db::sqlx::query_as("SELECT display_name, locale FROM auth.users u JOIN auth.identities i ON i.user_id = u.id WHERE i.value = '+989121234567'")
            .fetch_one(e.auth.db().pool())
            .await
            .expect("row");
    for body in [
        json!({"phone": "09350000000"}),
        json!({"email": "x@example.com"}),
        json!({"roles": ["owner"]}),
        json!({"status": "active"}),
        json!({"id": "x"}),
        json!({"avatar": "x"}),
        json!({"permissions": ["admin.access"]}),
        json!({"display_name": "Evil", "email": "x@example.com"}),
        json!({"display_name": "Evil", "locale": "fa", "referral": "x"}),
    ] {
        let (st, v) = patch_me(&e, &mut c, body.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body} {v}");
    }
    let after: (Option<String>, Option<String>) =
        kit_db::sqlx::query_as("SELECT display_name, locale FROM auth.users u JOIN auth.identities i ON i.user_id = u.id WHERE i.value = '+989121234567'")
            .fetch_one(e.auth.db().pool())
            .await
            .expect("row");
    assert_eq!(before, after);
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(
        (me["user"]["phone"].as_str(), me["user"]["email"].is_null()),
        (Some("09121234567"), true)
    );
    assert_eq!(me["roles"], json!(["customer"]));

    // Field rules.
    for (body, field) in [
        (json!({"display_name": ""}), "display_name"),
        (json!({"display_name": "   "}), "display_name"),
        (json!({"display_name": "x".repeat(65)}), "display_name"),
        (json!({"display_name": "a\nb"}), "display_name"),
        (json!({"display_name": "a\u{0007}b"}), "display_name"),
        (json!({"display_name": "a\u{202e}b"}), "display_name"),
        (json!({"display_name": 5}), "body"),
        (json!({"locale": "de"}), "locale"),
        (json!({"locale": "FA"}), "locale"),
        (json!({"locale": ""}), "locale"),
    ] {
        let (st, v) = patch_me(&e, &mut c, body.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body} {v}");
        assert!(v["error"]["fields"].get(field).is_some(), "{body} {v}");
    }
    // 64 characters (not bytes) are fine.
    let (st, me) = patch_me(&e, &mut c, json!({"display_name": "ض".repeat(64)})).await;
    assert_eq!(st, StatusCode::OK, "{me}");

    // Another user is untouched; no session is 401; no CSRF header is 403.
    let (_, me, _) = other.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_ne!(me["user"]["name"], "ض".repeat(64));
    assert!(me["user"]["locale"].is_null());
    let mut anon = Client::default();
    let (st, _) = patch_me(&e, &mut anon, json!({"locale": "en"})).await;
    assert!(st == StatusCode::UNAUTHORIZED || st == StatusCode::FORBIDDEN);
    let req = Request::builder()
        .method("PATCH")
        .uri("/api/v1/me")
        .header("x-real-ip", "10.0.0.1")
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::COOKIE,
            c.cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
        .body(Body::from(json!({"locale": "fa"}).to_string()))
        .expect("request");
    let resp = e.app.clone().oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unlisted_otp_channel_is_refused_the_same_for_any_identifier() {
    let e = env_with_channels(&["email"]).await;
    let mut c = Client::default();
    let (st, cfg, _) = c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cfg["auth"]["otp_channels"], json!(["email"]));
    assert_eq!(cfg["auth"]["telegram"], json!(true)); // the test env configures the bot

    // An account exists for this address (created through the allowed channel).
    c.call(
        &e.app,
        "POST",
        "/api/v1/auth/otp/request",
        Some(json!({"email": "known@example.com"})),
    )
    .await;
    let code = e
        .sender
        .last_code(&Identifier::Email("known@example.com".into()))
        .expect("code");
    let (st, _, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"email": "known@example.com", "code": code})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Phones are not listed: any phone gets the identical 422 and nothing is sent.
    let before = e.sender.count();
    let mut answers = Vec::new();
    for phone in ["09121234567", "09351112233", "+989121234567"] {
        let (st, v, _) = c
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/otp/request",
                Some(json!({"phone": phone})),
            )
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"]["code"], "channel_unavailable");
        assert!(v["error"]["fields"]["phone"].is_array(), "{v}");
        answers.push(v);
    }
    assert!(answers.windows(2).all(|w| w[0] == w[1]));
    assert_eq!(e.sender.count(), before);

    // A malformed phone is still an identifier error, not a channel one.
    let (_, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "021-1234"})),
        )
        .await;
    assert_eq!(v["error"]["code"], "identifier_invalid");

    // The listed channel keeps working for new addresses.
    for email in ["stranger@example.com", "other@example.com"] {
        let (st, v, _) = c
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/otp/request",
                Some(json!({"email": email})),
            )
            .await;
        assert_eq!((st, v["channel"].as_str()), (StatusCode::OK, Some("email")));
    }
}

#[tokio::test]
async fn role_port_grants_and_revokes_without_a_new_session_and_refuses_staff_roles() {
    use ports::users::RolePort;
    let e = env().await;
    let mut c = Client::default();
    let me = sign_in(&e, &mut c, "09121234567", "+989121234567", "ua").await;
    let user: kit_db::Uuid = me["user"]["id"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .expect("user id");
    let pool = e._db.db().pool();
    let svc = mod_auth::RoleService;
    let mut conn = pool.acquire().await.expect("conn");

    // The seeded role exists, is not a staff role and carries only reseller.access.
    let (staff, perms): (bool, Vec<String>) =
        kit_db::sqlx::query_as("SELECT staff, perms FROM auth.roles WHERE name = 'reseller'")
            .fetch_one(pool)
            .await
            .expect("role seeded");
    assert!(!staff);
    assert_eq!(perms, vec!["reseller.access".to_owned()]);

    assert!(
        !me["permissions"]
            .as_array()
            .expect("perms")
            .iter()
            .any(|p| p == "reseller.access")
    );

    // Grant: effective on the very next request of the existing session; idempotent.
    assert!(
        svc.grant_role(&mut conn, user, "reseller")
            .await
            .expect("grant")
    );
    assert!(
        !svc.grant_role(&mut conn, user, "reseller")
            .await
            .expect("again")
    );
    let (st, me2, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        me2["roles"]
            .as_array()
            .expect("roles")
            .iter()
            .any(|r| r == "reseller")
    );
    assert!(
        me2["permissions"]
            .as_array()
            .expect("perms")
            .iter()
            .any(|p| p == "reseller.access")
    );

    // Revoke: gone on the next request; idempotent.
    assert!(
        svc.revoke_role(&mut conn, user, "reseller")
            .await
            .expect("revoke")
    );
    assert!(
        !svc.revoke_role(&mut conn, user, "reseller")
            .await
            .expect("again")
    );
    let (_, me3, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert!(
        !me3["permissions"]
            .as_array()
            .expect("perms")
            .iter()
            .any(|p| p == "reseller.access")
    );

    // Staff and all-permission roles and unknown names are refused: the port cannot escalate.
    for role in ["owner", "support", "no_such_role"] {
        assert!(
            svc.grant_role(&mut conn, user, role).await.is_err(),
            "{role}"
        );
        assert!(
            svc.revoke_role(&mut conn, user, role).await.is_err(),
            "{role}"
        );
    }
    let held: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id WHERE ur.user_id = $1 AND r.staff",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(held, 0);
}

// ------------------------------------------------------------------ contact change (AUTH-16)

const OLD_PHONE: &str = "09121234567";
const OLD_INTL: &str = "+989121234567";

async fn clear_limits(e: &Env) {
    kit_db::sqlx::query("DELETE FROM auth.rate_limits")
        .execute(e._db.db().pool())
        .await
        .expect("reset limits");
}

/// A signed-in customer with `OLD_PHONE`, on an app whose KYC port is `kyc`.
async fn customer(kyc: Option<Arc<FakeKyc>>) -> (Env, Client, Value) {
    let e = env_full(&["email", "sms"], kyc).await;
    let mut c = Client::default();
    let me = sign_in(&e, &mut c, OLD_PHONE, OLD_INTL, "Chrome").await;
    (e, c, me)
}

async fn contact_otp(e: &Env, c: &mut Client, body: Value) -> (StatusCode, Value) {
    clear_limits(e).await;
    let (st, v, _) = c
        .call(&e.app, "POST", "/api/v1/me/contact/otp", Some(body))
        .await;
    (st, v)
}

async fn contact_verify(
    e: &Env,
    c: &mut Client,
    mut body: Value,
    code: &str,
) -> (StatusCode, Value) {
    clear_limits(e).await;
    body["code"] = json!(code);
    let (st, v, _) = c
        .call(&e.app, "POST", "/api/v1/me/contact/verify", Some(body))
        .await;
    (st, v)
}

async fn identities_of(e: &Env, user: &str) -> Vec<(String, String)> {
    kit_db::sqlx::query_as(
        "SELECT kind, value FROM auth.identities WHERE user_id = $1::uuid ORDER BY kind",
    )
    .bind(user)
    .fetch_all(e._db.db().pool())
    .await
    .expect("identities")
}

fn code_for(e: &Env, id: Identifier) -> String {
    e.sender.last_code(&id).expect("code sent")
}

#[tokio::test]
async fn a_customer_changes_phone_and_adds_email_with_a_code_to_the_new_identifier() {
    // No KYC port wired: nothing is locked.
    let (e, mut c, me) = customer(None).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();

    let (st, v) = contact_otp(&e, &mut c, json!({"phone": "09351112233"})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // A wrong code changes nothing.
    let (st, v) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), "000000").await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_invalid"))
    );
    assert_eq!(
        identities_of(&e, &user).await,
        vec![("phone".to_owned(), OLD_INTL.to_owned())]
    );
    let code = code_for(&e, Identifier::Phone("+989351112233".into()));
    let (st, v) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), &code).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["user"]["phone"], "09351112233");
    assert_eq!(v["user"]["id"], me["user"]["id"], "same account");
    assert_eq!(
        identities_of(&e, &user).await,
        vec![("phone".to_owned(), "+989351112233".to_owned())],
        "the old phone is replaced"
    );
    // The code is single use.
    let (st, v) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), &code).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );

    // Adding an e-mail works the same way.
    let (st, v) = contact_otp(&e, &mut c, json!({"email": "New@Example.com"})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let code = code_for(&e, Identifier::Email("new@example.com".into()));
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "new@example.com"}), &code).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["user"]["email"], "new@example.com");
}

#[tokio::test]
async fn contact_change_needs_a_session_and_a_valid_identifier() {
    let (e, mut c, _) = customer(None).await;
    let (st, v) = contact_otp(&e, &mut c, json!({"phone": "123"})).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("identifier_invalid"))
    );
    let (st, _, _) = c.call(&e.app, "POST", "/api/v1/auth/logout", None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _) = contact_otp(&e, &mut c, json!({"phone": "09351112233"})).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), "123456").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_identifier_of_another_account_is_refused_only_after_the_code() {
    let (e, mut a, me_a) = customer(None).await;
    let mut b = Client::default();
    sign_in(&e, &mut b, "09351112233", "+989351112233", "Safari").await;
    let user_a = me_a["user"]["id"].as_str().expect("id").to_owned();

    // Asking for the code looks the same as for a free number (no enumeration).
    let (st, v) = contact_otp(&e, &mut a, json!({"phone": "09351112233"})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let code = code_for(&e, Identifier::Phone("+989351112233".into()));
    let (st, v) = contact_verify(&e, &mut a, json!({"phone": "09351112233"}), &code).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("identifier_in_use"))
    );
    assert_eq!(
        identities_of(&e, &user_a).await,
        vec![("phone".to_owned(), OLD_INTL.to_owned())]
    );
}

#[tokio::test]
async fn kyc_level_2_locks_phone_and_email_but_levels_0_and_1_do_not() {
    let kyc = Arc::new(FakeKyc::default());
    let (e, mut c, me) = customer(Some(kyc.clone())).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();
    use std::sync::atomic::Ordering::SeqCst;

    for level in [0u8, 1] {
        kyc.level.store(level, SeqCst);
        let (st, v) = contact_otp(&e, &mut c, json!({"email": "a@example.com"})).await;
        assert_eq!(st, StatusCode::OK, "level {level}: {v}");
    }

    // A code was asked for while unlocked; the verification lands after level 2.
    let code = code_for(&e, Identifier::Email("a@example.com".into()));
    kyc.level.store(2, SeqCst);
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "a@example.com"}), &code).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("kyc_locked")),
        "{v}"
    );
    assert_eq!(
        identities_of(&e, &user).await,
        vec![("phone".to_owned(), OLD_INTL.to_owned())],
        "nothing changed"
    );

    // No new code is sent to a locked user, for a phone or an e-mail.
    let before = e
        .sender
        .last_code(&Identifier::Phone("+989351112233".into()));
    for body in [
        json!({"phone": "09351112233"}),
        json!({"email": "b@example.com"}),
    ] {
        let (st, v) = contact_otp(&e, &mut c, body).await;
        assert_eq!(
            (st, v["error"]["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("kyc_locked"))
        );
    }
    assert_eq!(
        e.sender
            .last_code(&Identifier::Phone("+989351112233".into())),
        before
    );
    assert!(
        e.sender
            .last_code(&Identifier::Email("b@example.com".into()))
            .is_none()
    );

    // The locked verification did not burn the code: after a staff reset (level 0) it works.
    kyc.level.store(0, SeqCst);
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "a@example.com"}), &code).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["user"]["email"], "a@example.com");
}

#[tokio::test]
async fn a_failing_kyc_port_refuses_contact_changes_and_sends_nothing() {
    let kyc = Arc::new(FakeKyc::default());
    let (e, mut c, me) = customer(Some(kyc.clone())).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();
    use std::sync::atomic::Ordering::SeqCst;
    kyc.broken.store(true, SeqCst);

    let (st, v) = contact_otp(&e, &mut c, json!({"email": "a@example.com"})).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("kyc_unavailable"))
    );
    assert!(
        e.sender
            .last_code(&Identifier::Email("a@example.com".into()))
            .is_none()
    );
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "a@example.com"}), "123456").await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("kyc_unavailable"))
    );
    assert_eq!(
        identities_of(&e, &user).await,
        vec![("phone".to_owned(), OLD_INTL.to_owned())]
    );

    // Sign-in itself never reads the port.
    let mut other = Client::default();
    sign_in(&e, &mut other, "09351112233", "+989351112233", "Safari").await;
}

async fn contact_events(e: &Env) -> Vec<Value> {
    kit_db::sqlx::query_scalar(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = 'auth.contact_changed' ORDER BY created_at",
    )
    .fetch_all(e._db.db().pool())
    .await
    .expect("events")
}

#[tokio::test]
async fn a_staff_session_cannot_change_contact_data() {
    let e = env().await;
    let created = mod_auth::create_staff(
        &e.auth,
        "boss@example.com",
        "correct horse battery",
        &["owner"],
    )
    .await
    .expect("staff");
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let (_, ch, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "boss@example.com", "password": "correct horse battery"})),
        )
        .await;
    let challenge = ch["challenge"].as_str().expect("challenge").to_owned();
    let (st, _, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": totp_now(&created.otpauth_uri)})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, v) = contact_otp(&e, &mut c, json!({"email": "x@example.com"})).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("customer_session_required")),
        "{v}"
    );
    assert!(
        e.sender
            .last_code(&Identifier::Email("x@example.com".into()))
            .is_none()
    );
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "x@example.com"}), "123456").await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("customer_session_required"))
    );
    let emails: i64 =
        kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.identities WHERE kind = 'email'")
            .fetch_one(e._db.db().pool())
            .await
            .expect("count");
    assert_eq!(emails, 1, "only the staff member's own identity");
}

#[tokio::test]
async fn a_code_only_completes_the_flow_it_was_issued_for() {
    let (e, mut c, me) = customer(None).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();

    // A sign-in code for a new number cannot complete a contact change to that number.
    clear_limits(&e).await;
    let mut other = Client::default();
    other
        .call(&e.app, "GET", "/api/v1/public/config", None)
        .await;
    let (st, _, _) = other
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "09351112233"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let login_code = code_for(&e, Identifier::Phone("+989351112233".into()));
    let (st, v) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), &login_code).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired")),
        "no contact-change code is open"
    );
    assert_eq!(
        identities_of(&e, &user).await,
        vec![("phone".to_owned(), OLD_INTL.to_owned())]
    );
    assert!(contact_events(&e).await.is_empty());

    // A contact-change code cannot sign anyone in (no account is created for that number).
    let (st, _) = contact_otp(&e, &mut c, json!({"email": "n@example.com"})).await;
    assert_eq!(st, StatusCode::OK);
    let change_code = code_for(&e, Identifier::Email("n@example.com".into()));
    clear_limits(&e).await;
    let (st, v, _) = other
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"email": "n@example.com", "code": change_code})),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );
    let users: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.identities WHERE value = 'n@example.com'",
    )
    .fetch_one(e._db.db().pool())
    .await
    .expect("count");
    assert_eq!(users, 0);
    // The code still works for the flow it belongs to, and asking for a sign-in code did not
    // invalidate it (the newest-code rule is per purpose).
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "n@example.com"}), &change_code).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn a_contact_change_emits_one_event_without_identifier_values() {
    let (e, mut c, me) = customer(None).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();
    let (st, _) = contact_otp(&e, &mut c, json!({"phone": "09351112233"})).await;
    assert_eq!(st, StatusCode::OK);
    let code = code_for(&e, Identifier::Phone("+989351112233".into()));
    // A wrong code emits nothing.
    contact_verify(&e, &mut c, json!({"phone": "09351112233"}), "000000").await;
    assert!(contact_events(&e).await.is_empty());
    let (st, _) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), &code).await;
    assert_eq!(st, StatusCode::OK);
    let events = contact_events(&e).await;
    assert_eq!(events, vec![json!({"user_id": user, "kind": "phone"})]);
    let text = events[0].to_string();
    assert!(!text.contains("9351112233") && !text.contains("9121234567"));

    // Verifying the number the user already has changes nothing and emits nothing.
    let (st, _) = contact_otp(&e, &mut c, json!({"phone": "09351112233"})).await;
    assert_eq!(st, StatusCode::OK);
    let code = code_for(&e, Identifier::Phone("+989351112233".into()));
    let (st, _) = contact_verify(&e, &mut c, json!({"phone": "09351112233"}), &code).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(contact_events(&e).await.len(), 1);
}

#[test]
fn contact_routes_are_declared_with_translated_errors() {
    let api = Api::<Auth>::new().module(mod_auth::routes());
    api.validate().expect("valid route table");
    kit_http::i18n::register(mod_auth::MESSAGES);
    let declared = api.error_codes();
    for code in [
        "kyc_locked",
        "kyc_unavailable",
        "identifier_in_use",
        "customer_session_required",
    ] {
        assert!(declared.contains(&code), "{code} is declared on a route");
        for l in [
            kit_http::i18n::Locale::Fa,
            kit_http::i18n::Locale::Ar,
            kit_http::i18n::Locale::En,
        ] {
            assert!(kit_http::i18n::lookup(code, l).is_some(), "{code}");
        }
    }
}

#[tokio::test]
async fn a_new_customer_queues_one_registered_event_and_a_returning_one_does_not() {
    let e = env().await;
    let mut c = Client::default();
    let me = sign_in(&e, &mut c, "09121234567", "+989121234567", "ua-1").await;
    let user = me["user"]["id"].as_str().expect("ok").to_owned();
    // A second sign-in of the same identity (and a second device) is not a registration.
    let mut c2 = Client::default();
    sign_in(&e, &mut c2, "09121234567", "+989121234567", "ua-2").await;

    let rows: Vec<(Value, Option<String>)> = kit_db::sqlx::query_as(
        "SELECT payload, dedupe_key FROM kit_jobs.jobs WHERE kind = 'auth.customer_registered'",
    )
    .fetch_all(e._db.db().pool())
    .await
    .expect("jobs");
    assert_eq!(rows.len(), 1);
    // Ids only: no phone number, no name.
    assert_eq!(rows[0].0, json!({"user_id": user}));
    assert_eq!(
        rows[0].1.as_deref(),
        Some(format!("auth.customer_registered:{user}").as_str())
    );
    assert_eq!(mod_auth::CUSTOMER_REGISTERED, "auth.customer_registered");

    // A different person registers separately.
    let mut c3 = Client::default();
    sign_in(&e, &mut c3, "09127654321", "+989127654321", "ua-3").await;
    let n: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'auth.customer_registered'",
    )
    .fetch_one(e._db.db().pool())
    .await
    .expect("count");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn the_directory_port_tells_staff_from_customers() {
    use ports::users::UserDirectoryPort;
    let e = env().await;
    let created = mod_auth::create_staff(
        &e.auth,
        "boss@example.com",
        "correct horse battery",
        &["owner"],
    )
    .await
    .expect("staff");
    let mut c = Client::default();
    let me = sign_in(&e, &mut c, "09121234567", "+989121234567", "ua").await;
    let customer: kit_db::Uuid = me["user"]["id"].as_str().expect("ok").parse().expect("ok");
    let mut conn = e._db.db().pool().acquire().await.expect("conn");
    let dir = mod_auth::UserDirectoryService;
    assert!(
        dir.has_staff_role(&mut conn, created.user_id)
            .await
            .expect("ok")
    );
    assert!(!dir.has_staff_role(&mut conn, customer).await.expect("ok"));
    // Staff accounts never emit the registration event.
    let n: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM kit_jobs.jobs WHERE payload->>'user_id' = $1",
    )
    .bind(created.user_id.to_string())
    .fetch_one(e._db.db().pool())
    .await
    .expect("count");
    assert_eq!(n, 0);
}

async fn user_id_of(e: &Env, intl: &str) -> kit_db::Uuid {
    kit_db::sqlx::query_scalar("SELECT user_id FROM auth.identities WHERE value = $1")
        .bind(intl)
        .fetch_one(e.auth.db().pool())
        .await
        .expect("user id")
}

#[tokio::test]
async fn patch_me_sets_and_clears_the_avatar() {
    let media = Arc::new(FakeMedia::default());
    let e = env_build(&["email", "sms"], None, Some(media.clone())).await;
    let mut c = Client::default();
    sign_in(&e, &mut c, "09121234567", "+989121234567", "Chrome/131.0").await;
    let mut bob = Client::default();
    sign_in(&e, &mut bob, "09351112233", "+989351112233", "Chrome/131.0").await;
    let me_id = user_id_of(&e, "+989121234567").await;
    let bob_id = user_id_of(&e, "+989351112233").await;

    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert!(me["user"]["avatar"].is_null() && me["user"]["avatar_media_id"].is_null());

    let mine = media.add(me_id, "avatar", "ready");
    let (st, me) = patch_me(&e, &mut c, json!({"avatar_media_id": mine.to_string()})).await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["avatar_media_id"], mine.to_string());
    assert_eq!(me["user"]["avatar"], format!("https://cdn.test/{mine}.png"));
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(me["user"]["avatar_media_id"], mine.to_string());

    // Unchanged bodies keep the avatar: other fields, an empty body, absent key.
    for body in [
        json!({"locale": "en"}),
        json!({}),
        json!({"display_name": "Sara"}),
    ] {
        let (st, me) = patch_me(&e, &mut c, body.clone()).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(me["user"]["avatar_media_id"], mine.to_string(), "{body}");
    }
    // Setting the same one again is fine.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": mine.to_string()})).await;
    assert_eq!(st, StatusCode::OK);

    // Refusals: someone else's, unknown, wrong purpose, pending, deleted, malformed. All the
    // same answer, and the stored avatar stays.
    let bobs = media.add(bob_id, "avatar", "ready");
    let wrong = media.add(me_id, "kyc_document", "ready");
    let pending = media.add(me_id, "avatar", "pending");
    let gone = media.add(me_id, "avatar", "ready");
    media.set_status(gone, "deleted");
    let mut answers = Vec::new();
    for bad in [
        json!(bobs.to_string()),
        json!(kit_db::new_id().to_string()),
        json!(wrong.to_string()),
        json!(pending.to_string()),
        json!(gone.to_string()),
        json!("not-a-uuid"),
    ] {
        let (st, v) = patch_me(&e, &mut c, json!({"avatar_media_id": bad, "locale": "ar"})).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {v}");
        assert_eq!(
            v["error"]["fields"]["avatar_media_id"][0], "field_invalid",
            "{v}"
        );
        answers.push(v);
    }
    assert!(answers.windows(2).all(|w| w[0] == w[1]), "refusals differ");
    // Nothing else was written by a refused request.
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(me["user"]["avatar_media_id"], mine.to_string());
    assert_eq!(me["user"]["locale"], "en");
    // Bob's own upload still works for Bob, not for the other way round.
    let (st, _) = patch_me(&e, &mut bob, json!({"avatar_media_id": bobs.to_string()})).await;
    assert_eq!(st, StatusCode::OK);

    // The upload is deleted later: the profile shows no picture (id and URL both null).
    media.set_status(mine, "deleted");
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert!(me["user"]["avatar"].is_null() && me["user"]["avatar_media_id"].is_null());
    media.set_status(mine, "ready");

    // Clearing.
    let (st, me) = patch_me(&e, &mut c, json!({"avatar_media_id": null})).await;
    assert_eq!(st, StatusCode::OK);
    assert!(me["user"]["avatar"].is_null() && me["user"]["avatar_media_id"].is_null());
    let stored: Option<kit_db::Uuid> =
        kit_db::sqlx::query_scalar("SELECT avatar_media_id FROM auth.users WHERE id = $1")
            .bind(me_id)
            .fetch_one(e.auth.db().pool())
            .await
            .expect("row");
    assert_eq!(stored, None);
    // Clearing an empty avatar is a no-op success.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": null})).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn avatar_without_media_storage() {
    let e = env().await;
    let mut c = Client::default();
    sign_in(&e, &mut c, "09121234567", "+989121234567", "Chrome/131.0").await;
    let (st, v) = patch_me(
        &e,
        &mut c,
        json!({"avatar_media_id": kit_db::new_id().to_string()}),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    // Clearing needs no storage.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": null})).await;
    assert_eq!(st, StatusCode::OK);
}

/// Queued `auth.avatar_retire` jobs as `(user_id, media_id, seconds until it runs)`.
async fn retire_jobs(e: &Env) -> Vec<(kit_db::Uuid, kit_db::Uuid, f64)> {
    let rows: Vec<(serde_json::Value, f64)> = kit_db::sqlx::query_as(
        "SELECT payload, extract(epoch FROM run_at - now())::float8 FROM kit_jobs.jobs
          WHERE kind = $1 ORDER BY created_at",
    )
    .bind(mod_auth::AVATAR_RETIRE_JOB)
    .fetch_all(e.auth.db().pool())
    .await
    .expect("jobs");
    rows.into_iter()
        .map(|(p, secs)| {
            let id = |k: &str| p[k].as_str().expect(k).parse().expect("uuid");
            (id("user_id"), id("media_id"), secs)
        })
        .collect()
}

#[tokio::test]
async fn replacing_or_removing_an_avatar_queues_a_delayed_retire() {
    let media = Arc::new(FakeMedia::default());
    let e = env_build(&["email", "sms"], None, Some(media.clone())).await;
    let mut c = Client::default();
    sign_in(&e, &mut c, "09121234567", "+989121234567", "Chrome/131.0").await;
    let me_id = user_id_of(&e, "+989121234567").await;
    let (a, b) = (
        media.add(me_id, "avatar", "ready"),
        media.add(me_id, "avatar", "ready"),
    );

    // First avatar: nothing to retire.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": a.to_string()})).await;
    assert_eq!(st, StatusCode::OK);
    assert!(retire_jobs(&e).await.is_empty());
    // Setting the same id again keeps it and queues nothing.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": a.to_string()})).await;
    assert_eq!(st, StatusCode::OK);
    // Other fields and an absent key never touch the avatar.
    let (st, _) = patch_me(&e, &mut c, json!({"locale": "en"})).await;
    assert_eq!(st, StatusCode::OK);
    assert!(retire_jobs(&e).await.is_empty());

    // Replace: the old one is queued for about 24 h later, and still there until then.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": b.to_string()})).await;
    assert_eq!(st, StatusCode::OK);
    let jobs = retire_jobs(&e).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!((jobs[0].0, jobs[0].1), (me_id, a));
    assert!((86_000.0..=86_400.0).contains(&jobs[0].2), "{}", jobs[0].2);
    assert!(media.retired.lock().expect("retired").is_empty());
    // The worker runs it after the grace period: the old one is retired, the current stays.
    assert!(e.auth.retire_replaced_avatar(me_id, a).await.expect("job"));
    assert_eq!(*media.retired.lock().expect("retired"), vec![a]);
    // A replay is harmless.
    assert!(
        !e.auth
            .retire_replaced_avatar(me_id, a)
            .await
            .expect("replay")
    );

    // Remove: the current one is queued the same way.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": null})).await;
    assert_eq!(st, StatusCode::OK);
    let jobs = retire_jobs(&e).await;
    assert_eq!(jobs.len(), 2);
    assert_eq!((jobs[1].0, jobs[1].1), (me_id, b));
    assert!(e.auth.retire_replaced_avatar(me_id, b).await.expect("job"));
    assert_eq!(*media.retired.lock().expect("retired"), vec![a, b]);
    // Clearing an empty avatar queues nothing more.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": null})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(retire_jobs(&e).await.len(), 2);
}

#[tokio::test]
async fn an_avatar_set_back_during_the_grace_period_survives_its_retire_job() {
    let media = Arc::new(FakeMedia::default());
    let e = env_build(&["email", "sms"], None, Some(media.clone())).await;
    let mut c = Client::default();
    sign_in(&e, &mut c, "09121234567", "+989121234567", "Chrome/131.0").await;
    let me_id = user_id_of(&e, "+989121234567").await;
    let (a, b) = (
        media.add(me_id, "avatar", "ready"),
        media.add(me_id, "avatar", "ready"),
    );
    for id in [a, b, a] {
        let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": id.to_string()})).await;
        assert_eq!(st, StatusCode::OK);
    }
    // `a` was replaced by `b` and chosen again: its job must not retire the live avatar.
    assert!(!e.auth.retire_replaced_avatar(me_id, a).await.expect("job"));
    assert!(media.retired.lock().expect("retired").is_empty());
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(me["user"]["avatar_media_id"], a.to_string());
}

#[tokio::test]
async fn the_retire_job_never_touches_foreign_or_other_purpose_uploads() {
    let media = Arc::new(FakeMedia::default());
    let e = env_build(&["email", "sms"], None, Some(media.clone())).await;
    let mut c = Client::default();
    sign_in(&e, &mut c, "09121234567", "+989121234567", "Chrome/131.0").await;
    let mut bob = Client::default();
    sign_in(&e, &mut bob, "09351112233", "+989351112233", "Chrome/131.0").await;
    let me_id = user_id_of(&e, "+989121234567").await;
    let bob_id = user_id_of(&e, "+989351112233").await;
    let bobs = media.add(bob_id, "avatar", "ready");
    let kyc = media.add(me_id, "kyc_document", "ready");
    let ticket = media.add(me_id, "ticket_attachment", "ready");
    // Even a forged job (ids of someone else's or another purpose) retires nothing.
    for id in [bobs, kyc, ticket, kit_db::new_id()] {
        assert!(!e.auth.retire_replaced_avatar(me_id, id).await.expect("job"));
    }
    assert!(media.retired.lock().expect("retired").is_empty());
    // Replacing the real avatar queues only that one id.
    let mine = media.add(me_id, "avatar", "ready");
    let next = media.add(me_id, "avatar", "ready");
    for id in [mine, next] {
        let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": id.to_string()})).await;
        assert_eq!(st, StatusCode::OK);
    }
    let jobs = retire_jobs(&e).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!((jobs[0].0, jobs[0].1), (me_id, mine));
    // A refused request (someone else's id) queues nothing and keeps the avatar.
    let (st, _) = patch_me(&e, &mut c, json!({"avatar_media_id": bobs.to_string()})).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(retire_jobs(&e).await.len(), 1);
}

async fn staff_client(e: &Env) -> (Client, mod_auth::StaffCreated) {
    let created = mod_auth::create_staff(
        &e.auth,
        "boss@example.com",
        "correct horse battery",
        &["owner"],
    )
    .await
    .expect("staff");
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    (c, created)
}

async fn staff_login(e: &Env, c: &mut Client, password: &str) -> (StatusCode, Value) {
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "boss@example.com", "password": password})),
        )
        .await;
    (st, v)
}

#[tokio::test]
async fn one_wrong_password_after_an_expired_lock_does_not_lock_again() {
    let e = env().await;
    let (mut c, _) = staff_client(&e).await;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials
            SET failed_count = 10, locked_until = now() - interval '1 second'",
    )
    .execute(e.auth.db().pool())
    .await
    .expect("expired lock");
    assert_eq!(
        staff_login(&e, &mut c, "wrong password!").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (count, locked): (i32, bool) = kit_db::sqlx::query_as(
        "SELECT failed_count, locked_until IS NOT NULL FROM auth.staff_credentials",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("row");
    assert_eq!((count, locked), (1, false));
    let (st, v) = staff_login(&e, &mut c, "correct horse battery").await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn an_account_blocked_after_the_password_step_cannot_finish_with_totp() {
    let e = env().await;
    let (mut c, created) = staff_client(&e).await;
    let (_, ch) = staff_login(&e, &mut c, "correct horse battery").await;
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(created.user_id)
        .execute(e.auth.db().pool())
        .await
        .expect("block");
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({
                "challenge": ch["challenge"],
                "code": totp_now(&created.otpauth_uri),
            })),
        )
        .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("challenge_expired"))
    );
}

#[tokio::test]
async fn secrets_stay_out_of_debug_and_an_empty_webhook_secret_is_refused() {
    let e = env().await;
    let mut cfg = e.auth.config().clone();
    let shown = format!("{cfg:?}");
    assert!(
        !shown.contains("hook-secret") && !shown.contains("server_key"),
        "{shown}"
    );
    let login: mod_auth::StaffLogin =
        serde_json::from_value(json!({"email": "a@b.co", "password": "hunter2hunter2"}))
            .expect("login");
    assert!(!format!("{login:?}").contains("hunter2"));
    if let Some(t) = cfg.telegram.as_mut() {
        t.webhook_secret.clear();
    }
    assert!(Auth::new(e.auth.db().clone(), cfg, e.sender.clone()).is_err());
}
