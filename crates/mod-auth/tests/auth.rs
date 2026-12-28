//! Sign-in, sessions, roles and staff access through the API.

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
    db: kit_db::testing::TestDb,
    auth: Auth,
    app: Router,
    sender: Arc<MemorySender>,
    mails: Arc<Mails>,
    codes: Arc<Codes>,
}

/// Keeps the mails with a sign-in code for staff.
#[derive(Default)]
struct Codes {
    sent: std::sync::Mutex<Vec<mod_auth::StaffCodeMail>>,
}

#[async_trait]
impl mod_auth::StaffCodeMailer for Codes {
    async fn send(&self, mail: mod_auth::StaffCodeMail) -> Result<(), String> {
        self.sent.lock().expect("sent").push(mail);
        Ok(())
    }
}

/// Keeps the mails with a link for a new staff password.
#[derive(Default)]
struct Mails {
    sent: std::sync::Mutex<Vec<mod_auth::StaffPasswordMail>>,
    broken: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl mod_auth::StaffPasswordMailer for Mails {
    async fn send(&self, mail: mod_auth::StaffPasswordMail) -> Result<(), String> {
        self.sent.lock().expect("sent").push(mail);
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("mail server down".into());
        }
        Ok(())
    }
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
    env_on(source_roles::test_db().await, None, channels, kyc, media).await
}

