//! Staff passkeys. The authenticator is `SoftPasskey` from
//! webauthn-authenticator-rs: it signs real attestations and assertions, so every check of
//! webauthn-rs runs for real. Requests go through the real router, layers included.

#[path = "support/source_roles.rs"]
mod source_roles;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    middleware,
};
use http_body_util::BodyExt;
use kit_api::Api;
use kit_db::{Uuid, testing::TestDb};
use mod_auth::{AppMeta, Auth, AuthConfig, Branding, MemorySender, OtpPolicy, WebauthnConfig};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
use webauthn_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse, Url};

const CSRF: &str = "csrf-test-token";
const PASSWORD: &str = "correct horse battery";
const ORIGIN: &str = "https://panel.test";

struct Env {
    db: TestDb,
    auth: Auth,
    app: Router,
}

async fn env() -> Env {
    env_with(true).await
}

async fn env_with(passkeys: bool) -> Env {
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
            name: "Test Brand".into(),
            logo: None,
        },
        locales: vec!["fa".into()],
        features: BTreeMap::new(),
        known_permissions: vec!["admin.access".into(), "orders.view".into()],
        client_ip_header: "x-real-ip".into(),
        telegram: None,
    };
    kit_jobs::migrate(db.db().pool()).await.expect("kit_jobs");
    let mut auth =
        Auth::new(db.db().clone(), cfg, Arc::new(MemorySender::default())).expect("auth");
    if passkeys {
        auth = auth
            .with_webauthn(&WebauthnConfig::new("panel.test", ORIGIN, "Test Brand"))
            .expect("webauthn");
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
    Env { db, auth, app }
}

/// A staff account with a known password and TOTP secret.
struct Staff {
    id: Uuid,
    email: String,
    secret: Vec<u8>,
    /// Cookie token of a session opened directly (as after a TOTP login).
    session: String,
}

impl Env {
    fn pool(&self) -> &kit_db::sqlx::PgPool {
        self.db.db().pool()
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        session: Option<&str>,
    ) -> (StatusCode, Value, Vec<String>) {
        let mut cookie = format!("csrftoken={CSRF}");
        if let Some(t) = session {
            cookie.push_str(&format!("; sessionid={t}"));
        }
        let b = Request::builder()
            .method(method)
            .uri(path)
            .header("x-real-ip", "10.0.0.1")
            .header(header::COOKIE, cookie)
            .header("x-csrftoken", CSRF);
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .expect("request");
        let resp = self.app.clone().oneshot(req).await.expect("response");
        let (parts, body) = resp.into_parts();
        let set: Vec<String> = parts
            .headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().expect("ascii").to_owned())
            .collect();
        // Every session here is one of staff: its cookie lasts as long as such a session ever can.
        let seven_days = format!("Max-Age={};", 7 * 86_400);
        for c in set.iter().filter(|c| c.starts_with("sessionid=")) {
            assert!(c.contains(&seven_days), "{c}");
        }
        let bytes = body.collect().await.expect("body").to_bytes();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json")
        };
        (parts.status, v, set)
    }

    async fn staff(&self, email: &str) -> Staff {
        let created = mod_auth::create_staff(&self.auth, email, PASSWORD, &["owner"])
            .await
            .expect("staff");
        let session = self.new_session(created.user_id, "staff").await;
        Staff {
            id: created.user_id,
            email: email.to_owned(),
            secret: secret_of(&created.otpauth_uri),
            session,
        }
    }

    async fn new_session(&self, user: Uuid, kind: &str) -> String {
        let token = format!("tok-{}", kit_db::new_id().simple());
        kit_db::sqlx::query(
            "INSERT INTO auth.sessions (id, token_hash, user_id, kind, expires_at)
             VALUES ($1, $2, $3, $4, now() + interval '1 day')",
        )
        .bind(kit_db::new_id())
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(user)
        .bind(kind)
        .execute(self.pool())
        .await
        .expect("session");
        token
    }

    /// A TOTP code the server has not seen yet (the replay step is reset first: the tests act
    /// faster than the 30 second step).
    async fn code(&self, s: &Staff) -> String {
        kit_db::sqlx::query(
            "UPDATE auth.staff_credentials SET totp_last_step = 0 WHERE user_id = $1",
        )
        .bind(s.id)
        .execute(self.pool())
        .await
        .expect("reset step");
        totp(&s.secret)
    }

    /// Adds a passkey through the API; returns the list view.
    async fn register(&self, s: &Staff, soft: &mut SoftPasskey, nickname: &str) -> Value {
        let (st, begin, _) = self.begin_register(s, &s.session).await;
        assert_eq!(st, StatusCode::OK, "{begin}");
        let cred = soft
            .do_registration(origin(), creation(&begin))
            .expect("soft register");
        let (st, v, _) = self
            .call(
                "POST",
                "/api/v1/me/passkeys/register/finish",
                Some(
                    json!({"challenge_id": begin["challenge_id"], "nickname": nickname,
                            "credential": serde_json::to_value(&cred).expect("json")}),
                ),
                Some(&s.session),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        v
    }

    async fn begin_register(&self, s: &Staff, session: &str) -> (StatusCode, Value, Vec<String>) {
        let code = self.code(s).await;
        self.call(
            "POST",
            "/api/v1/me/passkeys/register/begin",
            Some(json!({"code": code})),
            Some(session),
        )
        .await
    }

    /// Password step; returns the sign-in challenge answer.
    async fn password_step(&self, s: &Staff) -> Value {
        let (st, v, _) = self
            .call(
                "POST",
                "/api/v1/auth/staff/login",
                Some(json!({"email": s.email, "password": PASSWORD})),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v
    }

    async fn login_begin(&self, challenge: &str) -> (StatusCode, Value) {
        let (st, v, _) = self
            .call(
                "POST",
                "/api/v1/auth/staff/webauthn/begin",
                Some(json!({"challenge": challenge})),
                None,
            )
            .await;
        (st, v)
    }

    async fn login_finish(
        &self,
        challenge: &str,
        challenge_id: &Value,
        credential: Value,
    ) -> (StatusCode, Value, Vec<String>) {
        self.call(
            "POST",
            "/api/v1/auth/staff/webauthn/finish",
            Some(json!({"challenge": challenge, "challenge_id": challenge_id, "credential": credential})),
            None,
        )
        .await
    }

    /// Password step, passkey begin and the authenticator's answer, not yet sent.
    async fn assertion(&self, s: &Staff, soft: &mut SoftPasskey) -> (String, Value, Value) {
        let challenge = self.password_step(s).await["challenge"]
            .as_str()
            .expect("challenge")
            .to_owned();
        let (st, begin) = self.login_begin(&challenge).await;
        assert_eq!(st, StatusCode::OK, "{begin}");
        let cred = soft
            .do_authentication(origin(), request(&begin))
            .expect("soft authenticate");
        (
            challenge,
            begin["challenge_id"].clone(),
            serde_json::to_value(&cred).expect("json"),
        )
    }

    async fn count(&self, sql: &str, id: Uuid) -> i64 {
        kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(id)
            .fetch_one(self.pool())
            .await
            .expect("count")
    }

    async fn audits(&self, action: &str, target: Uuid) -> Vec<Value> {
        kit_db::sqlx::query_scalar(
            "SELECT detail FROM auth.admin_audit WHERE action = $1 AND target_id = $2 ORDER BY created_at",
        )
        .bind(action)
        .bind(target)
        .fetch_all(self.pool())
        .await
        .expect("audits")
    }
}

fn origin() -> Url {
    Url::parse(ORIGIN).expect("url")
}

fn creation(begin: &Value) -> CreationChallengeResponse {
    serde_json::from_value(begin["options"].clone()).expect("creation options")
}

fn request(begin: &Value) -> RequestChallengeResponse {
    serde_json::from_value(begin["options"].clone()).expect("request options")
}

fn secret_of(uri: &str) -> Vec<u8> {
    let b32 = uri
        .split("secret=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .expect("secret");
    let (mut bits, mut buf, mut out) = (0u32, 0u32, Vec::new());
    for ch in b32.bytes() {
        let v = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .iter()
            .position(|c| *c == ch)
            .expect("b32") as u32;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            out.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    out
}

/// RFC 6238, independent of the crate under test.
fn totp(secret: &[u8]) -> String {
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

fn code_of(v: &Value) -> Option<&str> {
    v["error"]["code"].as_str()
}

fn id_of(v: &Value) -> String {
    v["id"].as_str().expect("id").to_owned()
}

// ---- round trip --------------------------------------------------------------------------------

#[tokio::test]
async fn register_then_sign_in_with_the_passkey_as_second_factor() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);

    let (st, v, _) = e
        .call("GET", "/api/v1/me/passkeys", None, Some(&s.session))
        .await;
    assert_eq!((st, v["count"].as_i64()), (StatusCode::OK, Some(0)));

    let view = e.register(&s, &mut soft, "  Office key ").await;
    assert_eq!(view["nickname"], "Office key");
    assert_eq!(view["last_used_at"], Value::Null);

    // Listing: the view's fields only; nothing that looks like key material.
    let (_, list, _) = e
        .call("GET", "/api/v1/me/passkeys", None, Some(&s.session))
        .await;
    assert_eq!(list["count"], 1);
    let item = list["results"][0].as_object().expect("item");
    let mut keys: Vec<&str> = item.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "backup_eligible",
            "backup_state",
            "created_at",
            "id",
            "last_used_at",
            "nickname"
        ]
    );
    let register_audit = e.audits("staff.passkey_register", s.id).await;
    assert_eq!(register_audit, vec![json!({"passkey_id": view["id"]})]);

    // The stored columns follow the credential.
    let (counter, eligible): (i64, bool) = kit_db::sqlx::query_as(
        "SELECT sign_count, backup_eligible FROM auth.webauthn_credentials WHERE user_id = $1",
    )
    .bind(s.id)
    .fetch_one(e.pool())
    .await
    .expect("row");
    assert_eq!((counter, eligible), (0, false));

    // Sign in: password step says a passkey is available, then the passkey replaces TOTP.
    let step1 = e.password_step(&s).await;
    assert_eq!(step1["webauthn_available"], true);
    assert_eq!(step1["totp_required"], true);
    let challenge = step1["challenge"].as_str().expect("challenge");
    let (st, begin) = e.login_begin(challenge).await;
    assert_eq!(st, StatusCode::OK, "{begin}");
    let cred = soft
        .do_authentication(origin(), request(&begin))
        .expect("assertion");
    let (st, me, cookies) = e
        .login_finish(
            challenge,
            &begin["challenge_id"],
            serde_json::to_value(&cred).expect("json"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["session_kind"], "staff");
    assert!(me["permissions"].as_array().is_some_and(|p| !p.is_empty()));
    let session = cookies
        .iter()
        .find_map(|c| c.strip_prefix("sessionid="))
        .and_then(|c| c.split(';').next())
        .expect("session cookie")
        .to_owned();
    let (st, me2, _) = e.call("GET", "/api/v1/me", None, Some(&session)).await;
    assert_eq!(
        (st, me2["session_kind"].as_str()),
        (StatusCode::OK, Some("staff"))
    );

    // Counter, last use and audit were updated; the sign-in challenge is spent.
    let (counter, used): (i64, bool) = kit_db::sqlx::query_as(
        "SELECT sign_count, last_used_at IS NOT NULL FROM auth.webauthn_credentials WHERE user_id = $1",
    )
    .bind(s.id)
    .fetch_one(e.pool())
    .await
    .expect("row");
    assert!(used);
    assert!(counter >= 1, "counter {counter}");
    assert_eq!(
        e.audits("staff.passkey_use", s.id).await,
        vec![json!({"passkey_id": view["id"]})]
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.staff_challenges WHERE user_id = $1",
            s.id
        )
        .await,
        0
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1",
            s.id
        )
        .await,
        0
    );

    // A second sign-in works and the counter keeps growing (the update was persisted).
    let (challenge, id, cred) = e.assertion(&s, &mut soft).await;
    let (st, _, _) = e.login_finish(&challenge, &id, cred).await;
    assert_eq!(st, StatusCode::OK);
    let counter2: i64 = kit_db::sqlx::query_scalar(
        "SELECT sign_count FROM auth.webauthn_credentials WHERE user_id = $1",
    )
    .bind(s.id)
    .fetch_one(e.pool())
    .await
    .expect("counter");
    assert!(counter2 > counter, "{counter2} > {counter}");

    // Nothing sensitive in any audit row.
    let all: Vec<Value> = kit_db::sqlx::query_scalar(
        "SELECT detail FROM auth.admin_audit WHERE action LIKE 'staff.passkey%'",
    )
    .fetch_all(e.pool())
    .await
    .expect("audit");
    assert!(
        all.iter()
            .all(|d| d.as_object().is_some_and(|o| o.keys().eq(["passkey_id"])))
    );
}