/// `pool`: the database the app uses, when it is to have another pool than the test.
async fn env_on(
    db: kit_db::testing::TestDb,
    pool: Option<kit_db::Db>,
    channels: &[&str],
    kyc: Option<Arc<FakeKyc>>,
    media: Option<Arc<FakeMedia>>,
) -> Env {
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
    let pool = pool.unwrap_or_else(|| db.db().clone());
    let mut auth = Auth::new(pool, cfg, sender.clone()).expect("auth");
    if let Some(k) = kyc {
        auth = auth.with_kyc(k);
    }
    if let Some(m) = media {
        auth = auth.with_media(m);
    }
    let mails = Arc::new(Mails::default());
    auth = auth.with_staff_password_reset(mails.clone());
    let codes = Arc::new(Codes::default());
    auth = auth.with_staff_email_code(codes.clone());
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
        db,
        auth,
        app,
        sender,
        mails,
        codes,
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
    fn absorb(&mut self, path: &str, resp: &Response<Body>) {
        // A session cookie lasts as long as a session of its kind ever can.
        let days = if path.contains("/staff/") { 7 } else { 90 };
        for v in resp.headers().get_all(header::SET_COOKIE) {
            let s = v.to_str().expect("ascii");
            let (kv, _) = s.split_once(';').unwrap_or((s, ""));
            let (k, v) = kv.split_once('=').expect("k=v");
            if v.is_empty() {
                self.cookies.remove(k);
            } else {
                let age = format!("Max-Age={};", days * 86_400);
                assert!(k != "sessionid" || s.contains(&age), "{path}: {s}");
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
        self.absorb(path, &resp);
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
    hmac_test::totp(&base32_decode(uri))
}

/// The secret of an `otpauth://` URI.
fn base32_decode(uri: &str) -> Vec<u8> {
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
    secret
}

mod hmac_test {
    // Independent TOTP implementation for the test (RFC 6238), via the crate's dependencies.
    pub(crate) fn totp(secret: &[u8]) -> String {
        use hmac::{Hmac, KeyInit, Mac};
        let step = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs()
            / 30;
        let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("key");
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

    // Typed on a Persian keyboard.
    let code: String = totp_now(&created.otpauth_uri)
        .chars()
        .map(|c| char::from_u32(0x06F0 + c as u32 - '0' as u32).expect("digit"))
        .collect();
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

fn press(data: &Value, from: i64) -> Value {
    json!({"update_id": 2, "callback_query": {"id": "q1", "data": data,
        "from": {"id": from, "is_bot": false, "first_name": "Sara"},
        "message": {"message_id": 9, "chat": {"id": from, "type": "private"}}}})
}

/// The callback data of the button that shows `text`.
fn button(reply: &Value, text: &str) -> Value {
    reply["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row.as_array().into_iter().flatten())
        .find(|b| b["text"] == text)
        .map(|b| b["callback_data"].clone())
        .unwrap_or_else(|| panic!("no button {text}: {reply}"))
}

/// The number the sign-in page of the newest login shows.
async fn shown_number(e: &Env) -> String {
    let n: i16 = kit_db::sqlx::query_scalar(
        "SELECT match_code FROM auth.telegram_logins ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("number");
    n.to_string()
}

/// `/start <token>` of the newest login as `from`; returns the data of the right button.
async fn open_link(e: &Env, token: &str, from: i64) -> Value {
    let (st, reply) = webhook(&e.app, "hook-secret", start_update(token, from)).await;
    assert_eq!(st, StatusCode::OK);
    button(&reply, &shown_number(e).await)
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

    // Webhook: wrong secret refused (and needs no CSRF token), right secret asks to confirm.
    let (st, _) = webhook(&e.app, "nope", start_update(&token, 777)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, reply) = webhook(&e.app, "hook-secret", start_update(&token, 777)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reply["method"], "sendMessage");
    assert_eq!(reply["chat_id"], 777);
    let text = reply["text"].as_str().expect("text");
    assert!(
        text.contains("Test Brand") && text.contains("تأیید نکنید"),
        "{text}"
    );
    let number = started["match_code"].as_str().expect("number");
    assert!(!text.contains(number), "the message does not tell: {text}");
    assert_eq!(
        reply["reply_markup"]["inline_keyboard"][0]
            .as_array()
            .map(Vec::len),
        Some(3)
    );
    let old_button = button(&reply, number);
    let data = old_button.as_str().expect("button");
    assert!(data.len() <= 64 && !data.contains(&token), "{data}");

    // Opening the link signs nobody in.
    let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(
        (st, v["status"].as_str()),
        (StatusCode::OK, Some("pending"))
    );
    // The login belongs to 777 now: nobody else can claim it or press its button.
    let is_expired = |r: &Value| r["text"].as_str().unwrap_or("").contains("منقضی");
    let (_, reply) = webhook(&e.app, "hook-secret", start_update(&token, 888)).await;
    assert!(is_expired(&reply), "claimed by another user: {reply}");
    // 777 opens it again: only the newest button works, and only for 777.
    let right = open_link(&e, &token, 777).await;
    for (data, from) in [
        (&old_button, 777),
        (&right, 888),
        (&json!(format!("login:guess:{number}")), 777),
    ] {
        let (_, reply) = webhook(&e.app, "hook-secret", press(data, from)).await;
        assert!(is_expired(&reply), "{data} by {from}: {reply}");
    }
    let (_, v, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(v["status"], "pending");
    // A button that is not ours is acknowledged and nothing else.
    let (st, reply) = webhook(&e.app, "hook-secret", press(&json!("other:1"), 777)).await;
    assert_eq!((st, reply), (StatusCode::OK, Value::Null));

    let (_, reply) = webhook(&e.app, "hook-secret", press(&right, 777)).await;
    assert_eq!(reply["method"], "editMessageText", "{reply}");
    assert_eq!(
        (&reply["chat_id"], &reply["message_id"]),
        (&json!(777), &json!(9))
    );
    assert!(reply["text"].as_str().unwrap_or("").contains("تأیید شد"));
    let (_, reply) = webhook(&e.app, "hook-secret", press(&right, 777)).await;
    let text = reply["text"].as_str().unwrap_or("");
    assert!(
        text.contains("تأیید شد"),
        "Telegram repeated the update: {reply}"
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
    let button = open_link(&e, &t2, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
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
    // One link event for the one new account: ids only, no Telegram id.
    let events: Vec<kit_db::sqlx::types::JsonValue> = kit_db::sqlx::query_scalar(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = 'auth.telegram_linked'",
    )
    .fetch_all(e.auth.db().pool())
    .await
    .expect("events");
    assert_eq!(events, [json!({"user_id": me["user"]["id"]})]);
}

/// Signs `c` in with the phone's OTP; clears rate limits first so one test can sign in often.
async fn sign_in(e: &Env, c: &mut Client, phone: &str, intl: &str, ua: &str) -> Value {
    kit_db::sqlx::query("DELETE FROM auth.rate_limits")
        .execute(e.db.db().pool())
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
        self.absorb(path, &resp);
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

    // A session past its longest life signs nobody in, so it is ended but not counted.
    kit_db::sqlx::query(
        "INSERT INTO auth.sessions (id, token_hash, user_id, kind, created_at, expires_at)
         SELECT gen_random_uuid(), 'old', user_id, kind, now() - interval '100 days', now() + interval '1 day'
           FROM auth.sessions WHERE id = $1::uuid",
    )
    .bind(&laptop_id)
    .execute(e.auth.db().pool())
    .await
    .expect("old session");
    kit_db::sqlx::query(
        "INSERT INTO auth.member_devices (token_hash, user_id, expires_at)
         SELECT 'device', user_id, now() + interval '1 day' FROM auth.sessions WHERE id = $1::uuid",
    )
    .bind(&laptop_id)
    .execute(e.auth.db().pool())
    .await
    .expect("trusted browser");
    // "Sign out everywhere else" ends the tablet but neither this phone nor the other user.
    let (st, v, _) = phone
        .call(&e.app, "POST", "/api/v1/me/sessions/revoke-others", None)
        .await;
    assert_eq!((st, v["revoked"].as_u64()), (StatusCode::OK, Some(1)));
    let trusted: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.member_devices")
        .fetch_one(e.auth.db().pool())
        .await
        .expect("count");
    assert_eq!(trusted, 0, "no browser is trusted any more");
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
        (json!({"display_name": "a\u{200f}b"}), "display_name"),
        (json!({"display_name": "\u{200b}"}), "display_name"),
        (json!({"display_name": "\u{200c}\u{200d}"}), "display_name"),
        (json!({"display_name": "\u{fe0f}"}), "display_name"),
        (json!({"display_name": "a\u{17b4}"}), "display_name"),
        (json!({"display_name": "a\u{e0041}"}), "display_name"),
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
    let pool = e.db.db().pool();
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

// ------------------------------------------------------------------ contact change

const OLD_PHONE: &str = "09121234567";
const OLD_INTL: &str = "+989121234567";

async fn clear_limits(e: &Env) {
    kit_db::sqlx::query("DELETE FROM auth.rate_limits")
        .execute(e.db.db().pool())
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
    .fetch_all(e.db.db().pool())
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
    .fetch_all(e.db.db().pool())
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
            .fetch_one(e.db.db().pool())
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
    .fetch_one(e.db.db().pool())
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
    assert_eq!(events.len(), 1);
    assert_eq!(
        (&events[0]["user_id"], &events[0]["kind"]),
        (&json!(user), &json!("phone"))
    );
    assert!(events[0]["notice_id"].is_string());
    assert_eq!(events[0].as_object().map(serde_json::Map::len), Some(3));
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
    .fetch_all(e.db.db().pool())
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
    .fetch_one(e.db.db().pool())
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
    let mut conn = e.db.db().pool().acquire().await.expect("conn");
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
    .fetch_one(e.db.db().pool())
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
            v["error"]["fields"]["avatar_media_id"][0],
            json!(kit_http::i18n::lookup(
                "field_invalid",
                kit_http::i18n::Locale::Fa
            )),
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
    let typed: mod_auth::OtpIdentifier =
        serde_json::from_value(json!({"phone": OLD_PHONE})).expect("phone");
    let parsed = Identifier::Phone(OLD_INTL.into());
    let shown = format!("{typed:?} {parsed:?}");
    assert!(
        !shown.contains(OLD_PHONE) && !shown.contains(OLD_INTL),
        "{shown}"
    );
    // Policies that would accept an empty or guessable code.
    for (length, ttl_seconds, max_attempts, ok) in [
        (0, 120, 5, false),
        (3, 120, 5, false),
        (6, 0, 5, false),
        (6, 120, 0, false),
        (4, 1, 1, true),
    ] {
        let mut cfg = cfg.clone();
        cfg.otp = OtpPolicy {
            length,
            ttl_seconds,
            max_attempts,
            ..OtpPolicy::default()
        };
        let built = Auth::new(e.auth.db().clone(), cfg, e.sender.clone());
        assert_eq!(built.is_ok(), ok, "{length} {ttl_seconds} {max_attempts}");
    }
    if let Some(t) = cfg.telegram.as_mut() {
        t.webhook_secret.clear();
    }
    assert!(Auth::new(e.auth.db().clone(), cfg, e.sender.clone()).is_err());
}

// ------------------------------------------------------------------ Telegram confirmation

/// Starts a Telegram sign-in in a new browser; the browser, the token and the status path.
async fn telegram_login(e: &Env) -> (Client, String, String) {
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let (st, started, _) = c
        .call(&e.app, "POST", "/api/v1/auth/telegram/start", None)
        .await;
    assert_eq!(st, StatusCode::OK, "{started}");
    let token = started["token"].as_str().expect("token").to_owned();
    let status = format!("/api/v1/auth/telegram/status?token={token}");
    (c, token, status)
}

#[tokio::test]
async fn the_bot_warns_before_the_sign_in_in_the_senders_language() {
    let e = env().await;
    for (lang, warning, done) in [
        ("en", "do not confirm", "Sign-in confirmed"),
        ("ar", "فلا تؤكد", "تم تأكيد الدخول"),
        ("fa", "تأیید نکنید", "ورود تأیید شد"),
    ] {
        let (_, token, _) = telegram_login(&e).await;
        let mut update = start_update(&token, 777);
        update["message"]["from"]["language_code"] = json!(lang);
        let (_, reply) = webhook(&e.app, "hook-secret", update).await;
        assert!(
            reply["text"].as_str().unwrap_or("").contains(warning),
            "{reply}"
        );
        let right = button(&reply, &shown_number(&e).await);
        // A message too old to edit: the answer is a notification.
        let mut update = press(&right, 777);
        update["callback_query"]["from"]["language_code"] = json!(lang);
        update["callback_query"]["message"] = Value::Null;
        let (_, reply) = webhook(&e.app, "hook-secret", update).await;
        assert_eq!(reply["method"], "answerCallbackQuery");
        assert_eq!(reply["callback_query_id"], "q1");
        assert!(
            reply["text"].as_str().unwrap_or("").contains(done),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn a_wrong_number_or_not_me_ends_the_telegram_login() {
    let e = env().await;
    for wrong in [true, false] {
        let (mut c, token, status) = telegram_login(&e).await;
        let (_, reply) = webhook(&e.app, "hook-secret", start_update(&token, 777)).await;
        let number = shown_number(&e).await;
        let keys = &reply["reply_markup"]["inline_keyboard"];
        let pressed = if wrong {
            keys[0]
                .as_array()
                .into_iter()
                .flatten()
                .find(|b| b["text"] != number.as_str())
                .map(|b| b["callback_data"].clone())
                .expect("another number")
        } else {
            keys[1][0]["callback_data"].clone()
        };
        let (_, answer) = webhook(&e.app, "hook-secret", press(&pressed, 777)).await;
        assert!(
            answer["text"].as_str().unwrap_or("").contains("لغو شد"),
            "{answer}"
        );
        // Neither the right button nor the link works after that.
        let right = button(&reply, &number);
        webhook(&e.app, "hook-secret", press(&right, 777)).await;
        let (_, again) = webhook(&e.app, "hook-secret", start_update(&token, 777)).await;
        assert!(again["reply_markup"].is_null(), "{again}");
        let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
        assert_eq!(
            (st, v["error"]["code"].as_str()),
            (StatusCode::GONE, Some("telegram_login_expired"))
        );
        assert!(!c.cookies.contains_key("sessionid"));
    }
}

#[tokio::test]
async fn a_host_that_never_delivers_button_presses_lets_nobody_in() {
    let e = env().await;
    let (mut c, token, status) = telegram_login(&e).await;
    // `/start` arrives, more than once; the press of the button never does.
    for _ in 0..3 {
        open_link(&e, &token, 777).await;
        let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
        assert_eq!(
            (st, v["status"].as_str()),
            (StatusCode::OK, Some("pending"))
        );
    }
    kit_db::sqlx::query("UPDATE auth.telegram_logins SET expires_at = now() - interval '1 second'")
        .execute(e.auth.db().pool())
        .await
        .expect("expire");
    let (_, reply) = webhook(&e.app, "hook-secret", start_update(&token, 777)).await;
    assert!(reply["reply_markup"].is_null(), "no button after expiry");
    let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::GONE, Some("telegram_login_expired"))
    );
    assert!(!c.cookies.contains_key("sessionid"));
    let rows: (i64, i64) = kit_db::sqlx::query_as(
        "SELECT (SELECT count(*) FROM auth.sessions), (SELECT count(*) FROM auth.users)",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("counts");
    assert_eq!(rows, (0, 0));
}

#[tokio::test]
async fn a_malformed_query_or_path_answers_with_the_error_envelope() {
    let (e, mut c, _) = customer(None).await;
    for path in [
        "/api/v1/auth/telegram/status",
        "/api/v1/auth/google/callback?state=a&state=b",
    ] {
        let (st, v, _) = c.call(&e.app, "GET", path, None).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert_eq!(v["error"]["code"], "validation_failed", "{path}");
        assert!(v["error"]["fields"]["query"].is_array(), "{path}: {v}");
    }
    for id in ["not-an-id", "%FF"] {
        let path = format!("/api/v1/me/sessions/{id}");
        let (st, v, _) = c.call(&e.app, "DELETE", &path, None).await;
        assert_eq!(
            (st, v["error"]["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found")),
            "{id}"
        );
    }
}

#[tokio::test]
async fn a_confirmed_telegram_login_that_was_not_collected_expires() {
    let e = env().await;
    let (mut c, token, status) = telegram_login(&e).await;
    let button = open_link(&e, &token, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
    kit_db::sqlx::query("UPDATE auth.telegram_logins SET expires_at = now() - interval '1 second'")
        .execute(e.auth.db().pool())
        .await
        .expect("expire");
    let (st, v, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::GONE, Some("telegram_login_expired"))
    );
    assert!(!c.cookies.contains_key("sessionid"));
}

/// The owner confirmed a stranger's sign-in, notices it and signs the others out before the
/// stranger's browser asks.
#[tokio::test]
async fn signing_the_others_out_forgets_a_confirmed_telegram_login() {
    let e = env().await;
    let (mut own, token, status) = telegram_login(&e).await;
    let button = open_link(&e, &token, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
    let (st, v, _) = own.call(&e.app, "GET", &status, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(own.cookies.contains_key("sessionid"));

    let (mut stranger, token, status) = telegram_login(&e).await;
    let button = open_link(&e, &token, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
    let path = "/api/v1/me/sessions/revoke-others";
    let (st, v, _) = own.call(&e.app, "POST", path, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v, _) = stranger.call(&e.app, "GET", &status, None).await;
    assert!(st.is_client_error(), "{st} {v}");
    assert!(!stranger.cookies.contains_key("sessionid"));
}

#[tokio::test]
async fn two_first_sign_ins_of_one_person_at_once_share_an_account() {
    let e = env().await;
    let (mut a, token, a_status) = telegram_login(&e).await;
    let button = open_link(&e, &token, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
    let (mut b, token, b_status) = telegram_login(&e).await;
    let button = open_link(&e, &token, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
    let ((a_st, v, _), (b_st, w, _)) = tokio::join!(
        a.call(&e.app, "GET", &a_status, None),
        b.call(&e.app, "GET", &b_status, None)
    );
    assert_eq!((a_st, b_st), (StatusCode::OK, StatusCode::OK), "{v} {w}");
    let (users, sessions): (i64, i64) = kit_db::sqlx::query_as(
        "SELECT (SELECT count(*) FROM auth.users), (SELECT count(*) FROM auth.sessions)",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("counts");
    assert_eq!((users, sessions), (1, 2));
}

#[test]
fn every_declared_error_has_a_message() {
    kit_http::i18n::register(mod_auth::MESSAGES);
    let known = kit_http::i18n::registered_codes();
    for route in mod_auth::routes::<Auth>() {
        for e in route.errors {
            assert!(known.contains(&e.code), "{}: {}", route.path, e.code);
        }
    }
}

#[tokio::test]
async fn a_telegram_name_loses_control_and_direction_characters() {
    let e = env().await;
    let (mut c, token, status) = telegram_login(&e).await;
    let mut update = start_update(&token, 777);
    update["message"]["from"]["first_name"] = json!("\u{202E}Sa\u{0007}ra\u{2066}");
    let (_, reply) = webhook(&e.app, "hook-secret", update).await;
    let right = button(&reply, &shown_number(&e).await);
    webhook(&e.app, "hook-secret", press(&right, 777)).await;
    let (st, _, _) = c.call(&e.app, "GET", &status, None).await;
    assert_eq!(st, StatusCode::OK);
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(me["user"]["name"], "Sara K");
}

// ------------------------------------------------------------------ sessions and their sign-in

/// Makes every new session fail to be stored until [`allow_sessions`].
async fn refuse_sessions(e: &Env) {
    kit_db::sqlx::query("ALTER TABLE auth.sessions ADD CONSTRAINT refuse CHECK (false) NOT VALID")
        .execute(e.auth.db().pool())
        .await
        .expect("refuse");
}

async fn allow_sessions(e: &Env) {
    kit_db::sqlx::query("ALTER TABLE auth.sessions DROP CONSTRAINT refuse")
        .execute(e.auth.db().pool())
        .await
        .expect("allow");
}

#[tokio::test]
async fn a_sign_in_whose_session_cannot_be_stored_uses_nothing_up() {
    let e = env().await;
    // One-time code.
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    c.call(
        &e.app,
        "POST",
        "/api/v1/auth/otp/request",
        Some(json!({"phone": OLD_PHONE})),
    )
    .await;
    let body =
        json!({"phone": OLD_PHONE, "code": code_for(&e, Identifier::Phone(OLD_INTL.into()))});
    // Telegram.
    let (mut t, token, status) = telegram_login(&e).await;
    let button = open_link(&e, &token, 777).await;
    webhook(&e.app, "hook-secret", press(&button, 777)).await;
    // Staff.
    let (mut s, created) = staff_client(&e).await;
    let (_, ch) = staff_login(&e, &mut s, "correct horse battery").await;
    let totp = json!({"challenge": ch["challenge"], "code": totp_now(&created.otpauth_uri)});

    for expected in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::OK] {
        if expected == StatusCode::OK {
            allow_sessions(&e).await;
        } else {
            refuse_sessions(&e).await;
        }
        let (st, v, _) = c
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/otp/verify",
                Some(body.clone()),
            )
            .await;
        assert_eq!(st, expected, "code: {v}");
        let (st, v, _) = t.call(&e.app, "GET", &status, None).await;
        assert_eq!(st, expected, "telegram: {v}");
        let (st, v, _) = s
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/staff/totp",
                Some(totp.clone()),
            )
            .await;
        assert_eq!(st, expected, "staff: {v}");
    }
}

#[tokio::test]
async fn a_session_ends_at_its_maximum_age_however_busy_it_is() {
    let (e, mut c, _) = customer(None).await;
    let age = async |days: i32| {
        kit_db::sqlx::query(
            "UPDATE auth.sessions SET created_at = now() - make_interval(days => $1),
                    last_seen_at = now() - interval '10 minutes'",
        )
        .bind(days)
        .execute(e.auth.db().pool())
        .await
        .expect("age");
    };
    // Near the end the sliding expiry stops at the maximum age.
    age(89).await;
    assert_eq!(
        c.call(&e.app, "GET", "/api/v1/me", None).await.0,
        StatusCode::OK
    );
    let capped: bool = kit_db::sqlx::query_scalar(
        "SELECT expires_at <= created_at + interval '90 days' FROM auth.sessions",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("expiry");
    assert!(capped);
    // Past it the session is refused although its expiry is in the future.
    age(91).await;
    assert_eq!(
        c.call(&e.app, "GET", "/api/v1/me", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    // Staff sessions live shorter.
    age(8).await;
    assert_eq!(
        c.call(&e.app, "GET", "/api/v1/me", None).await.0,
        StatusCode::OK
    );
    kit_db::sqlx::query("UPDATE auth.sessions SET kind = 'staff'")
        .execute(e.auth.db().pool())
        .await
        .expect("kind");
    assert_eq!(
        c.call(&e.app, "GET", "/api/v1/me", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let limits = mod_auth::SessionLimits {
        staff_max_days: 0,
        ..mod_auth::SessionLimits::default()
    };
    let fresh = Auth::new(
        e.auth.db().clone(),
        e.auth.config().clone(),
        e.sender.clone(),
    )
    .expect("auth");
    assert!(fresh.with_session_limits(limits).is_err());
}

// ------------------------------------------------------------------ one-time codes

#[tokio::test]
async fn a_new_code_request_leaves_the_earlier_code_valid_but_gives_no_extra_guesses() {
    let e = env().await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let id = || Identifier::Phone(OLD_INTL.into());
    let mut codes = Vec::new();
    let request = async |c: &mut Client| {
        clear_limits(&e).await;
        let (st, _, _) = c
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/otp/request",
                Some(json!({"phone": OLD_PHONE})),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        code_for(&e, id())
    };
    let verify = async |c: &mut Client, code: &str| {
        let (st, v, _) = c
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/otp/verify",
                Some(json!({"phone": OLD_PHONE, "code": code})),
            )
            .await;
        (st, v["error"]["code"].as_str().map(str::to_owned))
    };
    // Somebody else asks for a code right after the owner did.
    codes.push(request(&mut c).await);
    codes.push(request(&mut c).await);
    assert_eq!(verify(&mut c, &codes[0]).await.0, StatusCode::OK);
    // The sign-in used both up.
    assert_eq!(
        verify(&mut c, &codes[1]).await.1.as_deref(),
        Some("otp_expired")
    );

    // Wrong guesses count on every open code: five in total, not five each.
    let a = request(&mut c).await;
    let b = request(&mut c).await;
    let wrong = ["000000", "111111", "222222"]
        .into_iter()
        .find(|w| *w != a && *w != b)
        .expect("a wrong code");
    for _ in 0..5 {
        assert_eq!(
            verify(&mut c, wrong).await.1.as_deref(),
            Some("otp_invalid")
        );
    }
    for code in [&a, &b] {
        assert_eq!(verify(&mut c, code).await.1.as_deref(), Some("otp_expired"));
    }
}

// ------------------------------------------------------------------ contact change and the account

async fn change_phone(e: &Env, c: &mut Client, phone: &str) -> (StatusCode, Value) {
    let (st, v) = contact_otp(e, c, json!({"phone": phone})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let code = code_for(e, Identifier::Phone(phone.replacen('0', "+98", 1)));
    contact_verify(e, c, json!({"phone": phone}), &code).await
}

#[tokio::test]
async fn a_contact_change_ends_the_other_sessions_and_tells_the_old_email() {
    let (e, mut c, me) = customer(None).await;
    let user: kit_db::Uuid = me["user"]["id"]
        .as_str()
        .expect("id")
        .parse()
        .expect("uuid");
    let mut other = Client::default();
    sign_in(&e, &mut other, OLD_PHONE, OLD_INTL, "Safari").await;
    for email in ["old@example.com", "new@example.com"] {
        let (st, _) = contact_otp(&e, &mut c, json!({"email": email})).await;
        assert_eq!(st, StatusCode::OK);
        let code = code_for(&e, Identifier::Email(email.into()));
        let (st, v) = contact_verify(&e, &mut c, json!({"email": email}), &code).await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }
    let (st, _, _) = other.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "the other device is out");
    let (st, _, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK, "this one stays");
    assert_eq!(
        change_phone(&e, &mut c, "09351112233").await.0,
        StatusCode::OK
    );

    // First e-mail: nobody to tell. Then the old e-mail; after a phone change the e-mail on file.
    use ports::users::ContactNoticePort;
    let mut conn = e.auth.db().pool().acquire().await.expect("conn");
    let mut told = Vec::new();
    for event in contact_events(&e).await {
        let id = event["notice_id"]
            .as_str()
            .expect("notice")
            .parse()
            .expect("uuid");
        let notice = mod_auth::ContactNotices
            .pending(&mut conn, id, user)
            .await
            .expect("port")
            .expect("pending");
        told.push((notice.kind, notice.email));
        assert!(!event.to_string().contains("example.com"));
    }
    let of = |kind: &str, email: Option<&str>| (kind.to_owned(), email.map(str::to_owned));
    assert_eq!(
        told,
        vec![
            of("email", None),
            of("email", Some("old@example.com")),
            of("phone", Some("new@example.com")),
        ]
    );
}

#[tokio::test]
async fn a_staff_account_cannot_change_contacts_from_a_customer_session() {
    let e = env().await;
    staff_client(&e).await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let email = json!({"email": "boss@example.com"});
    c.call(
        &e.app,
        "POST",
        "/api/v1/auth/otp/request",
        Some(email.clone()),
    )
    .await;
    let mut body = email;
    body["code"] = json!(code_for(&e, Identifier::Email("boss@example.com".into())));
    let (st, me, _) = c
        .call(&e.app, "POST", "/api/v1/auth/otp/verify", Some(body))
        .await;
    assert_eq!(
        (st, &me["session_kind"]),
        (StatusCode::OK, &json!("customer"))
    );
    let refused = (
        StatusCode::FORBIDDEN,
        Some("customer_session_required".to_owned()),
    );
    let (st, v) = contact_otp(&e, &mut c, json!({"email": "x@example.com"})).await;
    let code = |v: &Value| v["error"]["code"].as_str().map(str::to_owned);
    assert_eq!((st, code(&v)), refused);
    let (st, v) = contact_verify(&e, &mut c, json!({"email": "x@example.com"}), "123456").await;
    assert_eq!((st, code(&v)), refused);
}

/// Sends two contact verifications at once while another transaction holds the old identity, so
/// both are inside their transaction before either can write.
async fn race(
    e: &Env,
    (a, body_a): (&mut Client, Value),
    (b, body_b): (&mut Client, Value),
) -> [StatusCode; 2] {
    clear_limits(e).await;
    let mut hold = e.auth.db().pool().begin().await.expect("tx");
    kit_db::sqlx::query("SELECT 1 FROM auth.identities FOR UPDATE")
        .execute(&mut *hold)
        .await
        .expect("hold");
    let path = "/api/v1/me/contact/verify";
    let (x, y, ()) = tokio::join!(
        a.call(&e.app, "POST", path, Some(body_a)),
        b.call(&e.app, "POST", path, Some(body_b)),
        async {
            e.db.wait_for_locks(2).await;
            hold.commit().await.expect("release");
        }
    );
    [x.0, y.0]
}

async fn phone_code(e: &Env, c: &mut Client, phone: &str) -> Value {
    let (st, v) = contact_otp(e, c, json!({"phone": phone})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let code = code_for(e, Identifier::Phone(phone.replacen('0', "+98", 1)));
    json!({"phone": phone, "code": code})
}

#[tokio::test]
async fn two_concurrent_contact_changes_run_one_after_the_other() {
    let (e, mut c, me) = customer(None).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();
    let a = phone_code(&e, &mut c, "09351112233").await;
    let b = phone_code(&e, &mut c, "09361112233").await;
    // The same session twice: both succeed, and one phone is left, not two.
    let mut c2 = Client {
        cookies: c.cookies.clone(),
        ip: None,
    };
    assert_eq!(
        race(&e, (&mut c, a), (&mut c2, b)).await,
        [StatusCode::OK; 2]
    );
    let left = identities_of(&e, &user).await;
    assert_eq!(left.len(), 1, "{left:?}");

    // Two sessions: the first change ends the other session, whose change then does nothing.
    let phone = left[0].1.clone();
    let mut other = Client::default();
    sign_in(
        &e,
        &mut other,
        &phone.replacen("+98", "0", 1),
        &phone,
        "Safari",
    )
    .await;
    let a = phone_code(&e, &mut c, "09371112233").await;
    let b = phone_code(&e, &mut other, "09381112233").await;
    let mut got = race(&e, (&mut c, a), (&mut other, b)).await;
    got.sort();
    assert_eq!(got, [StatusCode::OK, StatusCode::UNAUTHORIZED]);
    assert_eq!(identities_of(&e, &user).await.len(), 1);
}

// ------------------------------------------------------------------ guessing and lockout

#[tokio::test]
async fn wrong_passwords_from_one_network_do_not_lock_the_owner_out() {
    let e = env().await;
    let (mut attacker, _) = staff_client(&e).await;
    attacker.ip = Some("203.0.113.7".into());
    for _ in 0..10 {
        assert_eq!(
            staff_login(&e, &mut attacker, "wrong password!").await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    // The network is throttled as a whole; the owner elsewhere signs in.
    attacker.ip = Some("203.0.113.99".into());
    assert_eq!(
        staff_login(&e, &mut attacker, "wrong password!").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut owner = Client {
        cookies: attacker.cookies.clone(),
        ip: Some("198.51.100.1".into()),
    };
    let (st, v) = staff_login(&e, &mut owner, "correct horse battery").await;
    assert_eq!(st, StatusCode::OK, "{v}");

    // Over many networks the ceiling of the e-mail still holds.
    // The window must not end on a machine that slept or was busy for that long.
    kit_db::sqlx::query("UPDATE auth.rate_limits SET window_start = now() + interval '1 day'")
        .execute(e.auth.db().pool())
        .await
        .expect("hold the windows open");
    let mut last = StatusCode::OK;
    for net in 0..100 {
        attacker.ip = Some(format!("192.0.{net}.1"));
        last = staff_login(&e, &mut attacker, "wrong password!").await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);

    // No key tells an address or an e-mail.
    let keys: Vec<String> = kit_db::sqlx::query_scalar("SELECT key FROM auth.rate_limits")
        .fetch_all(e.auth.db().pool())
        .await
        .expect("keys");
    assert!(keys.len() > 100);
    for k in &keys {
        assert!(
            !k.contains("203.0") && !k.contains("192.0") && !k.contains('@'),
            "{k}"
        );
    }
}

#[tokio::test]
async fn failed_second_factors_are_limited_per_account_over_sign_ins_and_networks() {
    let e = env().await;
    let (mut c, created) = staff_client(&e).await;
    let totp = async |c: &mut Client, challenge: &Value, code: &str| {
        let (st, v, _) = c
            .call(
                &e.app,
                "POST",
                "/api/v1/auth/staff/totp",
                Some(json!({"challenge": challenge, "code": code})),
            )
            .await;
        (st, v["error"]["code"].as_str().map(str::to_owned))
    };
    // Without the password nobody adds to the count.
    for _ in 0..30 {
        let (_, code) = totp(&mut c, &json!("made-up"), "000000").await;
        assert_eq!(code.as_deref(), Some("challenge_expired"));
    }
    for round in 0..4 {
        c.ip = Some(format!("198.51.{round}.1"));
        let (st, ch) = staff_login(&e, &mut c, "correct horse battery").await;
        assert_eq!(st, StatusCode::OK);
        for _ in 0..5 {
            let (_, code) = totp(&mut c, &ch["challenge"], "000000").await;
            assert_eq!(code.as_deref(), Some("totp_invalid"));
        }
    }
    let events = async || -> Vec<Value> {
        kit_db::sqlx::query_scalar("SELECT payload FROM kit_jobs.jobs WHERE kind = $1")
            .bind(mod_auth::SECOND_FACTOR_LOCKED)
            .fetch_all(e.auth.db().pool())
            .await
            .expect("events")
    };
    let locked = events().await;
    assert_eq!(locked, [json!({"user_id": created.user_id})]);
    c.ip = Some("198.51.100.1".into());
    let (_, ch) = staff_login(&e, &mut c, "correct horse battery").await;
    let good = totp_now(&created.otpauth_uri);
    let (st, code) = totp(&mut c, &ch["challenge"], &good).await;
    assert_eq!(
        (st, code.as_deref()),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
    );
    assert_eq!(events().await.len(), 1, "a refused try is no new lock");
    // A sign-in of the owner gives nobody new tries.
    let one_left = "UPDATE auth.rate_limits SET count = 19 WHERE key LIKE 'staff-2fa:%'";
    kit_db::sqlx::query(one_left)
        .execute(e.auth.db().pool())
        .await
        .expect("count");
    let (st, _) = totp(&mut c, &ch["challenge"], &good).await;
    assert_eq!(st, StatusCode::OK);
    let (_, ch) = staff_login(&e, &mut c, "correct horse battery").await;
    totp(&mut c, &ch["challenge"], "000000").await;
    let (st, _) = totp(&mut c, &ch["challenge"], "000000").await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_last_step = 0")
        .execute(e.auth.db().pool())
        .await
        .expect("step");
    let good = totp_now(&created.otpauth_uri);
    // The operator clears it.
    let r = mod_auth::unlock_staff(&e.auth, "boss@example.com", false)
        .await
        .expect("unlock");
    assert!(r.throttle_cleared);
    let (st, _) = totp(&mut c, &ch["challenge"], &good).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn a_totp_secret_sealed_the_old_way_works_and_is_sealed_again() {
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::Aead};
    let e = env().await;
    let (mut c, created) = staff_client(&e).await;
    // nonce || ciphertext under the raw server key: what rows held before.
    let secret = base32_decode(&created.otpauth_uri);
    let nonce = [3u8; 12];
    let mut old = nonce.to_vec();
    old.extend(
        ChaCha20Poly1305::new((&e.auth.config().server_key).into())
            .encrypt((&nonce).into(), secret.as_slice())
            .expect("seal"),
    );
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_sealed = $1")
        .bind(&old)
        .execute(e.auth.db().pool())
        .await
        .expect("old value");
    let (_, ch) = staff_login(&e, &mut c, "correct horse battery").await;
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": ch["challenge"], "code": totp_now(&created.otpauth_uri)})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let sealed: Vec<u8> =
        kit_db::sqlx::query_scalar("SELECT totp_sealed FROM auth.staff_credentials")
            .fetch_one(e.auth.db().pool())
            .await
            .expect("sealed");
    assert!(sealed.starts_with(b"v2:"));

    // The new form still signs in.
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_last_step = 0")
        .execute(e.auth.db().pool())
        .await
        .expect("step");
    let (_, ch) = staff_login(&e, &mut c, "correct horse battery").await;
    let (st, v, _) = c
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": ch["challenge"], "code": totp_now(&created.otpauth_uri)})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

// ------------------------------------------------------------------ housekeeping

#[tokio::test]
async fn housekeeping_deletes_only_dead_rows() {
    let (e, mut c, me) = customer(None).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();
    // Each statement adds one dead row and one that must stay.
    let rows = [
        "INSERT INTO auth.otp_challenges (id, kind, value, code_hash, expires_at)
         SELECT gen_random_uuid(), 'phone', 'prune', '\\x00', now() + d
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "INSERT INTO auth.telegram_logins (id, token_hash, browser_hash, expires_at)
         SELECT gen_random_uuid(), d::text::bytea, '\\x00', now() + d
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "INSERT INTO auth.google_logins (id, state_hash, browser_hash, nonce_hash, verifier_sealed, purpose, expires_at)
         SELECT gen_random_uuid(), d::text::bytea, '\\x00', '\\x00', '\\x00', 'login', now() + d
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "INSERT INTO auth.staff_challenges (token_hash, user_id, expires_at)
         SELECT d::text::bytea, (SELECT id FROM auth.users LIMIT 1), now() + d
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "INSERT INTO auth.webauthn_challenges (token_hash, user_id, purpose, staff_challenge_hash, state, expires_at)
         SELECT d::text::bytea, (SELECT id FROM auth.users LIMIT 1), 'login', '\\x00', '{}', now() + d
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "INSERT INTO auth.member_challenges (token_hash, user_id, expires_at, throttle_keys)
         SELECT d::text::bytea, (SELECT id FROM auth.users LIMIT 1), now() + d, '{}'
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "INSERT INTO auth.member_devices (token_hash, user_id, expires_at)
         SELECT d::text::bytea, (SELECT id FROM auth.users LIMIT 1), now() + d
           FROM unnest(ARRAY['-2 days', '-1 hour']::interval[]) d",
        "WITH u AS (INSERT INTO auth.users (id) SELECT gen_random_uuid() FROM generate_series(1, 2) RETURNING id)
         INSERT INTO auth.member_password_resets (user_id, requested_at, expires_at)
         SELECT id, now(), now() - row_number() OVER () * interval '23 hours' FROM u",
        "INSERT INTO auth.rate_limits (key, window_start, count)
         VALUES ('prune-old', now() - interval '8 days', 1), ('prune-new', now() - interval '6 days', 1)",
        "INSERT INTO auth.contact_notices (id, user_id, kind, email, created_at)
         SELECT gen_random_uuid(), (SELECT id FROM auth.users LIMIT 1), 'email', 'a@example.com', now() + d
           FROM unnest(ARRAY['-31 days', '-29 days']::interval[]) d",
        "INSERT INTO auth.sessions (id, token_hash, user_id, kind, last_seen_at, expires_at)
         SELECT gen_random_uuid(), d::text::bytea, (SELECT id FROM auth.users LIMIT 1), 'customer', now() + d, now() + d
           FROM unnest(ARRAY['-91 days', '-89 days']::interval[]) d",
    ];
    for sql in rows {
        kit_db::sqlx::query(sql)
            .execute(e.auth.db().pool())
            .await
            .expect(sql);
    }
    // More dead rows than one batch.
    kit_db::sqlx::query(
        "INSERT INTO auth.otp_challenges (id, kind, value, code_hash, expires_at)
         SELECT gen_random_uuid(), 'phone', 'bulk', '\\x00', now() - interval '3 days'
           FROM generate_series(1, 1500)",
    )
    .execute(e.auth.db().pool())
    .await
    .expect("bulk");
    // Somebody who has been away for a year keeps the session that says when.
    kit_db::sqlx::raw_sql(
        "WITH u AS (INSERT INTO auth.users (id) VALUES (gen_random_uuid()) RETURNING id)
         INSERT INTO auth.sessions (id, token_hash, user_id, kind, last_seen_at, expires_at)
         SELECT gen_random_uuid(), 'away', id, 'customer', now() - interval '1 year', now() - interval '11 months'
           FROM u",
    )
    .execute(e.auth.db().pool())
    .await
    .expect("away");
    // So does a staff member who has only used the shop since: the staff list shows the last sign-in.
    kit_db::sqlx::raw_sql(
        "WITH u AS (INSERT INTO auth.users (id) VALUES (gen_random_uuid()) RETURNING id)
         INSERT INTO auth.sessions (id, token_hash, user_id, kind, last_seen_at, expires_at)
         SELECT gen_random_uuid(), k::text::bytea, id, k, now() - age, now() - age
           FROM u, (VALUES ('staff', interval '1 year'), ('customer', interval '1 day')) s (k, age)",
    )
    .execute(e.auth.db().pool())
    .await
    .expect("staff");

    let got = mod_auth::prune(&e.auth).await.expect("prune");
    assert_eq!(
        got,
        mod_auth::Pruned {
            otp_codes: 1501,
            telegram_logins: 1,
            google_logins: 1,
            staff_challenges: 1,
            member_challenges: 1,
            member_password_resets: 1,
            member_devices: 1,
            passkey_ceremonies: 1,
            sessions: 1,
            rate_limits: 1,
            notice_addresses: 1,
        }
    );
    assert_eq!(
        mod_auth::prune(&e.auth).await.expect("again"),
        mod_auth::Pruned::default()
    );
    let (st, again, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(again["user"]["id"], json!(user));
}

/// Signs in while `change` is written but not committed, so the sign-in still reads the old row and
/// waits for it afterwards; commits then. No sign-in may open.
async fn refused_after_a_change_during_the_sign_in(change: &'static str) {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let mut hold = e.auth.db().pool().begin().await.expect("tx");
    for sql in ["SELECT 1 FROM auth.users WHERE id = $1 FOR UPDATE", change] {
        kit_db::sqlx::query(sql)
            .bind(staff.user_id)
            .execute(&mut *hold)
            .await
            .expect("hold");
    }
    let mut login = Box::pin(staff_login(&e, &mut c, "correct horse battery"));
    // Released only once the sign-in waits for the row: the hash can take long on a busy machine.
    let waiting = async {
        loop {
            let n: i64 = kit_db::sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(e.auth.db().pool())
            .await
            .expect("activity");
            if n > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        r = &mut login => panic!("answered before the change was committed: {r:?}"),
        () = waiting => {}
    }
    hold.commit().await.expect("release");
    let (st, v) = login.await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"]["code"], "credentials_invalid");
    let open: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.staff_challenges")
        .fetch_one(e.auth.db().pool())
        .await
        .expect("count");
    assert_eq!(open, 0);
}

#[tokio::test]
async fn a_password_replaced_during_the_sign_in_does_not_open_it() {
    refused_after_a_change_during_the_sign_in(
        "UPDATE auth.staff_credentials SET password_hash = 'another' WHERE user_id = $1",
    )
    .await;
}

#[tokio::test]
async fn an_email_replaced_during_the_sign_in_does_not_open_it() {
    refused_after_a_change_during_the_sign_in(
        "UPDATE auth.staff_credentials SET email = 'new@example.com' WHERE user_id = $1",
    )
    .await;
}

#[tokio::test]
async fn a_stranger_cannot_use_up_the_codes_or_the_guesses_of_a_phone_number() {
    let e = env().await;
    let mut owner = Client {
        ip: Some("198.51.100.1".into()),
        ..Client::default()
    };
    owner
        .call(&e.app, "GET", "/api/v1/public/config", None)
        .await;
    let mut stranger = Client {
        cookies: owner.cookies.clone(),
        ip: Some("203.0.113.7".into()),
    };
    let request = async |c: &mut Client| {
        // The wait between two requests is not what this test is about.
        kit_db::sqlx::query("DELETE FROM auth.rate_limits WHERE key LIKE 'otp-cool:%'")
            .execute(e.auth.db().pool())
            .await
            .expect("cooldown");
        let body = json!({"phone": OLD_PHONE});
        c.call(&e.app, "POST", "/api/v1/auth/otp/request", Some(body))
            .await
            .0
    };
    let verify = async |c: &mut Client, code: &str| {
        let body = json!({"phone": OLD_PHONE, "code": code});
        let (st, v, _) = c
            .call(&e.app, "POST", "/api/v1/auth/otp/verify", Some(body))
            .await;
        (st, v["error"]["code"].as_str().map(str::to_owned))
    };
    for _ in 0..6 {
        assert_eq!(request(&mut stranger).await, StatusCode::OK);
    }
    // Refused requests do not count towards the ceiling over all networks either.
    for _ in 0..20 {
        assert_eq!(request(&mut stranger).await, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(request(&mut owner).await, StatusCode::OK);
    let code = code_for(&e, Identifier::Phone(OLD_INTL.into()));

    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..5 {
        assert_eq!(
            verify(&mut stranger, wrong).await.1.as_deref(),
            Some("otp_invalid")
        );
    }
    // The stranger is out of guesses, for the right code too; the owner is not.
    assert_eq!(
        verify(&mut stranger, &code).await.1.as_deref(),
        Some("otp_expired")
    );
    assert_eq!(verify(&mut owner, &code).await.0, StatusCode::OK);

    // From many networks together the ceiling holds.
    let mut last = StatusCode::OK;
    for net in 0..18 {
        stranger.ip = Some(format!("192.0.{net}.1"));
        last = request(&mut stranger).await;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn one_stranger_cannot_fill_the_daily_limit_on_wrong_codes() {
    let e = env().await;
    let at = |ip: &str| Client {
        ip: Some(ip.into()),
        ..Client::default()
    };
    let (mut stranger, mut owner) = (at("203.0.113.7"), at("198.51.100.1"));
    for c in [&mut stranger, &mut owner] {
        c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    }
    let mut refused = 0;
    for _ in 0..6 {
        assert_eq!(
            request_code(&e, &mut stranger, OLD_PHONE).await,
            StatusCode::OK
        );
        let code = code_for(&e, Identifier::Phone(OLD_INTL.into()));
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..5 {
            let st = verify_code(&e, &mut stranger, wrong).await;
            refused += u32::from(st == StatusCode::TOO_MANY_REQUESTS);
        }
        // As if the code had expired before the next one was asked for.
        kit_db::sqlx::query("UPDATE auth.otp_challenges SET expires_at = now()")
            .execute(e.auth.db().pool())
            .await
            .expect("expire");
    }
    assert_eq!(refused, 20, "ten wrong codes a day from one network");
    assert_eq!(
        request_code(&e, &mut owner, OLD_PHONE).await,
        StatusCode::OK
    );
    let code = code_for(&e, Identifier::Phone(OLD_INTL.into()));
    assert_eq!(verify_code(&e, &mut owner, &code).await, StatusCode::OK);
}

#[tokio::test]
async fn a_wrong_code_counts_for_every_open_code_it_was_compared_with() {
    let e = env().await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    for _ in 0..3 {
        assert_eq!(request_code(&e, &mut c, OLD_PHONE).await, StatusCode::OK);
    }
    // Longer than a code: equal to none of the three.
    verify_code(&e, &mut c, "0000000").await;
    let counted: Vec<i32> = kit_db::sqlx::query_scalar(
        "SELECT count FROM auth.rate_limits WHERE key LIKE 'otp-guess%' ORDER BY count",
    )
    .fetch_all(e.auth.db().pool())
    .await
    .expect("counters");
    assert_eq!(counted, [1, 3]);
}

async fn request_code(e: &Env, c: &mut Client, phone: &str) -> StatusCode {
    kit_db::sqlx::query("DELETE FROM auth.rate_limits WHERE key LIKE 'otp-cool:%'")
        .execute(e.auth.db().pool())
        .await
        .expect("cooldown");
    let body = json!({"phone": phone});
    c.call(&e.app, "POST", "/api/v1/auth/otp/request", Some(body))
        .await
        .0
}

async fn verify_code(e: &Env, c: &mut Client, code: &str) -> StatusCode {
    let body = json!({"phone": OLD_PHONE, "code": code});
    c.call(&e.app, "POST", "/api/v1/auth/otp/verify", Some(body))
        .await
        .0
}

/// Fills the counters whose key starts with `prefix`, as many requests would.
async fn fill(e: &Env, prefix: &str, count: i32) {
    let n =
        kit_db::sqlx::query("UPDATE auth.rate_limits SET count = $2 WHERE starts_with(key, $1)")
            .bind(prefix)
            .bind(count)
            .execute(e.auth.db().pool())
            .await
            .expect("fill")
            .rows_affected();
    assert!(n > 0, "no counter {prefix}");
}

#[tokio::test]
async fn wrong_codes_are_limited_over_all_codes_but_not_for_a_network_the_owner_uses() {
    let e = env().await;
    let mut owner = Client {
        ip: Some("198.51.100.1".into()),
        ..Client::default()
    };
    sign_in(&e, &mut owner, OLD_PHONE, OLD_INTL, "Chrome").await;
    clear_limits(&e).await;
    let mut stranger = Client {
        cookies: BTreeMap::from([("csrftoken".into(), owner.cookies["csrftoken"].clone())]),
        ip: Some("203.0.113.7".into()),
    };
    assert_eq!(
        request_code(&e, &mut stranger, OLD_PHONE).await,
        StatusCode::OK
    );
    let code = code_for(&e, Identifier::Phone(OLD_INTL.into()));
    let wrong = if code == "000000" { "111111" } else { "000000" };
    assert_eq!(
        verify_code(&e, &mut stranger, wrong).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    fill(&e, "otp-guess:", 100).await;
    // Every request over all networks is used up as well.
    fill(&e, "otp-id:", 1000).await;

    // The right code does not help, not even a fresh one from another network.
    assert_eq!(
        verify_code(&e, &mut stranger, &code).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    stranger.ip = Some("192.0.2.1".into());
    assert_eq!(
        verify_code(&e, &mut stranger, &code).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        request_code(&e, &mut stranger, OLD_PHONE).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The owner, where they have signed in before, notices nothing.
    owner.cookies.remove("sessionid");
    owner.ip = Some("198.51.100.77".into());
    assert_eq!(
        request_code(&e, &mut owner, OLD_PHONE).await,
        StatusCode::OK
    );
    let code = code_for(&e, Identifier::Phone(OLD_INTL.into()));
    assert_eq!(verify_code(&e, &mut owner, &code).await, StatusCode::OK);
}

#[tokio::test]
async fn one_ipv6_network_cannot_ask_for_codes_without_end() {
    let e = env().await;
    let mut c = Client {
        ip: Some("2001:db8:1:1::1".into()),
        ..Client::default()
    };
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    assert_eq!(request_code(&e, &mut c, OLD_PHONE).await, StatusCode::OK);
    fill(&e, "otp-net:", 600).await;
    c.ip = Some("2001:db8:1:2::1".into());
    assert_eq!(
        request_code(&e, &mut c, "09351112233").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    for other in ["2001:db8:2:1::1", "203.0.113.9"] {
        c.ip = Some(other.into());
        assert_eq!(
            request_code(&e, &mut c, "09351112233").await,
            StatusCode::OK,
            "{other}"
        );
    }
}

#[tokio::test]
async fn one_ipv6_network_cannot_keep_every_core_busy_with_staff_passwords() {
    let e = env().await;
    let mut c = Client {
        ip: Some("2001:db8:1:1::1".into()),
        ..Client::default()
    };
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let mut attempt = async |ip: &str| {
        c.ip = Some(ip.into());
        let body = json!({"email": format!("{}@example.com", kit_db::new_id().simple()), "password": "wrong"});
        c.call(&e.app, "POST", "/api/v1/auth/staff/login", Some(body))
            .await
            .0
    };
    let wrong = StatusCode::UNPROCESSABLE_ENTITY;
    assert_eq!(attempt("2001:db8:1:1::1").await, wrong);
    fill(&e, "staff-net:", 600).await;
    assert_eq!(
        attempt("2001:db8:1:2::1").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(attempt("2001:db8:2:1::1").await, wrong);
}

#[tokio::test]
async fn proving_a_contact_that_was_imported_unverified_verifies_it() {
    let (e, mut c, me) = customer(None).await;
    let user = me["user"]["id"].as_str().expect("id").to_owned();
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value)
         VALUES ($1, $2::uuid, 'email', 'sara@example.com')",
    )
    .bind(kit_db::new_id())
    .bind(&user)
    .execute(e.auth.db().pool())
    .await
    .expect("import");
    let (_, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert!(me["user"]["email"].is_null());
    let body = json!({"email": "sara@example.com"});
    assert_eq!(
        contact_otp(&e, &mut c, body.clone()).await.0,
        StatusCode::OK
    );
    let code = code_for(&e, Identifier::Email("sara@example.com".into()));
    let (st, me) = contact_verify(&e, &mut c, body, &code).await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["email"], "sara@example.com");
}

#[tokio::test]
async fn the_telegram_cookie_outlives_the_login_so_expiry_is_told() {
    let e = env().await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let (_, started, resp) = c
        .call(&e.app, "POST", "/api/v1/auth/telegram/start", None)
        .await;
    let age: i64 = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok()?.strip_prefix("tg_login="))
        .find_map(|v| v.split("Max-Age=").nth(1)?.split(';').next()?.parse().ok())
        .expect("max-age");
    assert!(age >= started["expires_in"].as_i64().expect("expires_in") + 600);
}

#[tokio::test]
async fn an_unknown_staff_email_writes_as_much_as_a_wrong_password() {
    let e = env().await;
    let mut c = Client::default();
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let (st, _) = staff_login(&e, &mut c, "correct horse battery").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let written: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.rate_limits WHERE key LIKE '%:unknown'",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("count");
    assert_eq!(written, 1);
}

#[tokio::test]
async fn unsubscribe_links_pass_the_csrf_check_and_nothing_near_them_does() {
    let app = Router::new()
        .fallback(|| async { StatusCode::OK })
        .layer(middleware::from_fn(mod_auth::csrf_layer));
    for (path, passes) in [
        ("/api/v1/public/unsubscribe/u1.a.b", true),
        ("/api/v1/webhooks/telegram", true),
        ("/api/v1/public/unsubscribe", false),
        ("/api/v1/public/unsubscribed/x", false),
        ("/api/v1/me", false),
    ] {
        let req = Request::post(path)
            .header(header::COOKIE, "sessionid=x; csrftoken=y")
            .body(Body::from("List-Unsubscribe=One-Click"))
            .expect("request");
        let status = app.clone().oneshot(req).await.expect("answer").status();
        let expected = if passes {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(status, expected, "{path}");
    }
}

/// A transaction that needs a second connection of the pool stops the whole app once every
/// connection is held by one that waits.
#[tokio::test]
async fn checking_a_code_uses_one_connection() {
    let t = source_roles::test_db().await;
    let one =
        kit_db::Db::connect_options_with(t.connect_options(), 1, kit_db::SessionTimeouts::NONE)
            .await
            .expect("one connection");
    let e = env_on(t, Some(one), &["email", "sms"], None, None).await;
    let mut c = Client::default();
    sign_in(&e, &mut c, OLD_PHONE, OLD_INTL, "Chrome").await;
    let body = json!({"phone": "09123334455"});
    let (st, v) = contact_otp(&e, &mut c, body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let code = code_for(&e, Identifier::Phone("+989123334455".into()));
    let (st, v) = contact_verify(&e, &mut c, body, &code).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    clear_limits(&e).await;
    let path = "/api/v1/me/deletion-request";
    let (st, v, _) = c.call(&e.app, "POST", &format!("{path}/otp"), None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // A second connection never comes: the wait for it ends in a 500.
    let (st, v, _) = c
        .call(&e.app, "POST", path, Some(json!({"code": "000000"})))
        .await;
    assert!(st.is_client_error(), "{st} {v}");
}

#[tokio::test]
async fn starting_telegram_sign_ins_is_limited_per_address() {
    let e = env().await;
    let mut c = Client::default();
    let path = "/api/v1/auth/telegram/start";
    // Gives the client its CSRF cookie.
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    assert!(c.call(&e.app, "POST", path, None).await.0.is_success());
    fill(&e, "tg-start-ip:", 30).await;
    let (st, v, _) = c.call(&e.app, "POST", path, None).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{v}");
}

#[tokio::test]
async fn parallel_requests_of_one_session_write_its_last_use_once() {
    let e = env().await;
    let mut c = Client::default();
    sign_in(&e, &mut c, OLD_PHONE, OLD_INTL, "Chrome").await;
    let pool = e.db.db().pool();
    for sql in [
        "UPDATE auth.sessions SET last_seen_at = now() - interval '1 hour'",
        "CREATE TABLE auth.writes (n int)",
        "CREATE FUNCTION auth.note() RETURNS trigger LANGUAGE plpgsql AS
         'BEGIN INSERT INTO auth.writes VALUES (1); PERFORM pg_sleep(0.2); RETURN NULL; END'",
        "CREATE TRIGGER note AFTER UPDATE ON auth.sessions FOR EACH ROW EXECUTE FUNCTION auth.note()",
    ] {
        kit_db::sqlx::query(sql).execute(pool).await.expect("setup");
    }
    let cookies = c.cookies.clone();
    let calls = (0..5).map(|_| {
        let (app, cookies) = (e.app.clone(), cookies.clone());
        tokio::spawn(async move {
            let mut c = Client { cookies, ip: None };
            c.call(&app, "GET", "/api/v1/me", None).await.0
        })
    });
    for call in calls.collect::<Vec<_>>() {
        assert_eq!(call.await.expect("call"), StatusCode::OK);
    }
    let writes: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.writes")
        .fetch_one(pool)
        .await
        .expect("writes");
    assert_eq!(writes, 1);
}

#[tokio::test]
async fn a_support_bot_does_not_sign_anybody_in() {
    let e = env().await;
    let auth = Auth::new(e.db.db().clone(), e.auth.config().clone(), e.sender.clone())
        .expect("auth")
        .without_telegram_sign_in();
    let app = Api::<Auth>::new()
        .module(mod_auth::routes())
        .router()
        .with_state(auth);
    let mut c = Client::default();
    for (method, path) in [
        ("POST", "/api/v1/auth/telegram/start"),
        ("GET", "/api/v1/auth/telegram/status?token=x"),
    ] {
        let (st, v, _) = c.call(&app, method, path, None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{path}: {v}");
        assert_eq!(v["error"]["code"], "telegram_unavailable");
    }
    let (_, v, _) = c.call(&app, "GET", "/api/v1/public/config", None).await;
    assert_eq!(v["auth"]["telegram"], json!(false));
    // The webhook is still there for the support channel.
    let hook = "/api/v1/webhooks/telegram";
    let (st, _, _) = c.call(&app, "POST", hook, Some(json!({}))).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[test]
fn every_documented_example_fits_its_schema() {
    Api::<Auth>::new()
        .module(mod_auth::routes())
        .validate_examples(&kit_api::ApiInfo {
            title: "t",
            version: "1",
            description: "",
        })
        .expect("examples");
}

/// Opens a sign-in the way a host does after its own first factor.
async fn open_by_host(
    e: &Env,
    staff: kit_db::Uuid,
) -> Result<mod_auth::StaffChallenge, kit_http::ApiError> {
    let mut tx = e.auth.db().pool().begin().await.expect("begin");
    let opened = mod_auth::open_staff_sign_in(&e.auth, &mut tx, staff, "telegram").await;
    // Also after a refusal: the caller's transaction must still be usable.
    tx.commit().await.expect("commit");
    opened
}

async fn first_factor_audits(e: &Env) -> Vec<(kit_db::Uuid, kit_db::Uuid, Value)> {
    kit_db::sqlx::query_as(
        "SELECT actor_id, target_id, detail FROM auth.admin_audit WHERE action = 'staff.first_factor'",
    )
    .fetch_all(e.auth.db().pool())
    .await
    .expect("audits")
}

#[tokio::test]
async fn a_first_factor_of_the_host_still_needs_the_second() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let ch = open_by_host(&e, staff.user_id).await.expect("open");
    assert!(ch.totp_required && !ch.webauthn_available);
    assert_eq!(
        first_factor_audits(&e).await,
        [(staff.user_id, staff.user_id, json!({"method": "telegram"}))]
    );

    let (st, _, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    for (code, want) in [
        ("000000".to_owned(), StatusCode::UNPROCESSABLE_ENTITY),
        (totp_now(&staff.otpauth_uri), StatusCode::OK),
        (
            totp_now(&staff.otpauth_uri),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let body = json!({"challenge": ch.challenge, "code": code});
        let (st, v, _) = c
            .call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(body))
            .await;
        assert_eq!(st, want, "{v}");
    }
    let (st, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!((st, &me["roles"]), (StatusCode::OK, &json!(["owner"])));
}

#[tokio::test]
async fn the_host_cannot_open_a_sign_in_for_an_account_that_may_not_sign_in() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let customer = kit_db::new_id();
    let run = |sql: &'static str, id: kit_db::Uuid| {
        kit_db::sqlx::query(sql)
            .bind(id)
            .execute(e.auth.db().pool())
    };
    run("INSERT INTO auth.users (id) VALUES ($1)", customer)
        .await
        .expect("customer");
    let refused = async |id| {
        let err = open_by_host(&e, id).await.expect_err("refused");
        (err.status.as_u16(), err.code)
    };
    for unknown in [customer, kit_db::new_id()] {
        assert_eq!(refused(unknown).await, (422, "credentials_invalid"));
    }
    for (off, on) in [
        (
            "UPDATE auth.users SET status = 'blocked' WHERE id = $1",
            "UPDATE auth.users SET status = 'active' WHERE id = $1",
        ),
        (
            "UPDATE auth.staff_credentials SET locked_until = now() + interval '1 hour' WHERE user_id = $1",
            "UPDATE auth.staff_credentials SET locked_until = now() - interval '1 hour' WHERE user_id = $1",
        ),
    ] {
        run(off, id).await.expect("off");
        assert_eq!(refused(id).await, (422, "credentials_invalid"));
        run(on, id).await.expect("on");
    }
    run(
        "INSERT INTO auth.rate_limits (key, window_start, count) VALUES ('staff-2fa:' || $1::text, now(), 20)",
        id,
    )
    .await
    .expect("spent");
    assert_eq!(refused(id).await, (429, "rate_limited"));
    run(
        "DELETE FROM auth.rate_limits WHERE key = 'staff-2fa:' || $1::text",
        id,
    )
    .await
    .expect("clear");
    assert!(first_factor_audits(&e).await.is_empty());

    for _ in 0..30 {
        open_by_host(&e, id).await.expect("open");
    }
    assert_eq!(refused(id).await, (429, "rate_limited"));
    assert_eq!(first_factor_audits(&e).await.len(), 30);
}

#[tokio::test]
async fn a_sign_in_the_host_rolls_back_does_not_exist() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let mut tx = e.auth.db().pool().begin().await.expect("begin");
    mod_auth::open_staff_sign_in(&e.auth, &mut tx, staff.user_id, "telegram")
        .await
        .expect("open");
    tx.rollback().await.expect("rollback");
    let open: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.staff_challenges")
        .fetch_one(e.auth.db().pool())
        .await
        .expect("count");
    assert_eq!((open, first_factor_audits(&e).await.len()), (0, 0));
}

#[tokio::test]
async fn a_refusal_on_a_bare_connection_leaves_no_lock_behind() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let mut conn = e.auth.db().pool().acquire().await.expect("connection");
    let open = async |conn: &mut kit_db::sqlx::PgConnection| {
        mod_auth::open_staff_sign_in(&e.auth, conn, staff.user_id, "telegram").await
    };
    open(&mut conn).await.expect("open");
    let set = |status: &'static str| {
        kit_db::sqlx::query("UPDATE auth.users SET status = $1")
            .bind(status)
            .execute(e.auth.db().pool())
    };
    set("blocked").await.expect("block");
    open(&mut conn).await.expect_err("refused");
    // `conn` is still held and unused.
    tokio::time::timeout(std::time::Duration::from_secs(10), set("active"))
        .await
        .expect("no lock is left")
        .expect("unblock");
}

#[tokio::test]
async fn unlocking_an_account_lets_the_host_open_sign_ins_again() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    for _ in 0..30 {
        open_by_host(&e, staff.user_id).await.expect("open");
    }
    open_by_host(&e, staff.user_id).await.expect_err("limit");
    mod_auth::unlock_staff(&e.auth, "boss@example.com", false)
        .await
        .expect("unlock");
    open_by_host(&e, staff.user_id).await.expect("open");
}

/// When the host linked its factor, in the tests: before every recovery in them.
const LINKED_AT: &str = "2026-01-01T00:00:00Z";

/// A second state that lets the host open sessions; it shares the database with `e.auth`.
fn with_host_sessions(e: &Env) -> Auth {
    Auth::new(
        e.auth.db().clone(),
        e.auth.config().clone(),
        e.sender.clone(),
    )
    .expect("auth")
    .with_host_staff_sessions()
}

/// Signs `staff` in the way a host does with a check of its own.
async fn session_by_host(
    auth: &Auth,
    staff: kit_db::Uuid,
    method: &'static str,
) -> Result<Client, kit_http::ApiError> {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(header::USER_AGENT, "Firefox".parse().expect("header"));
    let mut tx = auth.db().pool().begin().await.expect("begin");
    let linked_at = LINKED_AT.parse().expect("time");
    let opened =
        mod_auth::open_staff_session(auth, &mut tx, staff, method, linked_at, &headers).await;
    tx.commit().await.expect("commit");
    let opened = opened?;
    assert_eq!(format!("{opened:?}"), "StaffSession { .. }");
    let mut c = Client::default();
    let cookies = opened.into_cookies();
    let answer = axum::response::IntoResponse::into_response((cookies, Body::empty()));
    c.absorb("/staff/", &answer);
    Ok(c)
}

async fn me_status(e: &Env, c: &mut Client) -> StatusCode {
    c.call(&e.app, "GET", "/api/v1/me", None).await.0
}

#[tokio::test]
async fn a_session_of_the_host_is_a_full_staff_session() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let auth = with_host_sessions(&e);
    let mut c = session_by_host(&auth, staff.user_id, "telegram")
        .await
        .expect("open");
    let (st, me, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!((st, &me["roles"]), (StatusCode::OK, &json!(["owner"])));
    let out = "/api/v1/me/sessions/revoke-others";
    let (st, v, _) = c.call(&e.app, "POST", out, None).await;
    assert_eq!(st, StatusCode::OK, "the CSRF cookie works: {v}");
    let audits: Vec<(kit_db::Uuid, Value)> = kit_db::sqlx::query_as(
        "SELECT actor_id, detail FROM auth.admin_audit WHERE action = 'staff.host_session'",
    )
    .fetch_all(e.auth.db().pool())
    .await
    .expect("audits");
    assert_eq!(audits, [(staff.user_id, json!({"method": "telegram"}))]);
}

#[tokio::test]
async fn the_host_opens_no_session_unless_it_is_on_and_the_account_may_sign_in() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let refused = async |auth: &Auth, id| {
        let opened = session_by_host(auth, id, "telegram").await;
        let err = opened.err().expect("refused");
        (err.status.as_u16(), err.code)
    };
    assert_eq!(refused(&e.auth, id).await.0, 500);
    let auth = with_host_sessions(&e);
    let unknown = kit_db::new_id();
    assert_eq!(refused(&auth, unknown).await, (422, "credentials_invalid"));
    let set = |status: &'static str| {
        kit_db::sqlx::query("UPDATE auth.users SET status = $1")
            .bind(status)
            .execute(e.auth.db().pool())
    };
    set("blocked").await.expect("block");
    assert_eq!(refused(&auth, id).await, (422, "credentials_invalid"));
    set("active").await.expect("unblock");
    let run = |sql: &'static str| kit_db::sqlx::query(sql).execute(e.auth.db().pool());
    run("UPDATE auth.staff_credentials SET locked_until = now() + interval '1 hour'")
        .await
        .expect("lock");
    assert_eq!(refused(&auth, id).await, (422, "credentials_invalid"));
    run("UPDATE auth.staff_credentials SET locked_until = NULL")
        .await
        .expect("unlock");
    run("INSERT INTO auth.rate_limits (key, window_start, count)
         SELECT 'staff-2fa:' || user_id, now(), 20 FROM auth.staff_credentials")
    .await
    .expect("spent");
    assert_eq!(refused(&auth, id).await, (429, "rate_limited"));
    run("DELETE FROM auth.rate_limits WHERE key LIKE 'staff-2fa:%'")
        .await
        .expect("clear");
    let audits: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.admin_audit WHERE action = 'staff.host_session'",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("count");
    assert_eq!(audits, 0);
    // The limit counts both ways of the host together.
    for _ in 0..15 {
        open_by_host(&e, id).await.expect("sign-in");
        session_by_host(&auth, id, "telegram")
            .await
            .expect("session");
    }
    assert_eq!(refused(&auth, id).await, (429, "rate_limited"));
    let open: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.sessions")
        .fetch_one(e.auth.db().pool())
        .await
        .expect("count");
    assert_eq!(open, 15);
}

#[tokio::test]
async fn a_link_from_before_a_recovery_opens_no_session() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let auth = with_host_sessions(&e);
    let headers = axum::http::HeaderMap::new();
    let open = async |linked_at| {
        let mut conn = auth.db().pool().acquire().await.expect("connection");
        mod_auth::open_staff_session(&auth, &mut conn, id, "telegram", linked_at, &headers)
            .await
            .map(|_| ())
            .map_err(|e| e.code)
    };
    let mut held = session_by_host(&auth, id, "telegram").await.expect("open");
    let old = LINKED_AT.parse().expect("time");
    mod_auth::reset_staff_totp(&e.auth, "boss@example.com")
        .await
        .expect("reset");
    assert_eq!(me_status(&e, &mut held).await, StatusCode::UNAUTHORIZED);
    assert_eq!(open(old).await, Err("credentials_invalid"));
    let new = chrono::Utc::now() + chrono::Duration::seconds(1);
    assert_eq!(open(new).await, Ok(()));
}

#[tokio::test]
async fn a_change_of_the_email_ends_the_links_of_the_host() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let auth = with_host_sessions(&e);
    mod_auth::change_staff_email(&e.auth, "boss@example.com", "new@example.com")
        .await
        .expect("e-mail");
    let err = session_by_host(&auth, staff.user_id, "telegram")
        .await
        .err()
        .expect("refused");
    assert_eq!(err.code, "credentials_invalid");
}

#[tokio::test]
async fn a_session_the_host_rolls_back_does_not_exist() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let auth = with_host_sessions(&e);
    let linked_at = LINKED_AT.parse().expect("time");
    let headers = axum::http::HeaderMap::new();
    let mut tx = auth.db().pool().begin().await.expect("begin");
    let id = staff.user_id;
    let opened =
        mod_auth::open_staff_session(&auth, &mut tx, id, "telegram", linked_at, &headers).await;
    tx.rollback().await.expect("rollback");
    let mut c = Client::default();
    let cookies = opened.expect("open").into_cookies();
    let answer = axum::response::IntoResponse::into_response((cookies, Body::empty()));
    c.absorb("/staff/", &answer);
    assert_eq!(me_status(&e, &mut c).await, StatusCode::UNAUTHORIZED);
}

/// An unlink that runs at the same moment as the sign-in ends its session: it waits for the sign-in's lock.
#[tokio::test]
async fn an_unlink_waits_for_a_sign_in_on_its_way() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let auth = with_host_sessions(&e);
    let id = staff.user_id;
    let linked_at = LINKED_AT.parse().expect("time");
    let headers = axum::http::HeaderMap::new();
    let mut tx = auth.db().pool().begin().await.expect("begin");
    let opened =
        mod_auth::open_staff_session(&auth, &mut tx, id, "telegram", linked_at, &headers).await;
    let pool = e.auth.db().pool().clone();
    let unlink = tokio::spawn(async move {
        let mut conn = pool.acquire().await.expect("connection");
        mod_auth::end_staff_sessions(&mut conn, id, "telegram").await
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!unlink.is_finished());
    tx.commit().await.expect("commit");
    drop(opened.expect("open"));
    assert_eq!(unlink.await.expect("task").expect("end"), 1);
}

#[tokio::test]
async fn ending_the_sessions_of_one_method_leaves_the_others() {
    let e = env().await;
    let (mut own, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let auth = with_host_sessions(&e);
    let mut telegram = session_by_host(&auth, id, "telegram").await.expect("open");
    let mut other = session_by_host(&auth, id, "other").await.expect("open");
    // One that the host began and a second factor finished belongs to the method too.
    let ch = open_by_host(&e, id).await.expect("open");
    let body = json!({"challenge": ch.challenge, "code": totp_now(&staff.otpauth_uri)});
    let totp = "/api/v1/auth/staff/totp";
    let (st, v, _) = own.call(&e.app, "POST", totp, Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let waiting = open_by_host(&e, id).await.expect("open");

    let end = async || {
        let mut conn = e.auth.db().pool().acquire().await.expect("connection");
        mod_auth::end_staff_sessions(&mut conn, id, "telegram").await
    };
    assert_eq!(end().await.expect("end"), 2);
    assert_eq!(end().await.expect("again"), 0);
    assert_eq!(me_status(&e, &mut telegram).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me_status(&e, &mut own).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me_status(&e, &mut other).await, StatusCode::OK);
    let body = json!({"challenge": waiting.challenge, "code": "000000"});
    let (_, v, _) = own.call(&e.app, "POST", totp, Some(body)).await;
    assert_eq!(v["error"]["code"], "challenge_expired");
}

const FORGOT: &str = "/api/v1/auth/staff/password/forgot";
const RESET: &str = "/api/v1/auth/staff/password/reset";
const NEW_PASSWORD: &str = "a brand new password";

/// A new staff session, as the session layer hands it to a route of the host.
async fn session_info(e: &Env, staff: kit_db::Uuid) -> mod_auth::SessionInfo {
    session_by_host(&with_host_sessions(e), staff, "test")
        .await
        .expect("open");
    let id = kit_db::sqlx::query_scalar("SELECT id FROM auth.sessions WHERE user_id = $1")
        .bind(staff)
        .fetch_one(e.auth.db().pool())
        .await
        .expect("session");
    mod_auth::SessionInfo {
        id,
        user_id: staff,
        kind: "staff".into(),
    }
}

async fn confirm(
    e: &Env,
    session: &mod_auth::SessionInfo,
    password: &str,
) -> Result<(), &'static str> {
    mod_auth::confirm_staff_password(&e.auth, session, password)
        .await
        .map_err(|e| e.code)
}

async fn lock_session(
    e: &Env,
    session: &mod_auth::SessionInfo,
) -> Result<mod_auth::OpenStaffSession, &'static str> {
    let mut tx = e.auth.db().pool().begin().await.expect("begin");
    mod_auth::lock_open_staff_session(&e.auth, &mut tx, session.user_id, session.id)
        .await
        .map_err(|e| e.code)
}

#[tokio::test]
async fn a_signed_in_staff_member_confirms_the_password() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let session = session_info(&e, staff.user_id).await;
    let rows = async || -> (i64, i64) {
        kit_db::sqlx::query_as(
            "SELECT (SELECT count(*) FROM auth.sessions), (SELECT count(*) FROM auth.staff_challenges)",
        )
        .fetch_one(e.auth.db().pool())
        .await
        .expect("rows")
    };
    let before = rows().await;
    assert_eq!(confirm(&e, &session, "correct horse battery").await, Ok(()));
    assert_eq!(
        confirm(&e, &session, "wrong").await,
        Err("password_invalid")
    );
    let long = "x".repeat(2000);
    assert_eq!(confirm(&e, &session, &long).await, Err("password_invalid"));
    assert_eq!(rows().await, before, "no session and no sign-in is left");

    // Right and wrong ones count alike, and the sign-in keeps its own limit.
    for _ in 0..7 {
        assert_eq!(
            confirm(&e, &session, "wrong").await,
            Err("password_invalid")
        );
    }
    let spent = confirm(&e, &session, "correct horse battery").await;
    assert_eq!(spent, Err("rate_limited"));
    let (st, _) = staff_login(&e, &mut c, "correct horse battery").await;
    assert_eq!(st, StatusCode::OK);
    let forget = "DELETE FROM auth.rate_limits WHERE key LIKE 'staff-confirm:%'";
    for _ in 0..2 {
        kit_db::sqlx::query(forget)
            .execute(e.auth.db().pool())
            .await
            .expect("forget");
        for _ in 0..10 {
            assert_eq!(
                confirm(&e, &session, "wrong").await,
                Err("password_invalid")
            );
        }
    }
    kit_db::sqlx::query(forget)
        .execute(e.auth.db().pool())
        .await
        .expect("forget");
    let spent = confirm(&e, &session, "correct horse battery").await;
    assert_eq!(spent, Err("rate_limited"), "30 a day");
}

#[tokio::test]
async fn a_signed_in_staff_member_confirms_with_the_authenticator() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let session = session_info(&e, staff.user_id).await;
    let confirm = async |session: &mod_auth::SessionInfo, code: &str| {
        mod_auth::confirm_staff_totp(&e.auth, session, code)
            .await
            .map_err(|e| e.code)
    };
    let run = async |sql: &'static str| {
        kit_db::sqlx::query(sql)
            .execute(e.auth.db().pool())
            .await
            .expect("sql");
    };
    let code = totp_now(&staff.otpauth_uri);
    assert_eq!(confirm(&session, &code).await, Ok(()));
    assert_eq!(confirm(&session, &code).await, Err("totp_invalid"), "once");

    // The sign-in and the check share the used codes, in both directions.
    let sign_in = async |c: &mut Client, code: &str| {
        let (_, challenge) = staff_login(&e, c, "correct horse battery").await;
        let body = json!({"challenge": challenge["challenge"], "code": code});
        let answer = c.call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(body));
        answer.await.0
    };
    let refused = StatusCode::UNPROCESSABLE_ENTITY;
    assert_eq!(sign_in(&mut c, &code).await, refused);
    run("UPDATE auth.staff_credentials SET totp_last_step = 0").await;
    let code = totp_now(&staff.otpauth_uri);
    assert_eq!(sign_in(&mut c, &code).await, StatusCode::OK);
    assert_eq!(confirm(&session, &code).await, Err("totp_invalid"));

    // Wrong ones count although they fail, and leave the sign-in alone.
    for _ in 0..7 {
        assert_eq!(confirm(&session, "nonsense").await, Err("totp_invalid"));
    }
    run("UPDATE auth.staff_credentials SET totp_last_step = 0").await;
    let code = totp_now(&staff.otpauth_uri);
    assert_eq!(confirm(&session, &code).await, Err("rate_limited"));
    assert_eq!(sign_in(&mut c, &code).await, StatusCode::OK);

    // Only an open staff session of an active account asks.
    run("DELETE FROM auth.rate_limits").await;
    run("UPDATE auth.staff_credentials SET totp_last_step = 0").await;
    let code = totp_now(&staff.otpauth_uri);
    let signed_out = Err("not_authenticated");
    let other = mod_auth::SessionInfo {
        id: kit_db::Uuid::now_v7(),
        ..session.clone()
    };
    assert_eq!(confirm(&other, &code).await, signed_out);
    run("UPDATE auth.users SET status = 'blocked'").await;
    assert_eq!(confirm(&session, &code).await, signed_out);
    run("UPDATE auth.users SET status = 'active'").await;
    run("UPDATE auth.sessions SET revoked_at = now()").await;
    assert_eq!(confirm(&session, &code).await, signed_out);
}

#[tokio::test]
async fn only_an_open_staff_session_makes_a_link() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let session = session_info(&e, staff.user_id).await;
    let open = lock_session(&e, &session).await.expect("open");
    assert_eq!((open.staff, open.session_id), (staff.user_id, session.id));
    // The time it gives opens a session, and a later recovery makes it too old.
    let auth = with_host_sessions(&e);
    let headers = axum::http::HeaderMap::new();
    let sign_in = async || {
        let mut conn = auth.db().pool().acquire().await.expect("connection");
        mod_auth::open_staff_session(&auth, &mut conn, open.staff, "telegram", open.now, &headers)
            .await
            .map(|_| ())
            .map_err(|e| e.code)
    };
    assert_eq!(sign_in().await, Ok(()));

    // Too old, unused for too long, ended, of a disabled account, of another kind, of somebody else.
    let run = async |sql: &str| {
        kit_db::sqlx::query(kit_db::sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(e.auth.db().pool())
            .await
            .expect("sql");
    };
    let refused = Err("not_authenticated");
    for (break_it, mend_it) in [
        (
            "UPDATE auth.sessions SET created_at = created_at - interval '5 years'",
            "UPDATE auth.sessions SET created_at = created_at + interval '5 years'",
        ),
        (
            "UPDATE auth.sessions SET expires_at = expires_at - interval '5 years'",
            "UPDATE auth.sessions SET expires_at = expires_at + interval '5 years'",
        ),
        (
            "UPDATE auth.sessions SET revoked_at = now()",
            "UPDATE auth.sessions SET revoked_at = NULL",
        ),
        (
            "UPDATE auth.users SET status = 'blocked'",
            "UPDATE auth.users SET status = 'active'",
        ),
        (
            "UPDATE auth.sessions SET kind = 'customer'",
            "UPDATE auth.sessions SET kind = 'staff'",
        ),
    ] {
        run(break_it).await;
        assert_eq!(
            lock_session(&e, &session).await.map(|_| ()),
            refused,
            "{break_it}"
        );
        assert_eq!(
            confirm(&e, &session, "correct horse battery").await,
            refused,
            "{break_it}"
        );
        run(mend_it).await;
    }
    let other = mod_auth::SessionInfo {
        user_id: kit_db::Uuid::now_v7(),
        ..session.clone()
    };
    assert_eq!(lock_session(&e, &other).await.map(|_| ()), refused);
    assert_eq!(confirm(&e, &other, "x").await, refused);
    assert_eq!(confirm(&e, &session, "correct horse battery").await, Ok(()));

    mod_auth::reset_staff_totp(&e.auth, "boss@example.com")
        .await
        .expect("reset");
    assert_eq!(lock_session(&e, &session).await.map(|_| ()), refused);
    assert_eq!(sign_in().await, Err("credentials_invalid"));
}

#[tokio::test]
async fn a_recovery_waits_for_a_link_and_then_makes_it_too_old() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let session = session_info(&e, staff.user_id).await;
    let mut tx = e.auth.db().pool().begin().await.expect("begin");
    let open = mod_auth::lock_open_staff_session(&e.auth, &mut tx, session.user_id, session.id)
        .await
        .expect("open");
    let auth = e.auth.clone();
    let recovery =
        tokio::spawn(async move { mod_auth::reset_staff_totp(&auth, "boss@example.com").await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!recovery.is_finished(), "it waits for the lock");
    tx.commit().await.expect("commit");
    recovery.await.expect("task").expect("reset");
    let old: bool = kit_db::sqlx::query_scalar(
        "SELECT recovered_at > $2 FROM auth.staff_credentials WHERE user_id = $1",
    )
    .bind(open.staff)
    .bind(open.now)
    .fetch_one(e.auth.db().pool())
    .await
    .expect("times");
    assert!(old);
}

#[tokio::test]
async fn every_change_of_staff_credentials_has_its_time_also_without_a_queue() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let pool = e.auth.db().pool();
    let changed = async |id| {
        let mut conn = pool.acquire().await.expect("connection");
        mod_auth::staff_credentials_changed_at(&mut conn, id)
            .await
            .expect("time")
    };
    assert_eq!(changed(id).await, None);
    assert_eq!(changed(kit_db::Uuid::now_v7()).await, None);
    let token = mailed_token(&e, id).await;
    let session = session_info(&e, id).await;
    let mut tx = pool.begin().await.expect("begin");
    let link = mod_auth::lock_open_staff_session(&e.auth, &mut tx, id, session.id)
        .await
        .expect("open");
    tx.commit().await.expect("commit");

    // No event can be queued from here on; the time does not depend on one.
    kit_db::sqlx::query("ALTER TABLE kit_jobs.jobs RENAME TO jobs_gone")
        .execute(pool)
        .await
        .expect("break the queue");
    let (st, _) = reset(&e, &mut c, &token, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let by_mail = changed(id).await.expect("a new password by mail");
    assert!(by_mail > link.now, "the link is too old");
    mod_auth::set_staff_password(&e.auth, "boss@example.com", "correct horse battery")
        .await
        .expect("password");
    let by_cli = changed(id).await.expect("a new password by the CLI");
    assert!(by_cli > by_mail);
    mod_auth::reset_staff_totp(&e.auth, "boss@example.com")
        .await
        .expect("totp");
    let by_totp = changed(id).await.expect("a new authenticator");
    assert!(by_totp > by_cli);
    kit_db::sqlx::query("ALTER TABLE kit_jobs.jobs_gone RENAME TO jobs")
        .execute(pool)
        .await
        .expect("mend the queue");
    mod_auth::change_staff_email(&e.auth, "boss@example.com", "new@example.com")
        .await
        .expect("e-mail");
    assert!(changed(id).await.expect("a new e-mail") > by_totp);
}

#[tokio::test]
async fn new_passwords_from_before_their_time_was_kept_come_from_the_audit_log() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let pool = e.auth.db().pool();
    mod_auth::set_staff_password(&e.auth, "boss@example.com", "correct horse battery")
        .await
        .expect("password");
    let token = mailed_token(&e, staff.user_id).await;
    let (st, _) = reset(&e, &mut c, &token, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let mut tx = pool.begin().await.expect("begin");
    for sql in [
        "SET LOCAL search_path TO auth",
        "ALTER TABLE staff_credentials DROP COLUMN password_changed_at",
        include_str!("../migrations/0034_staff_password_changed.sql"),
    ] {
        kit_db::sqlx::raw_sql(sql)
            .execute(&mut *tx)
            .await
            .expect("migrate again");
    }
    let changed = mod_auth::staff_credentials_changed_at(&mut tx, staff.user_id)
        .await
        .expect("time");
    let audited: chrono::DateTime<chrono::Utc> = kit_db::sqlx::query_scalar(
        "SELECT created_at FROM auth.admin_audit WHERE action = 'staff.password_reset'",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("audit");
    assert_eq!(changed, Some(audited));
}

async fn forgot(e: &Env, c: &mut Client, email: &str) -> StatusCode {
    let body = json!({"email": email});
    c.call(&e.app, "POST", FORGOT, Some(body)).await.0
}

async fn reset(e: &Env, c: &mut Client, token: &str, password: &str) -> (StatusCode, Value) {
    let body = json!({"token": token, "new_password": password});
    let (st, v, _) = c.call(&e.app, "POST", RESET, Some(body)).await;
    (st, v)
}

/// The accounts named by the queued events of `kind`.
async fn queued(e: &Env, kind: &str) -> Vec<Value> {
    kit_db::sqlx::query_scalar(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = $1 ORDER BY created_at",
    )
    .bind(kind)
    .fetch_all(e.auth.db().pool())
    .await
    .expect("jobs")
}

/// Sends the mail as the host's handler does and returns its token.
async fn mailed_token(e: &Env, staff: kit_db::Uuid) -> String {
    mailed_token_for(e, staff, chrono::Utc::now()).await
}

async fn mailed_token_for(
    e: &Env,
    staff: kit_db::Uuid,
    requested_at: chrono::DateTime<chrono::Utc>,
) -> String {
    let before = e.mails.sent.lock().expect("sent").len();
    mod_auth::send_staff_password_reset(&e.auth, staff, requested_at)
        .await
        .expect("mail");
    let sent = e.mails.sent.lock().expect("sent");
    assert_eq!(sent.len(), before + 1);
    sent.last().expect("one mail").token.clone()
}

async fn assert_token_refused(e: &Env, c: &mut Client, token: &str) {
    let (st, v) = reset(e, c, token, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"]["code"], "reset_token_invalid");
}

#[tokio::test]
async fn a_forgotten_staff_password_is_set_again_through_the_mail() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let (_, step) = staff_login(&e, &mut c, "correct horse battery").await;
    let totp = json!({"challenge": step["challenge"], "code": totp_now(&staff.otpauth_uri)});
    let (st, _, _) = c
        .call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(totp))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, open) = staff_login(&e, &mut c, "correct horse battery").await;

    let mut stranger = Client {
        ip: Some("203.0.113.7".into()),
        ..Client::default()
    };
    stranger
        .call(&e.app, "GET", "/api/v1/public/config", None)
        .await;
    assert_eq!(
        forgot(&e, &mut stranger, " Boss@Example.com ").await,
        StatusCode::NO_CONTENT
    );
    let events = queued(&e, mod_auth::STAFF_PASSWORD_RESET_REQUESTED).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["user_id"], json!(id));
    let asked = events[0]["requested_at"].as_str().expect("time");
    let asked: chrono::DateTime<chrono::Utc> = asked.parse().expect("RFC 3339");
    let token = mailed_token_for(&e, id, asked).await;
    // An older request that runs late leaves the newer link alone.
    let before = asked - chrono::Duration::seconds(5);
    mod_auth::send_staff_password_reset(&e.auth, id, before)
        .await
        .expect("nothing to do");
    {
        let sent = e.mails.sent.lock().expect("sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "boss@example.com");
        let shown = format!("{:?}", sent[0]);
        assert!(
            !shown.contains(&token) && !shown.contains("boss@"),
            "{shown}"
        );
    }

    // A short password does not use the token up.
    let (st, v) = reset(&e, &mut stranger, &token, "short").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"]["code"], "validation_failed");
    assert!(
        v["error"]["fields"]["new_password"].is_array()
            || v["error"]["fields"]["new_password"].is_string()
    );
    let (st, _) = reset(&e, &mut stranger, &token, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(!stranger.cookies.contains_key("sessionid"));

    // Everything open has ended, and the token works once.
    let (st, _, _) = c.call(&e.app, "GET", "/api/v1/me", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let totp = json!({"challenge": open["challenge"], "code": totp_now(&staff.otpauth_uri)});
    let (_, v, _) = c
        .call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(totp))
        .await;
    assert_eq!(v["error"]["code"], "challenge_expired");
    assert_token_refused(&e, &mut stranger, &token).await;

    // The old password is gone; the new one still needs the authenticator.
    let (st, _) = staff_login(&e, &mut c, "correct horse battery").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, v) = staff_login(&e, &mut c, NEW_PASSWORD).await;
    assert_eq!((st, &v["totp_required"]), (StatusCode::OK, &json!(true)));

    let events = queued(&e, mod_auth::STAFF_PASSWORD_CHANGED).await;
    assert_eq!(events, [json!({"user_id": id})]);
    let audits: Vec<(kit_db::Uuid, Value)> = kit_db::sqlx::query_as(
        "SELECT actor_id, detail FROM auth.admin_audit WHERE action = 'staff.password_reset'",
    )
    .fetch_all(e.auth.db().pool())
    .await
    .expect("audits");
    assert_eq!(audits, [(id, json!({"sessions_revoked": 1}))]);
}

#[tokio::test]
async fn a_forgotten_password_tells_nobody_which_accounts_exist() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let mut answers = Vec::new();
    for (email, blocked, events) in [
        ("boss@example.com", false, 3),
        ("nobody@example.com", false, 3),
        ("boss@example.com", true, 3),
    ] {
        if blocked {
            kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
                .bind(staff.user_id)
                .execute(e.auth.db().pool())
                .await
                .expect("block");
        }
        kit_db::sqlx::query("DELETE FROM auth.rate_limits")
            .execute(e.auth.db().pool())
            .await
            .expect("limits");
        let mut got = Vec::new();
        for _ in 0..4 {
            let body = Some(json!({"email": email}));
            let (st, v, _) = c.call(&e.app, "POST", FORGOT, body).await;
            got.push((st.as_u16(), v["error"]["code"].clone()));
        }
        assert_eq!(got.iter().filter(|g| g.0 == 204).count(), 3);
        answers.push(got);
        // Only the active account has any.
        let kind = mod_auth::STAFF_PASSWORD_RESET_REQUESTED;
        assert_eq!(queued(&e, kind).await.len(), events, "{email}");
    }
    assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
    // A request made before the account was disabled sends nothing either.
    mod_auth::send_staff_password_reset(&e.auth, staff.user_id, chrono::Utc::now())
        .await
        .expect("nothing to do");
    assert!(e.mails.sent.lock().expect("sent").is_empty());
}

#[tokio::test]
async fn one_mailbox_gets_few_mails_and_strangers_cannot_keep_its_owner_out() {
    let e = env().await;
    let (mut owner, _) = staff_client(&e).await;
    let mut codes = Vec::new();
    for n in 1..=12 {
        let mut c = Client {
            ip: Some(format!("203.0.{n}.7")),
            cookies: owner.cookies.clone(),
        };
        codes.push(forgot(&e, &mut c, "boss@example.com").await);
    }
    let sent = codes
        .iter()
        .filter(|c| **c == StatusCode::NO_CONTENT)
        .count();
    assert_eq!(sent, 10);
    // From where the account was used before, the ceiling does not count.
    kit_db::sqlx::query(
        "INSERT INTO auth.sessions (id, token_hash, user_id, kind, ip_prefix, expires_at)
         SELECT gen_random_uuid(), 'x', user_id, 'staff', '10.0.0.0/24', now() FROM auth.staff_credentials",
    )
    .execute(e.auth.db().pool())
    .await
    .expect("session");
    assert_eq!(
        forgot(&e, &mut owner, "boss@example.com").await,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn an_open_password_reset_ends_with_whatever_changes_the_account() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let id = staff.user_id;
    let first = mailed_token(&e, id).await;
    let second = mailed_token(&e, id).await;
    assert_token_refused(&e, &mut c, &first).await;

    mod_auth::change_staff_email(&e.auth, "boss@example.com", "new@example.com")
        .await
        .expect("e-mail");
    assert_token_refused(&e, &mut c, &second).await;

    let third = mailed_token(&e, id).await;
    mod_auth::set_staff_password(&e.auth, "new@example.com", "correct horse battery")
        .await
        .expect("password");
    assert_token_refused(&e, &mut c, &third).await;
    assert_eq!(queued(&e, mod_auth::STAFF_PASSWORD_CHANGED).await.len(), 1);

    let fourth = mailed_token(&e, id).await;
    mod_auth::reset_staff_totp(&e.auth, "new@example.com")
        .await
        .expect("totp");
    assert_token_refused(&e, &mut c, &fourth).await;
    let events = queued(&e, mod_auth::STAFF_TOTP_RESET).await;
    assert_eq!(events, [json!({"user_id": id})]);

    let fifth = mailed_token(&e, id).await;
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(id)
        .execute(e.auth.db().pool())
        .await
        .expect("block");
    assert_token_refused(&e, &mut c, &fifth).await;
}

#[tokio::test]
async fn an_old_request_or_an_old_token_does_nothing() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let old = chrono::Utc::now() - chrono::Duration::minutes(31);
    mod_auth::send_staff_password_reset(&e.auth, staff.user_id, old)
        .await
        .expect("nothing to do");
    assert!(e.mails.sent.lock().expect("sent").is_empty());

    let token = mailed_token(&e, staff.user_id).await;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET reset_expires_at = now() - interval '1 second'",
    )
    .execute(e.auth.db().pool())
    .await
    .expect("expire");
    assert_token_refused(&e, &mut c, &token).await;
}

#[tokio::test]
async fn a_mail_that_failed_is_sent_again_with_a_new_token() {
    use std::sync::atomic::Ordering::SeqCst;
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    e.mails.broken.store(true, SeqCst);
    let now = chrono::Utc::now();
    let err = mod_auth::send_staff_password_reset(&e.auth, staff.user_id, now)
        .await
        .expect_err("the server is down");
    assert_eq!(err, "mail server down");
    e.mails.broken.store(false, SeqCst);
    let lost = e.mails.sent.lock().expect("sent")[0].token.clone();
    let token = mailed_token_for(&e, staff.user_id, now).await;
    assert_token_refused(&e, &mut c, &lost).await;
    let (st, _) = reset(&e, &mut c, &token, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    // The same request once more, after the password was changed: no new link.
    let mails = e.mails.sent.lock().expect("sent").len();
    mod_auth::send_staff_password_reset(&e.auth, staff.user_id, now)
        .await
        .expect("nothing to do");
    assert_eq!(e.mails.sent.lock().expect("sent").len(), mails);
}

#[tokio::test]
async fn a_new_password_does_not_lift_the_lock_of_the_second_factor() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    kit_db::sqlx::query(
        "INSERT INTO auth.rate_limits (key, window_start, count) VALUES ('staff-2fa:' || $1::text, now(), 20)",
    )
    .bind(staff.user_id)
    .execute(e.auth.db().pool())
    .await
    .expect("lock");
    let token = mailed_token(&e, staff.user_id).await;
    let (st, _) = reset(&e, &mut c, &token, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (_, step) = staff_login(&e, &mut c, NEW_PASSWORD).await;
    let totp = json!({"challenge": step["challenge"], "code": totp_now(&staff.otpauth_uri)});
    let (st, _, _) = c
        .call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(totp))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_token_used_twice_at_once_sets_one_password() {
    let e = env().await;
    let (mut a, staff) = staff_client(&e).await;
    let mut b = Client {
        cookies: a.cookies.clone(),
        ip: None,
    };
    let token = mailed_token(&e, staff.user_id).await;
    let (one, two) = tokio::join!(
        reset(&e, &mut a, &token, NEW_PASSWORD),
        reset(&e, &mut b, &token, "another new password"),
    );
    let mut codes = [one.0.as_u16(), two.0.as_u16()];
    codes.sort_unstable();
    assert_eq!(codes, [204, 422]);
}

#[tokio::test]
async fn signing_out_everywhere_else_ends_an_open_password_reset() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let (_, step) = staff_login(&e, &mut c, "correct horse battery").await;
    let totp = json!({"challenge": step["challenge"], "code": totp_now(&staff.otpauth_uri)});
    let (st, _, _) = c
        .call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(totp))
        .await;
    assert_eq!(st, StatusCode::OK);
    let token = mailed_token(&e, staff.user_id).await;
    let path = "/api/v1/me/sessions/revoke-others";
    let (st, _, _) = c.call(&e.app, "POST", path, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_token_refused(&e, &mut c, &token).await;
}

#[tokio::test]
async fn an_account_is_recovered_even_when_the_queue_is_broken() {
    let e = env().await;
    let (mut c, _) = staff_client(&e).await;
    kit_db::sqlx::query("ALTER TABLE kit_jobs.jobs RENAME TO jobs_away")
        .execute(e.auth.db().pool())
        .await
        .expect("rename");
    mod_auth::reset_staff_totp(&e.auth, "boss@example.com")
        .await
        .expect("totp");
    mod_auth::set_staff_password(&e.auth, "boss@example.com", NEW_PASSWORD)
        .await
        .expect("password");
    let (st, _) = staff_login(&e, &mut c, NEW_PASSWORD).await;
    assert_eq!(st, StatusCode::OK);
}

/// Asks for a sign-in code of staff; the status and the answer.
async fn ask_code(e: &Env, c: &mut Client, email: &str) -> (StatusCode, Value) {
    let path = "/api/v1/auth/staff/code/request";
    let (st, v, _) = c
        .call(&e.app, "POST", path, Some(json!({"email": email})))
        .await;
    (st, v)
}

async fn give_code(e: &Env, c: &mut Client, email: &str, code: &str) -> (StatusCode, Value) {
    let path = "/api/v1/auth/staff/code/verify";
    let body = json!({"email": email, "code": code});
    let (st, v, _) = c.call(&e.app, "POST", path, Some(body)).await;
    (st, v)
}

/// Handles the newest request as the host does; the code of the mail, if one went out.
async fn mailed_code(e: &Env) -> Option<String> {
    let events = queued(e, mod_auth::STAFF_CODE_REQUESTED).await;
    let request = events.last().expect("a request")["request_id"]
        .as_str()
        .expect("id")
        .parse()
        .expect("uuid");
    let before = e.codes.sent.lock().expect("sent").len();
    mod_auth::send_staff_code(&e.auth, request)
        .await
        .expect("mail");
    let sent = e.codes.sent.lock().expect("sent");
    (sent.len() > before).then(|| sent.last().expect("a mail").code.clone())
}

fn assert_code_refused((st, v): (StatusCode, Value)) {
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"]["code"], "otp_invalid");
}

/// A code of as many digits that is not `code`.
fn another(code: &str) -> &'static str {
    if code == "000000" { "000001" } else { "000000" }
}

const BOSS: &str = "boss@example.com";

#[tokio::test]
async fn staff_sign_in_with_a_code_by_mail_and_the_second_factor() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    let (st, v) = ask_code(&e, &mut c, " Boss@Example.com ").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        v,
        json!({"cooldown_seconds": 60, "expires_in": 600, "length": 6, "channel": "email"})
    );
    // Nothing in the queue gives the code away, and none works before the mail is made.
    let events = queued(&e, mod_auth::STAFF_CODE_REQUESTED).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].as_object().expect("payload").len(), 1);
    let first = mailed_code(&e).await.expect("mail");
    let code = mailed_code(&e).await.expect("a retry sends again");
    {
        let sent = e.codes.sent.lock().expect("sent");
        assert_eq!(sent[1].to, BOSS);
        let shown = format!("{:?}", sent[1]);
        assert!(!shown.contains(&code) && !shown.contains("boss"), "{shown}");
    }
    assert_eq!(e.sender.count(), 0);
    if first != code {
        assert_code_refused(give_code(&e, &mut c, BOSS, &first).await);
    }

    let (st, step) = give_code(&e, &mut c, BOSS, &code).await;
    assert_eq!((st, &step["totp_required"]), (StatusCode::OK, &json!(true)));
    assert!(!c.cookies.contains_key("sessionid"));
    assert_code_refused(give_code(&e, &mut c, BOSS, &code).await);
    assert_eq!(mailed_code(&e).await, None, "a used request sends nothing");

    let totp = json!({"challenge": step["challenge"], "code": totp_now(&staff.otpauth_uri)});
    let (st, _, _) = c
        .call(&e.app, "POST", "/api/v1/auth/staff/totp", Some(totp))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(c.cookies.contains_key("sessionid"));
    let pool = e.auth.db().pool();
    let detail: Value = kit_db::sqlx::query_scalar(
        "SELECT detail FROM auth.admin_audit WHERE action = 'staff.first_factor' AND actor_id = $1",
    )
    .bind(staff.user_id)
    .fetch_one(pool)
    .await
    .expect("audit");
    assert_eq!(detail, json!({"method": "email_code"}));
    // The method of a session names a factor of the host only.
    let method: Option<String> =
        kit_db::sqlx::query_scalar("SELECT method FROM auth.sessions WHERE kind = 'staff'")
            .fetch_one(pool)
            .await
            .expect("session");
    assert_eq!(method, None);
}

/// What a stranger sees who asks for codes and guesses until the limit of the network, with what happens in between.
async fn strangers_view(
    e: &Env,
    net: u8,
    email: &str,
    between: impl AsyncFn(&Env),
) -> Vec<(StatusCode, Value, Value)> {
    let mut c = Client {
        ip: Some(format!("203.0.{net}.7")),
        ..Client::default()
    };
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    let mut got = Vec::new();
    for round in 0..3 {
        for _ in 0..2 {
            let (st, v) = ask_code(e, &mut c, email).await;
            got.push((st, v["error"]["code"].clone(), v["length"].clone()));
        }
        // The next code without waiting a minute for it.
        kit_db::sqlx::query("DELETE FROM auth.rate_limits WHERE key LIKE 'otp-cool:%'")
            .execute(e.auth.db().pool())
            .await
            .expect("cooldown");
        for guess in 0..4 {
            if (round, guess) == (1, 1) {
                between(e).await;
            }
            let (st, v) = give_code(e, &mut c, email, "000000").await;
            got.push((st, v["error"]["code"].clone(), Value::Null));
        }
    }
    got
}

#[tokio::test]
async fn a_code_for_staff_tells_nobody_which_accounts_exist() {
    let e = env().await;
    let (_, staff) = staff_client(&e).await;
    let pool = e.auth.db().pool();
    let quiet = async |_: &Env| {};
    let nobody = strangers_view(&e, 1, "nobody@example.com", quiet).await;
    assert_eq!(queued(&e, mod_auth::STAFF_CODE_REQUESTED).await.len(), 0);
    assert_eq!(nobody[0].0, StatusCode::OK);
    assert_eq!(nobody[1].0, StatusCode::TOO_MANY_REQUESTS);
    // Ten guesses from one network, and then no more.
    assert_eq!(nobody[15].0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(nobody[16].0, StatusCode::TOO_MANY_REQUESTS);

    assert_eq!(strangers_view(&e, 2, BOSS, quiet).await, nobody);
    clear_limits(&e).await;
    // The owner ends all codes in the middle of it, as a sign-in does.
    let recovered = async |e: &Env| {
        mod_auth::set_staff_password(&e.auth, BOSS, "correct horse battery")
            .await
            .expect("password");
    };
    assert_eq!(strangers_view(&e, 3, BOSS, recovered).await, nobody);
    clear_limits(&e).await;
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(staff.user_id)
        .execute(pool)
        .await
        .expect("block");
    let before = queued(&e, mod_auth::STAFF_CODE_REQUESTED).await.len();
    assert_eq!(strangers_view(&e, 4, BOSS, quiet).await, nobody);
    let after = queued(&e, mod_auth::STAFF_CODE_REQUESTED).await.len();
    assert_eq!(after, before);
    assert_eq!(mailed_code(&e).await, None);
}

#[tokio::test]
async fn one_network_does_not_use_up_the_guesses_of_all() {
    let e = env().await;
    let _ = staff_client(&e).await;
    let mut c = Client {
        ip: Some("203.0.113.7".into()),
        ..Client::default()
    };
    c.call(&e.app, "GET", "/api/v1/public/config", None).await;
    for _ in 0..5 {
        assert_eq!(ask_code(&e, &mut c, BOSS).await.0, StatusCode::OK);
        kit_db::sqlx::query("DELETE FROM auth.rate_limits WHERE key LIKE 'otp-%'")
            .execute(e.auth.db().pool())
            .await
            .expect("limits");
    }
    let stored: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.otp_challenges WHERE purpose = 'staff_login'",
    )
    .fetch_one(e.auth.db().pool())
    .await
    .expect("codes");
    assert_eq!(stored, 1);
    // Of the requests before the last one no mail goes out.
    let events = queued(&e, mod_auth::STAFF_CODE_REQUESTED).await;
    assert_eq!(events.len(), 5);
    let id = |v: &Value| v["request_id"].as_str().expect("id").parse().expect("uuid");
    let mut sent = 0;
    for event in &events {
        mod_auth::send_staff_code(&e.auth, id(event))
            .await
            .expect("send");
        sent = e.codes.sent.lock().expect("sent").len();
    }
    assert_eq!(sent, 1);
}

#[tokio::test]
async fn an_address_that_is_none_gets_no_code() {
    let e = env().await;
    let (mut c, _) = staff_client(&e).await;
    for answer in [
        ask_code(&e, &mut c, "boss").await,
        give_code(&e, &mut c, "boss", "123456").await,
    ] {
        assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(answer.1["error"]["code"], "validation_failed");
    }
}

#[tokio::test]
async fn a_code_for_staff_dies_with_wrong_tries_with_time_and_with_a_recovery() {
    let e = env().await;
    let (mut c, _) = staff_client(&e).await;
    let pool = e.auth.db().pool();
    let mut fresh = async || {
        kit_db::sqlx::query("DELETE FROM auth.rate_limits")
            .execute(pool)
            .await
            .expect("limits");
        assert_eq!(ask_code(&e, &mut c, BOSS).await.0, StatusCode::OK);
        let code = mailed_code(&e).await.expect("mail");
        (code, c.cookies.clone())
    };
    let (code, cookies) = fresh().await;
    let mut other = Client {
        cookies,
        ..Client::default()
    };
    for _ in 0..5 {
        assert_code_refused(give_code(&e, &mut other, BOSS, another(&code)).await);
    }
    assert_code_refused(give_code(&e, &mut other, BOSS, &code).await);

    let (code, _) = fresh().await;
    kit_db::sqlx::query("UPDATE auth.otp_challenges SET expires_at = now() - interval '1 second'")
        .execute(pool)
        .await
        .expect("expire");
    assert_code_refused(give_code(&e, &mut other, BOSS, &code).await);
    assert_eq!(mailed_code(&e).await, None);

    let (code, _) = fresh().await;
    mod_auth::set_staff_password(&e.auth, BOSS, "correct horse battery")
        .await
        .expect("password");
    assert_code_refused(give_code(&e, &mut other, BOSS, &code).await);
    assert_eq!(mailed_code(&e).await, None);

    let (code, _) = fresh().await;
    mod_auth::change_staff_email(&e.auth, BOSS, "new@example.com")
        .await
        .expect("e-mail");
    for email in [BOSS, "new@example.com"] {
        assert_code_refused(give_code(&e, &mut other, email, &code).await);
    }
    let open: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.otp_challenges WHERE purpose = 'staff_login' AND consumed_at IS NULL",
    )
    .fetch_one(pool)
    .await
    .expect("codes");
    assert_eq!(open, 0, "also those to the old address");
}

#[tokio::test]
async fn codes_for_staff_and_for_customers_do_not_mix() {
    let e = env().await;
    let (mut c, _) = staff_client(&e).await;
    assert_eq!(ask_code(&e, &mut c, BOSS).await.0, StatusCode::OK);
    let code = mailed_code(&e).await.expect("mail");
    let body = json!({"email": BOSS, "code": code});
    let (st, _, _) = c
        .call(&e.app, "POST", "/api/v1/auth/otp/verify", Some(body))
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    clear_limits(&e).await;
    let body = json!({"email": BOSS});
    let (st, _, _) = c
        .call(&e.app, "POST", "/api/v1/auth/otp/request", Some(body))
        .await;
    assert_eq!(st, StatusCode::OK);
    let customers = code_for(&e, Identifier::Email(BOSS.into()));
    if customers != code {
        assert_code_refused(give_code(&e, &mut c, BOSS, &customers).await);
    }
    assert_eq!(give_code(&e, &mut c, BOSS, &code).await.0, StatusCode::OK);
}

#[tokio::test]
async fn too_many_second_factors_hold_up_a_sign_in_by_code_and_keep_the_code() {
    let e = env().await;
    let (mut c, staff) = staff_client(&e).await;
    assert_eq!(ask_code(&e, &mut c, BOSS).await.0, StatusCode::OK);
    let code = mailed_code(&e).await.expect("mail");
    kit_db::sqlx::query(
        "INSERT INTO auth.rate_limits (key, window_start, count) VALUES ('staff-2fa:' || $1::text, now(), 20)",
    )
    .bind(staff.user_id)
    .execute(e.auth.db().pool())
    .await
    .expect("lock");
    let (st, _) = give_code(&e, &mut c, BOSS, &code).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    clear_limits(&e).await;
    assert_eq!(give_code(&e, &mut c, BOSS, &code).await.0, StatusCode::OK);
}