#[tokio::test]
async fn rename_is_scoped_to_the_owner_and_validated() {
    let e = env().await;
    let (a, b) = (
        e.staff("a@example.com").await,
        e.staff("b@example.com").await,
    );
    let view = e.register(&a, &mut SoftPasskey::new(true), "First").await;
    let path = format!("/api/v1/me/passkeys/{}", id_of(&view));
    let (st, v, _) = e
        .call(
            "PATCH",
            &path,
            Some(json!({"nickname": "Renamed"})),
            Some(&a.session),
        )
        .await;
    assert_eq!(
        (st, v["nickname"].as_str()),
        (StatusCode::OK, Some("Renamed"))
    );
    let (st, v, _) = e
        .call(
            "PATCH",
            &path,
            Some(json!({"nickname": "  "})),
            Some(&a.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed"))
    );
    // Someone else's id is a plain 404, and nothing changed.
    let (st, _, _) = e
        .call(
            "PATCH",
            &path,
            Some(json!({"nickname": "Hijack"})),
            Some(&b.session),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, list, _) = e
        .call("GET", "/api/v1/me/passkeys", None, Some(&b.session))
        .await;
    assert_eq!(list["count"], 0);
    let (_, list, _) = e
        .call("GET", "/api/v1/me/passkeys", None, Some(&a.session))
        .await;
    assert_eq!(list["results"][0]["nickname"], "Renamed");
}

// ---- challenges: single use, TTL, binding ----------------------------------------------------------

#[tokio::test]
async fn registration_challenge_is_single_use_and_expires() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    let (_, begin, _) = e.begin_register(&s, &s.session).await;
    let cred = serde_json::to_value(
        soft.do_registration(origin(), creation(&begin))
            .expect("register"),
    )
    .expect("json");
    let finish =
        |id: Value, cred: Value| json!({"challenge_id": id, "nickname": "k", "credential": cred});
    let path = "/api/v1/me/passkeys/register/finish";
    let (st, v, _) = e
        .call(
            "POST",
            path,
            Some(finish(begin["challenge_id"].clone(), cred.clone())),
            Some(&s.session),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    // Replay of the very same answer: the challenge is gone.
    let (st, v, _) = e
        .call(
            "POST",
            path,
            Some(finish(begin["challenge_id"].clone(), cred.clone())),
            Some(&s.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
    let count = e
        .count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            s.id,
        )
        .await;
    assert_eq!(count, 1);

    // TTL: an expired ceremony is refused (its row is swept by the next begin).
    let (_, begin, _) = e.begin_register(&s, &s.session).await;
    kit_db::sqlx::query(
        "UPDATE auth.webauthn_challenges SET expires_at = now() - interval '1 second'",
    )
    .execute(e.pool())
    .await
    .expect("age");
    let cred = serde_json::to_value(
        SoftPasskey::new(true)
            .do_registration(origin(), creation(&begin))
            .expect("register"),
    )
    .expect("json");
    let (st, v, _) = e
        .call(
            "POST",
            path,
            Some(finish(begin["challenge_id"].clone(), cred)),
            Some(&s.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
    let (_, _, _) = e.begin_register(&s, &s.session).await;
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1",
            s.id
        )
        .await,
        1
    );
}

#[tokio::test]
async fn an_invalid_answer_still_spends_the_registration_challenge() {
    let e = env().await;
    let (a, b) = (
        e.staff("a@example.com").await,
        e.staff("b@example.com").await,
    );
    let (_, begin_a, _) = e.begin_register(&a, &a.session).await;
    let (_, begin_b, _) = e.begin_register(&b, &b.session).await;
    let cred_a = serde_json::to_value(
        SoftPasskey::new(true)
            .do_registration(origin(), creation(&begin_a))
            .expect("register"),
    )
    .expect("json");
    // A genuine attestation, but for B's challenge: well formed, never valid for A's.
    let cred_b = serde_json::to_value(
        SoftPasskey::new(true)
            .do_registration(origin(), creation(&begin_b))
            .expect("register"),
    )
    .expect("json");
    let path = "/api/v1/me/passkeys/register/finish";
    let body = |cred: &Value| json!({"challenge_id": begin_a["challenge_id"], "nickname": "k", "credential": cred});
    let (st, v, _) = e
        .call("POST", path, Some(body(&cred_b)), Some(&a.session))
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("webauthn_invalid"))
    );
    // The ceremony is spent: even A's own good answer is refused now, and nothing is stored.
    let (st, v, _) = e
        .call("POST", path, Some(body(&cred_a)), Some(&a.session))
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            a.id
        )
        .await,
        0
    );
    // A malformed body is a plain 422 (refused before any state is read).
    let (st, v, _) = e
        .call(
            "POST",
            path,
            Some(json!({"challenge_id": "x", "nickname": "k", "credential": {"id": "x"}})),
            Some(&a.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("webauthn_invalid"))
    );
}

#[tokio::test]
async fn sign_in_assertion_cannot_be_replayed_or_used_on_another_sign_in() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "k").await;

    let (challenge, id, cred) = e.assertion(&s, &mut soft).await;
    let (st, _, _) = e.login_finish(&challenge, &id, cred.clone()).await;
    assert_eq!(st, StatusCode::OK);
    // The same request again: the password-step challenge and the ceremony are both gone.
    let (st, v, cookies) = e.login_finish(&challenge, &id, cred.clone()).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("challenge_expired"))
    );
    assert!(cookies.iter().all(|c| !c.starts_with("sessionid=")));

    // The old assertion against a fresh sign-in and a fresh ceremony: wrong challenge inside the
    // signed data, so it fails and spends one attempt of the new sign-in.
    let challenge2 = e.password_step(&s).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    let (_, begin2) = e.login_begin(&challenge2).await;
    let (st, v, cookies) = e
        .login_finish(&challenge2, &begin2["challenge_id"], cred.clone())
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("webauthn_invalid"))
    );
    assert!(cookies.iter().all(|c| !c.starts_with("sessionid=")));
    let attempts: i32 =
        kit_db::sqlx::query_scalar("SELECT attempts FROM auth.staff_challenges WHERE user_id = $1")
            .bind(s.id)
            .fetch_one(e.pool())
            .await
            .expect("attempts");
    assert_eq!(attempts, 1);
    // That ceremony is spent too, even though the answer was wrong.
    let (st, v, _) = e
        .login_finish(&challenge2, &begin2["challenge_id"], cred)
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
}

#[tokio::test]
async fn an_account_blocked_after_the_password_step_cannot_finish_with_a_passkey() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "key").await;
    let (challenge, id, cred) = e.assertion(&s, &mut soft).await;
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(s.id)
        .execute(e.pool())
        .await
        .expect("block");
    let (st, v, cookies) = e.login_finish(&challenge, &id, cred).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("challenge_expired"))
    );
    assert!(cookies.iter().all(|c| !c.starts_with("sessionid=")));
}

#[tokio::test]
async fn failed_passkey_attempts_share_the_five_attempt_cap_with_totp() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "k").await;
    let challenge = e.password_step(&s).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    for _ in 0..5 {
        let (st, begin) = e.login_begin(&challenge).await;
        assert_eq!(st, StatusCode::OK);
        let (st, v, _) = e
            .login_finish(&challenge, &begin["challenge_id"], json!({"id": "x"}))
            .await;
        // Malformed bodies are refused before any state is touched; a well-formed wrong answer
        // is what spends attempts.
        assert_eq!(
            (st, code_of(&v)),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("webauthn_invalid"))
        );
        let stale = soft
            .do_authentication(origin(), request(&begin))
            .expect("assertion");
        let mut forged = serde_json::to_value(&stale).expect("json");
        // Break the signature: still well-formed, never valid.
        let sig = forged["response"]["signature"]
            .as_str()
            .expect("sig")
            .to_owned();
        forged["response"]["signature"] = json!(format!("{}AAAA", &sig[..sig.len() - 4]));
        let (st, v, _) = e
            .login_finish(&challenge, &begin["challenge_id"], forged)
            .await;
        assert_eq!(
            (st, code_of(&v)),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("webauthn_invalid"))
        );
    }
    // Five spent: the sign-in is closed for the passkey and for TOTP alike.
    let (st, v) = e.login_begin(&challenge).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("challenge_expired"))
    );
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": totp(&s.secret)})),
            None,
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("challenge_expired"))
    );
}

#[tokio::test]
async fn failed_passkeys_count_against_the_account_over_sign_ins() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "k").await;
    // Four sign-ins with five wrong answers each.
    for _ in 0..4 {
        let challenge = e.password_step(&s).await["challenge"]
            .as_str()
            .expect("c")
            .to_owned();
        for _ in 0..5 {
            let (st, begin) = e.login_begin(&challenge).await;
            assert_eq!(st, StatusCode::OK, "{begin}");
            let answer = soft
                .do_authentication(origin(), request(&begin))
                .expect("assertion");
            let mut forged = serde_json::to_value(&answer).expect("json");
            let sig = forged["response"]["signature"]
                .as_str()
                .expect("sig")
                .to_owned();
            forged["response"]["signature"] = json!(format!("{}AAAA", &sig[..sig.len() - 4]));
            let (st, _, _) = e
                .login_finish(&challenge, &begin["challenge_id"], forged)
                .await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        }
        // The limits per client address are not what this test is about.
        kit_db::sqlx::query("DELETE FROM auth.rate_limits WHERE key NOT LIKE 'staff-2fa:%'")
            .execute(e.pool())
            .await
            .expect("limits");
    }
    // The right passkey and the right code are refused alike now, although this database has no job queue
    // to take the event about it.
    let challenge = e.password_step(&s).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    let (st, begin) = e.login_begin(&challenge).await;
    let st = if st == StatusCode::OK {
        let answer = soft
            .do_authentication(origin(), request(&begin))
            .expect("assertion");
        e.login_finish(
            &challenge,
            &begin["challenge_id"],
            serde_json::to_value(&answer).expect("json"),
        )
        .await
        .0
    } else {
        st
    };
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": e.code(&s).await})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
}

// ---- who may finish a ceremony --------------------------------------------------------------------

#[tokio::test]
async fn ceremonies_are_bound_to_the_user_and_the_session() {
    let e = env().await;
    let (a, b) = (
        e.staff("a@example.com").await,
        e.staff("b@example.com").await,
    );
    let mut soft_a = SoftPasskey::new(true);
    let mut soft_b = SoftPasskey::new(true);

    // Registration: B (or A's other session) cannot finish A's ceremony.
    let (_, begin, _) = e.begin_register(&a, &a.session).await;
    let cred = serde_json::to_value(
        soft_a
            .do_registration(origin(), creation(&begin))
            .expect("register"),
    )
    .expect("json");
    let body = json!({"challenge_id": begin["challenge_id"], "nickname": "k", "credential": cred});
    let path = "/api/v1/me/passkeys/register/finish";
    let (st, v, _) = e
        .call("POST", path, Some(body.clone()), Some(&b.session))
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
    let other_session = e.new_session(a.id, "staff").await;
    let (st, v, _) = e
        .call("POST", path, Some(body.clone()), Some(&other_session))
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
    // The refused attempts did not burn A's ceremony: A still finishes it.
    let (st, v, _) = e.call("POST", path, Some(body), Some(&a.session)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            b.id
        )
        .await,
        0
    );

    // Sign-in: B's passkey and ceremony cannot complete A's password step.
    e.register(&b, &mut soft_b, "bk").await;
    let (_, _, cred_b) = e.assertion(&b, &mut soft_b).await;
    let challenge_b = e.password_step(&b).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    let (_, begin_b) = e.login_begin(&challenge_b).await;
    let challenge_a = e.password_step(&a).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    let (st, v, cookies) = e
        .login_finish(&challenge_a, &begin_b["challenge_id"], cred_b)
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("webauthn_challenge_expired")
        )
    );
    assert!(cookies.iter().all(|c| !c.starts_with("sessionid=")));
    // B's ceremonies, one for each of B's sign-ins, are still there for B.
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1",
            b.id
        )
        .await,
        2
    );
}

#[tokio::test]
async fn only_staff_sessions_may_use_the_passkey_endpoints() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    // A customer account and a customer session.
    let customer = kit_db::new_id();
    kit_db::sqlx::query("INSERT INTO auth.users (id) VALUES ($1)")
        .bind(customer)
        .execute(e.pool())
        .await
        .expect("customer");
    let ctoken = e.new_session(customer, "customer").await;
    // A staff user in a customer-kind session is no better.
    let stoken_customer_kind = e.new_session(s.id, "customer").await;

    let code = json!({"code": e.code(&s).await});
    let cases = [
        (
            "POST",
            "/api/v1/me/passkeys/register/begin",
            Some(code.clone()),
        ),
        (
            "POST",
            "/api/v1/me/passkeys/register/finish",
            Some(json!({"challenge_id": "x", "nickname": "k", "credential": {}})),
        ),
        ("GET", "/api/v1/me/passkeys", None),
        (
            "PATCH",
            "/api/v1/me/passkeys/0190c0de-0000-7000-8000-000000000001",
            Some(json!({"nickname": "k"})),
        ),
        (
            "POST",
            "/api/v1/me/passkeys/0190c0de-0000-7000-8000-000000000001/delete",
            Some(code),
        ),
    ];
    for (method, path, body) in cases {
        let (st, v, _) = e.call(method, path, body.clone(), None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{method} {path} anonymous");
        for token in [&ctoken, &stoken_customer_kind] {
            let (st, v, _) = e.call(method, path, body.clone(), Some(token)).await;
            assert_eq!(
                (st, code_of(&v)),
                (StatusCode::FORBIDDEN, Some("session_required")),
                "{method} {path}"
            );
        }
        let _ = v;
    }
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1",
            customer
        )
        .await,
        0
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            customer
        )
        .await,
        0
    );
}

#[tokio::test]
async fn adding_a_passkey_needs_a_fresh_authenticator_code() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let path = "/api/v1/me/passkeys/register/begin";
    let (st, v, _) = e
        .call(
            "POST",
            path,
            Some(json!({"code": "000000"})),
            Some(&s.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("totp_invalid"))
    );
    let code = e.code(&s).await;
    let (st, _, _) = e
        .call("POST", path, Some(json!({"code": code})), Some(&s.session))
        .await;
    assert_eq!(st, StatusCode::OK);
    // The same code twice: the step is used up.
    let (st, v, _) = e
        .call("POST", path, Some(json!({"code": code})), Some(&s.session))
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("totp_invalid"))
    );
}

// ---- delete and its guard ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_needs_a_fresh_code_and_is_audited() {
    let e = env().await;
    let (s, other) = (
        e.staff("boss@example.com").await,
        e.staff("b@example.com").await,
    );
    let view = e.register(&s, &mut SoftPasskey::new(true), "k").await;
    let path = format!("/api/v1/me/passkeys/{}/delete", id_of(&view));

    let (st, v, _) = e
        .call(
            "POST",
            &path,
            Some(json!({"code": "000000"})),
            Some(&s.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("totp_invalid"))
    );
    let (st, v, _) = e
        .call("POST", &path, Some(json!({})), Some(&s.session))
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            s.id
        )
        .await,
        1
    );

    // Someone else's staff cannot delete it, even with a valid code of their own.
    let code = e.code(&other).await;
    let (st, _, _) = e
        .call(
            "POST",
            &path,
            Some(json!({"code": code})),
            Some(&other.session),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let code = e.code(&s).await;
    let (st, _, _) = e
        .call("POST", &path, Some(json!({"code": code})), Some(&s.session))
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            s.id
        )
        .await,
        0
    );
    assert_eq!(
        e.audits("staff.passkey_delete", s.id).await,
        vec![json!({"passkey_id": view["id"]})]
    );
    // Gone: a second delete is a 404.
    let code = e.code(&s).await;
    let (st, _, _) = e
        .call("POST", &path, Some(json!({"code": code})), Some(&s.session))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Sign-in with no passkey left.
    // Absent means false.
    assert!(
        e.password_step(&s)
            .await
            .get("webauthn_available")
            .is_none()
    );
    let challenge = e.password_step(&s).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    let (st, v) = e.login_begin(&challenge).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("passkey_none"))
    );
}

#[tokio::test]
async fn the_last_second_factor_is_never_removed() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let (v1, v2) = (
        e.register(&s, &mut SoftPasskey::new(true), "one").await,
        e.register(&s, &mut SoftPasskey::new(true), "two").await,
    );
    let del = |v: &Value| format!("/api/v1/me/passkeys/{}/delete", id_of(v));

    // Accounts always keep TOTP, so in practice every passkey may go. Simulate the impossible
    // state (no TOTP secret) to prove the guard itself.
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_sealed = '\\x' WHERE user_id = $1")
        .bind(s.id)
        .execute(e.pool())
        .await
        .expect("blank totp");
    let body = json!({"code": "123456"});
    // Remove one directly; the other is now the last factor and the API refuses.
    kit_db::sqlx::query("DELETE FROM auth.webauthn_credentials WHERE id = $1")
        .bind(Uuid::parse_str(&id_of(&v2)).expect("uuid"))
        .execute(e.pool())
        .await
        .expect("remove");
    let (st, v, _) = e
        .call("POST", &del(&v1), Some(body), Some(&s.session))
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::CONFLICT, Some("last_second_factor"))
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            s.id
        )
        .await,
        1
    );
    assert!(e.audits("staff.passkey_delete", s.id).await.is_empty());
}

#[tokio::test]
async fn totp_reset_removes_every_passkey_and_open_ceremony() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    e.register(&s, &mut SoftPasskey::new(true), "k").await;
    let _ = e.begin_register(&s, &s.session).await;
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1",
            s.id
        )
        .await,
        1
    );
    mod_auth::reset_staff_totp(&e.auth, "boss@example.com")
        .await
        .expect("reset");
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_credentials WHERE user_id = $1",
            s.id
        )
        .await,
        0
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1",
            s.id
        )
        .await,
        0
    );
    let detail: Value = kit_db::sqlx::query_scalar(
        "SELECT detail FROM auth.admin_audit WHERE action = 'staff.totp_reset' AND target_id = $1",
    )
    .bind(s.id)
    .fetch_one(e.pool())
    .await
    .expect("audit");
    assert_eq!(detail["passkeys_removed"], 1);
}

#[tokio::test]
async fn a_sign_in_that_the_host_opened_ends_with_a_passkey() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "laptop").await;
    let mut conn = e.pool().acquire().await.expect("conn");
    let open = mod_auth::open_staff_sign_in(&e.auth, &mut conn, s.id, "telegram")
        .await
        .expect("open");
    drop(conn);
    assert!(open.webauthn_available);
    let (st, begin) = e.login_begin(&open.challenge).await;
    assert_eq!(st, StatusCode::OK, "{begin}");
    let answer = soft
        .do_authentication(origin(), request(&begin))
        .expect("soft authenticate");
    let answer = serde_json::to_value(&answer).expect("json");
    let (st, v, _) = e
        .login_finish(&open.challenge, &begin["challenge_id"], answer)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let marked = "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND method = 'telegram'";
    assert_eq!(e.count(marked, s.id).await, 1);
}

#[tokio::test]
async fn a_new_e_mail_ends_an_open_passkey_ceremony() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "laptop").await;
    let (challenge, id, answer) = e.assertion(&s, &mut soft).await;
    mod_auth::change_staff_email(&e.auth, "boss@example.com", "new@example.com")
        .await
        .expect("e-mail");
    let (st, v, _) = e.login_finish(&challenge, &id, answer).await;
    assert!(st.is_client_error(), "{st} {v}");
    let left = "SELECT count(*) FROM auth.webauthn_challenges WHERE user_id = $1";
    assert_eq!(e.count(left, s.id).await, 0);
}

#[tokio::test]
async fn without_configuration_passkeys_are_off_and_totp_login_is_unchanged() {
    let e = env_with(false).await;
    let s = e.staff("boss@example.com").await;
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/passkeys/register/begin",
            Some(json!({"code": e.code(&s).await})),
            Some(&s.session),
        )
        .await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("webauthn_unavailable")
        )
    );
    // Absent means false.
    assert!(
        e.password_step(&s)
            .await
            .get("webauthn_available")
            .is_none()
    );
    let challenge = e.password_step(&s).await["challenge"]
        .as_str()
        .expect("c")
        .to_owned();
    let (st, v) = e.login_begin(&challenge).await;
    assert_eq!(
        (st, code_of(&v)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("webauthn_unavailable")
        )
    );
    // The authenticator app still signs in.
    kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_last_step = 0 WHERE user_id = $1")
        .bind(s.id)
        .execute(e.pool())
        .await
        .expect("step");
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/auth/staff/totp",
            Some(json!({"challenge": challenge, "code": totp(&s.secret)})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

/// A copy of the key starts its sign-in, the owner signs in, then the copy answers.
#[tokio::test]
async fn a_counter_that_another_sign_in_has_passed_is_refused() {
    let e = env().await;
    let s = e.staff("a@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "key").await;
    let (challenge, id, credential) = e.assertion(&s, &mut soft).await;
    kit_db::sqlx::query(
        "UPDATE auth.webauthn_credentials
            SET sign_count = 100, passkey = jsonb_set(passkey, '{cred,counter}', '100')",
    )
    .execute(e.pool())
    .await
    .expect("counter");
    let (st, v, set) = e.login_finish(&challenge, &id, credential).await;
    assert!(st.is_client_error(), "{st} {v}");
    assert!(set.is_empty(), "{set:?}");
}

#[tokio::test]
async fn messages_exist_in_every_language() {
    use kit_http::i18n::Message;
    let codes = [
        "webauthn_unavailable",
        "webauthn_invalid",
        "webauthn_challenge_expired",
        "passkey_none",
        "passkey_exists",
        "passkey_limit",
        "last_second_factor",
    ];
    for code in codes {
        let m: &Message = mod_auth::MESSAGES
            .iter()
            .find(|m| m.code == code)
            .unwrap_or_else(|| panic!("{code} has no message"));
        assert!(
            !m.fa.is_empty() && !m.ar.is_empty() && !m.en.is_empty(),
            "{code}"
        );
    }
}

// ---- caps, duplicates and concurrency ---------------------------------------------------------------

async fn raw_passkey(e: &Env, user: Uuid, credential_id: &[u8]) {
    kit_db::sqlx::query(
        "INSERT INTO auth.webauthn_credentials
           (id, user_id, credential_id, nickname, passkey, backup_eligible, backup_state)
         VALUES ($1, $2, $3, 'raw', '{}', false, false)",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .bind(credential_id)
    .execute(e.pool())
    .await
    .expect("passkey");
}

#[tokio::test]
async fn an_account_has_at_most_ten_passkeys_and_each_authenticator_once() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    let path = "/api/v1/me/passkeys/register/finish";
    let answer = |begin: &Value, soft: &mut SoftPasskey| {
        let cred = soft
            .do_registration(origin(), creation(begin))
            .expect("soft register");
        let raw: &[u8] = cred.raw_id.as_ref();
        let id = raw.to_vec();
        (
            id,
            json!({"challenge_id": begin["challenge_id"], "nickname": "k",
                   "credential": serde_json::to_value(&cred).expect("json")}),
        )
    };

    let (_, begin, _) = e.begin_register(&s, &s.session).await;
    let (id, body) = answer(&begin, &mut soft);
    raw_passkey(&e, s.id, &id).await;
    let (st, v, _) = e.call("POST", path, Some(body), Some(&s.session)).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::CONFLICT, Some("passkey_exists"))
    );

    for n in 0..8u8 {
        raw_passkey(&e, s.id, &[n]).await;
    }
    // Nine: a ceremony starts, but the tenth passkey gets there first.
    let (st, begin, _) = e.begin_register(&s, &s.session).await;
    assert_eq!(st, StatusCode::OK, "{begin}");
    let (_, body) = answer(&begin, &mut soft);
    raw_passkey(&e, s.id, &[200]).await;
    let (st, v, _) = e.call("POST", path, Some(body), Some(&s.session)).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::CONFLICT, Some("passkey_limit"))
    );
    let (st, v, _) = e.begin_register(&s, &s.session).await;
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::CONFLICT, Some("passkey_limit"))
    );
}

#[tokio::test]
async fn a_block_and_a_registration_at_once_do_not_deadlock() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    let (_, begin, _) = e.begin_register(&s, &s.session).await;
    let cred = soft
        .do_registration(origin(), creation(&begin))
        .expect("soft register");
    let body = json!({"challenge_id": begin["challenge_id"], "nickname": "k",
                      "credential": serde_json::to_value(&cred).expect("json")});
    // What a block does: the user row, then the sessions, then the open ceremonies.
    let mut block = e.pool().begin().await.expect("tx");
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(s.id)
        .execute(&mut *block)
        .await
        .expect("block");
    let ((st, v, _), ()) = tokio::join!(
        e.call(
            "POST",
            "/api/v1/me/passkeys/register/finish",
            Some(body),
            Some(&s.session),
        ),
        async {
            e.db.wait_for_locks(1).await;
            kit_db::sqlx::query("DELETE FROM auth.webauthn_challenges WHERE user_id = $1")
                .bind(s.id)
                .execute(&mut *block)
                .await
                .expect("no deadlock");
            block.commit().await.expect("release");
        }
    );
    assert_eq!(
        (st, code_of(&v)),
        (StatusCode::UNAUTHORIZED, Some("not_authenticated"))
    );
}

#[tokio::test]
async fn two_sign_ins_of_one_account_keep_their_own_ceremonies() {
    let e = env().await;
    let s = e.staff("boss@example.com").await;
    let mut soft = SoftPasskey::new(true);
    e.register(&s, &mut soft, "k").await;
    let (challenge, id, cred) = e.assertion(&s, &mut soft).await;
    // Somebody who knows the password starts another sign-in: the first one goes on.
    e.assertion(&s, &mut soft).await;
    let (st, v, _) = e.login_finish(&challenge, &id, cred).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn step_up_codes_are_limited_per_account() {
    let e = &env().await;
    let a = e.staff("a@example.com").await;
    let b = e.staff("b@example.com").await;
    let (st, v, _) = e.begin_register(&a, &a.session).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    for (key, full) in [("staff-stepup", 10), ("staff-stepup-day", 30)] {
        let set = async |count: i32| {
            let n = kit_db::sqlx::query("UPDATE auth.rate_limits SET count = $2 WHERE key = $1")
                .bind(format!("{key}:{}", a.id))
                .bind(count)
                .execute(e.db.db().pool())
                .await
                .expect("fill");
            assert_eq!(n.rows_affected(), 1);
        };
        set(full).await;
        let (st, v, _) = e.begin_register(&a, &a.session).await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{key}: {v}");
        set(0).await;
    }
    assert_eq!(e.begin_register(&b, &b.session).await.0, StatusCode::OK);
}

/// The counter of the whole network goes up with every client of it.
async fn network_count(pool: &kit_db::sqlx::PgPool, name: &str) -> Option<i64> {
    kit_db::sqlx::query_scalar(
        "SELECT sum(count)::bigint FROM auth.rate_limits WHERE starts_with(key, $1 || '-net:')",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("counters")
}

#[tokio::test]
async fn every_step_of_a_sign_in_counts_for_the_ipv6_network_too() {
    let e = env().await;
    let steps = [
        (
            "otp-verify",
            "/api/v1/auth/otp/verify",
            json!({"email": "a@example.com", "code": "123456"}),
        ),
        (
            "staff-totp",
            "/api/v1/auth/staff/totp",
            json!({"challenge": "x", "code": "123456"}),
        ),
        (
            "staff-wa-begin",
            "/api/v1/auth/staff/webauthn/begin",
            json!({"challenge": "x"}),
        ),
        (
            "staff-wa",
            "/api/v1/auth/staff/webauthn/finish",
            json!({"challenge": "x", "challenge_id": "y", "credential": {}}),
        ),
    ];
    for (name, path, body) in steps {
        for client in ["2001:db8:1:1::1", "2001:db8:1:2::1"] {
            let request = Request::post(path)
                .header("x-real-ip", client)
                .header(header::COOKIE, format!("csrftoken={CSRF}"))
                .header("x-csrftoken", CSRF)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("request");
            let answer = e.app.clone().oneshot(request).await.expect("response");
            assert!(answer.status().is_client_error(), "{name}");
        }
        assert_eq!(network_count(e.pool(), name).await, Some(2), "{name}");
    }
}
