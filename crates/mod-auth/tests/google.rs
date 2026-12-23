//! Google sign-in against a local fake IdP: our own RSA keys, a JWKS
//! and token endpoint served through the injectable `GoogleHttp` seam, no network.

#[path = "support/source_roles.rs"]
mod source_roles;

#[path = "support/google_keys.rs"]
mod google_keys;

use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
    middleware,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use http_body_util::BodyExt;
use kit_api::Api;
use kit_db::{Uuid, testing::TestDb};
use mod_auth::{
    AppMeta, Auth, AuthConfig, Branding, GoogleConfig, GoogleHttp, HttpReply, Identifier,
    MemorySender, OtpPolicy,
};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CLIENT_ID: &str = "client-123.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "test-client-secret-value";
const REDIRECT: &str = "https://shop.example/api/v1/auth/google/callback";
const KID1: &str = "kid-one";
const KID2: &str = "kid-two";

// ------------------------------------------------------------------------------------------
// Fake IdP
// ------------------------------------------------------------------------------------------

#[derive(Default)]
struct IdpState {
    /// (kid, modulus base64url) served by the JWKS.
    keys: Vec<(String, String)>,
    /// code -> (id_token, PKCE code_challenge it must be redeemed with)
    codes: HashMap<String, (String, String)>,
    token_down: bool,
    jwks_down: bool,
}

#[derive(Default)]
struct FakeIdp {
    state: Mutex<IdpState>,
    jwks_calls: AtomicUsize,
    token_calls: AtomicUsize,
}

impl FakeIdp {
    fn serve_key(&self, kid: &str, n: &str) {
        self.state
            .lock()
            .expect("lock")
            .keys
            .push((kid.into(), n.into()));
    }

    fn register(&self, code: &str, id_token: &str, challenge: &str) {
        self.state
            .lock()
            .expect("lock")
            .codes
            .insert(code.into(), (id_token.into(), challenge.into()));
    }
}

fn reply(status: u16, body: Value, max_age: Option<u64>) -> Result<HttpReply, String> {
    Ok(HttpReply {
        status,
        body: serde_json::to_vec(&body).expect("json"),
        max_age,
    })
}

#[async_trait]
impl GoogleHttp for FakeIdp {
    async fn get(&self, url: &str) -> Result<HttpReply, String> {
        assert_eq!(url, mod_auth::GoogleConfig::new("", "", "").jwks_uri);
        self.jwks_calls.fetch_add(1, SeqCst);
        // Long enough for a second sign-in to arrive during the fetch.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let st = self.state.lock().expect("lock");
        if st.jwks_down {
            return Err("unreachable".into());
        }
        let keys: Vec<Value> = st
            .keys
            .iter()
            .map(|(kid, n)| json!({"kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid, "n": n, "e": "AQAB"}))
            .collect();
        reply(200, json!({"keys": keys}), Some(3600))
    }

    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String> {
        assert_eq!(url, mod_auth::GoogleConfig::new("", "", "").token_endpoint);
        self.token_calls.fetch_add(1, SeqCst);
        let f: HashMap<&str, &str> = form.iter().copied().collect();
        let mut st = self.state.lock().expect("lock");
        if st.token_down {
            return Err("unreachable".into());
        }
        let bad = || reply(400, json!({"error": "invalid_grant"}), None);
        if f.get("grant_type") != Some(&"authorization_code")
            || f.get("client_id") != Some(&CLIENT_ID)
            || f.get("client_secret") != Some(&CLIENT_SECRET)
            || f.get("redirect_uri") != Some(&REDIRECT)
        {
            return bad();
        }
        // A code works once and only with the verifier that matches the challenge (PKCE).
        let Some((id_token, challenge)) = f.get("code").and_then(|c| st.codes.remove(*c)) else {
            return bad();
        };
        let verifier = f.get("code_verifier").copied().unwrap_or_default();
        if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != challenge {
            return bad();
        }
        reply(
            200,
            json!({"id_token": id_token, "access_token": "ignored", "token_type": "Bearer"}),
            None,
        )
    }
}

fn sign(key_b64: &str, kid: &str, alg: &str, claims: &Value) -> String {
    let b = |v: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).expect("json"));
    let signing = format!(
        "{}.{}",
        b(&json!({"alg": alg, "kid": kid, "typ": "JWT"})),
        b(claims)
    );
    let pair = RsaKeyPair::from_pkcs8(&STANDARD.decode(key_b64).expect("b64")).expect("key");
    let mut sig = vec![0u8; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signing.as_bytes(),
        &mut sig,
    )
    .expect("sign");
    format!("{signing}.{}", URL_SAFE_NO_PAD.encode(sig))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn claims(nonce: &str, sub: &str, email: &str) -> Value {
    json!({
        "iss": "https://accounts.google.com",
        "aud": CLIENT_ID,
        "azp": CLIENT_ID,
        "sub": sub,
        "email": email,
        "email_verified": true,
        "hd": "example.com",
        "name": "Ana Test",
        "nonce": nonce,
        "iat": now(),
        "exp": now() + 3600,
    })
}

// ------------------------------------------------------------------------------------------
// Environment
// ------------------------------------------------------------------------------------------

struct Env {
    db: TestDb,
    auth: Auth,
    app: Router,
    idp: Arc<FakeIdp>,
    sender: Arc<MemorySender>,
}

/// A KYC port that gives everybody the same level.
struct KycLevel(u8);

#[async_trait]
impl ports::kyc::KycPort for KycLevel {
    async fn level(&self, _: &mut ports::PgConnection, _: Uuid) -> Result<u8, ports::PortError> {
        Ok(self.0)
    }
}

#[derive(Clone)]
struct Opts {
    channels: Vec<&'static str>,
    google: bool,
    telegram: bool,
    support_only: bool,
    kyc_level: Option<u8>,
    refetch_secs: Option<u64>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            channels: vec!["email", "sms"],
            google: true,
            telegram: false,
            support_only: false,
            kyc_level: None,
            refetch_secs: None,
        }
    }
}

async fn env_with(o: Opts) -> Env {
    let db = source_roles::test_db().await;
    let sender = Arc::new(MemorySender::default());
    let cfg = AuthConfig {
        server_key: [7u8; 32],
        production: false,
        secure_cookies: true,
        session_days: 30,
        otp: OtpPolicy::default(),
        otp_channels: o.channels.iter().map(|c| (*c).to_owned()).collect(),
        app: AppMeta {
            name: "Test".into(),
            version: "0".into(),
        },
        branding: Branding {
            name: "Test Brand".into(),
            logo: None,
        },
        locales: vec!["fa".into(), "en".into()],
        features: BTreeMap::new(),
        known_permissions: vec!["admin.access".into()],
        client_ip_header: "x-real-ip".into(),
        telegram: o.telegram.then(|| mod_auth::TelegramConfig {
            bot_username: "test_bot".into(),
            webhook_secret: "hook-secret-0123456789".into(),
        }),
    };
    kit_jobs::migrate(db.db().pool()).await.expect("kit_jobs");
    let idp = Arc::new(FakeIdp::default());
    idp.serve_key(KID1, google_keys::KEY1_N_B64URL);
    let mut auth = Auth::new(db.db().clone(), cfg, sender.clone()).expect("auth");
    if let Some(level) = o.kyc_level {
        auth = auth.with_kyc(Arc::new(KycLevel(level)));
    }
    if o.support_only {
        auth = auth.without_telegram_sign_in();
    }
    if o.google {
        let mut g = GoogleConfig::new(CLIENT_ID, CLIENT_SECRET, REDIRECT);
        if let Some(s) = o.refetch_secs {
            g.jwks_min_refetch_secs = s;
        }
        auth = auth.with_google(g, idp.clone()).expect("google");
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
        db,
        auth,
        app,
        idp,
        sender,
    }
}

async fn env() -> Env {
    env_with(Opts::default()).await
}

#[derive(Default)]
struct Client {
    cookies: BTreeMap<String, String>,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Answer {
    fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .expect("Location header")
            .to_str()
            .expect("ascii")
            .to_owned()
    }

    fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().expect("ascii").to_owned())
            .collect()
    }
}

impl Client {
    async fn call(
        &mut self,
        app: &Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Answer {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("x-real-ip", "10.0.0.1");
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
        let (parts, body) = resp.into_parts();
        let bytes = body.collect().await.expect("body").to_bytes();
        Answer {
            status: parts.status,
            headers: parts.headers,
            body: if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            },
        }
    }

    async fn get(&mut self, e: &Env, path: &str) -> Answer {
        self.call(&e.app, "GET", path, None).await
    }

    /// A client that already holds a CSRF cookie (for unsafe methods).
    async fn with_csrf(e: &Env) -> Self {
        let mut c = Client::default();
        c.get(e, "/api/v1/public/config").await;
        c
    }
}

/// What `start` told Google, as the browser would see it.
struct Flow {
    state: String,
    nonce: String,
    challenge: String,
    url: kit_egress::Url,
}

async fn start(e: &Env, c: &mut Client, path: &str) -> (Flow, Answer) {
    let a = c.get(e, path).await;
    assert_eq!(a.status, StatusCode::FOUND, "{:?}", a.body);
    let url = kit_egress::Url::parse(&a.location()).expect("google url");
    let q: HashMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let f = Flow {
        state: q["state"].clone(),
        nonce: q["nonce"].clone(),
        challenge: q["code_challenge"].clone(),
        url,
    };
    (f, a)
}

fn code_for(flow: &Flow, id_token: &str, e: &Env) -> String {
    let code = format!("code-{}", &flow.state[..12]);
    e.idp.register(&code, id_token, &flow.challenge);
    code
}

/// Starts, lets the fake IdP issue `claims_of(nonce)` signed by key 1, and calls the callback.
async fn login_with(e: &Env, c: &mut Client, claims_of: impl Fn(&str) -> Value) -> (Flow, Answer) {
    let (flow, _) = start(e, c, "/api/v1/auth/google/start").await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims_of(&flow.nonce),
    );
    let code = code_for(&flow, &token, e);
    let a = c
        .get(
            e,
            &format!(
                "/api/v1/auth/google/callback?code={code}&state={}",
                flow.state
            ),
        )
        .await;
    (flow, a)
}

async fn login(e: &Env, c: &mut Client, sub: &str, email: &str) -> Answer {
    login_with(e, c, |nonce| claims(nonce, sub, email)).await.1
}

fn assert_signed_in(a: &Answer) {
    assert_eq!(a.status, StatusCode::FOUND);
    assert!(
        a.location().starts_with("/panel/login/done"),
        "{}",
        a.location()
    );
    assert!(
        a.set_cookies().iter().any(|c| c.starts_with("sessionid=")),
        "session cookie"
    );
}

fn assert_refused(a: &Answer, code: &str) {
    assert_eq!(a.status, StatusCode::FOUND);
    assert_eq!(a.location(), format!("/panel/login?error={code}"));
    assert!(
        !a.set_cookies().iter().any(|c| c.starts_with("sessionid=")),
        "no session on a refusal"
    );
}

async fn count(e: &Env, sql: &'static str) -> i64 {
    kit_db::sqlx::query_scalar(sql)
        .fetch_one(e.db.db().pool())
        .await
        .expect("count")
}

async fn user_for(e: &Env, kind: &str, value: &str) -> Option<Uuid> {
    kit_db::sqlx::query_scalar("SELECT user_id FROM auth.identities WHERE kind = $1 AND value = $2")
        .bind(kind)
        .bind(value)
        .fetch_optional(e.db.db().pool())
        .await
        .expect("identity")
}

/// A customer with an e-mail identity (what an OTP sign-up leaves behind) and a session.
async fn customer(e: &Env, email: &str, status: &str) -> Uuid {
    let id = kit_db::new_id();
    let pool = e.db.db().pool();
    kit_db::sqlx::query("INSERT INTO auth.users (id, status) VALUES ($1, $2)")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("user");
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'email', $3, now())",
    )
    .bind(kit_db::new_id())
    .bind(id)
    .bind(email)
    .execute(pool)
    .await
    .expect("identity");
    kit_db::sqlx::query(
        "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = 'customer'",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("role");
    id
}

/// Opens a session row directly and puts its cookie in `c`.
async fn open_session(e: &Env, c: &mut Client, user: Uuid, kind: &str) {
    let token = format!("test-session-token-{}", kit_db::new_id().simple());
    kit_db::sqlx::query(
        "INSERT INTO auth.sessions (id, token_hash, user_id, kind, expires_at)
         VALUES ($1, $2, $3, $4, now() + interval '1 day')",
    )
    .bind(kit_db::new_id())
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(user)
    .bind(kind)
    .execute(e.db.db().pool())
    .await
    .expect("session");
    c.cookies.insert("sessionid".into(), token);
    c.cookies.insert("csrftoken".into(), "csrf-test".into());
}

// ------------------------------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn off_unless_configured_and_the_methods_say_so() {
    let e = env_with(Opts {
        google: false,
        ..Opts::default()
    })
    .await;
    let mut c = Client::default();
    let cfg = c.get(&e, "/api/v1/public/config").await;
    assert_eq!(cfg.body["auth"]["google"], false);
    // Start is a browser navigation: it redirects to the login page with the code.
    let a = c.get(&e, "/api/v1/auth/google/start").await;
    assert!(a.status.is_redirection(), "{}", a.status);
    assert!(
        a.location().ends_with("error=google_unavailable"),
        "{}",
        a.location()
    );
    let a = c
        .get(&e, "/api/v1/auth/google/callback?code=x&state=y")
        .await;
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(a.body["error"]["code"], "google_unavailable");
    // A signed-in customer: link and unlink answer the same, the status says it is off.
    let user = customer(&e, "ana@example.com", "active").await;
    let mut s = Client::default();
    open_session(&e, &mut s, user, "customer").await;
    let a = s.get(&e, "/api/v1/auth/google/link").await;
    assert!(a.status.is_redirection(), "{}", a.status);
    assert!(
        a.location().contains("google_error=google_unavailable"),
        "{}",
        a.location()
    );
    let a = s.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE);
    let a = s.get(&e, "/api/v1/me/google").await;
    assert_eq!(
        a.body,
        json!({"enabled": false, "linked": false, "can_unlink": false})
    );

    let on = env().await;
    let cfg = Client::default().get(&on, "/api/v1/public/config").await;
    assert_eq!(cfg.body["auth"]["google"], true);
}

#[tokio::test]
async fn new_customer_signs_in_once_and_the_session_is_issued_like_the_other_methods() {
    let e = env().await;
    let mut c = Client::default();
    let (flow, started) = start(&e, &mut c, "/api/v1/auth/google/start?next=/panel/orders").await;

    // The redirect to Google: code flow, PKCE S256, state and nonce, the registered redirect.
    let q: HashMap<_, _> = flow.url.query_pairs().into_owned().collect();
    assert_eq!(flow.url.host_str(), Some("accounts.google.com"));
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], CLIENT_ID);
    assert_eq!(q["redirect_uri"], REDIRECT);
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["scope"].contains("openid") && q["scope"].contains("email"));
    assert!(flow.state.len() >= 40 && flow.nonce.len() >= 40 && flow.challenge.len() == 43);
    assert!(!flow.url.as_str().contains(CLIENT_SECRET));
    // The pre-auth cookie: HttpOnly, Secure, SameSite=Lax, short lived.
    let cookie = started
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("g_login="))
        .expect("g_login cookie");
    for attr in ["HttpOnly", "Secure", "SameSite=Lax", "Max-Age=600"] {
        assert!(cookie.contains(attr), "{attr} in {cookie}");
    }
    assert_eq!(
        started
            .headers
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().expect("ascii")),
        Some("no-store")
    );

    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "sub-ana", "Ana@Example.com"),
    );
    let code = code_for(&flow, &token, &e);
    let a = c
        .get(
            &e,
            &format!(
                "/api/v1/auth/google/callback?code={code}&state={}",
                flow.state
            ),
        )
        .await;
    assert_signed_in(&a);
    assert_eq!(a.location(), "/panel/login/done?next=%2Fpanel%2Forders");
    // Nothing secret in the URL; the binding cookie is gone, the session cookies are set.
    for secret in [&token, &code, &flow.state, &flow.nonce] {
        assert!(!a.location().contains(secret.as_str()));
    }
    let cookies = a.set_cookies();
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("sessionid=") && c.contains("HttpOnly"))
    );
    assert!(cookies.iter().any(|c| c.starts_with("csrftoken=")));
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("g_login=;") && c.contains("Max-Age=0"))
    );
    assert!(!c.cookies.contains_key("g_login"));

    let me = c.get(&e, "/api/v1/me").await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.body["user"]["email"], "ana@example.com");
    assert_eq!(me.body["user"]["name"], "Ana Test");
    assert_eq!(me.body["roles"], json!(["customer"]));
    assert_eq!(me.body["session_kind"], "customer");

    let user = user_for(&e, "google", "sub-ana")
        .await
        .expect("google identity");
    assert_eq!(user_for(&e, "email", "ana@example.com").await, Some(user));

    // Exactly one registration event, ids only.
    let rows: Vec<(Value,)> = kit_db::sqlx::query_as(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = 'auth.customer_registered'",
    )
    .fetch_all(e.db.db().pool())
    .await
    .expect("jobs");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, json!({"user_id": user}));

    // Signing in again (same sub) reaches the same account and emits nothing new.
    let mut again = Client::default();
    let a = login(&e, &mut again, "sub-ana", "ana@example.com").await;
    assert_signed_in(&a);
    assert_eq!(a.location(), "/panel/login/done", "no next, no parameter");
    let me2 = again.get(&e, "/api/v1/me").await;
    assert_eq!(me2.body["user"]["id"], me.body["user"]["id"]);
    assert_eq!(
        count(
            &e,
            "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'auth.customer_registered'"
        )
        .await,
        1
    );

    // The same address with an e-mail code lands in the same account, not a second one.
    let mut otp = Client::with_csrf(&e).await;
    let r = otp
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"email": "ana@example.com"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let code = e
        .sender
        .last_code(&Identifier::Email("ana@example.com".into()))
        .expect("code");
    let v = otp
        .call(
            &e.app,
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"email": "ana@example.com", "code": code})),
        )
        .await;
    assert_eq!(v.body["user"]["id"], me.body["user"]["id"]);
}

#[tokio::test]
async fn unsafe_next_values_are_dropped() {
    let e = env().await;
    for (i, next) in [
        "//evil.example",
        "https://evil.example/x",
        "/\\evil.example",
        "panel",
        "/.//evil.example",
        "/a/..//evil.example",
        "/%2E//evil.example",
    ]
    .into_iter()
    .enumerate()
    {
        let mut c = Client::default();
        let enc = kit_egress::Url::parse_with_params("http://x/", [("next", next)]).expect("url");
        let (flow, _) = start(
            &e,
            &mut c,
            &format!("/api/v1/auth/google/start?{}", enc.query().expect("q")),
        )
        .await;
        let token = sign(
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            &claims(
                &flow.nonce,
                &format!("sub-next-{i}"),
                &format!("n{i}@example.com"),
            ),
        );
        let code = code_for(&flow, &token, &e);
        let a = c
            .get(
                &e,
                &format!(
                    "/api/v1/auth/google/callback?code={code}&state={}",
                    flow.state
                ),
            )
            .await;
        assert_signed_in(&a);
        assert_eq!(a.location(), "/panel/login/done", "{next}");
    }
}

#[tokio::test]
async fn state_is_single_use_and_bound_to_the_starting_browser() {
    let e = env().await;
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "sub-1", "one@example.com"),
    );
    let code = code_for(&flow, &token, &e);
    let url = format!(
        "/api/v1/auth/google/callback?code={code}&state={}",
        flow.state
    );
    let cookie = c.cookies["g_login"].clone();

    // Login CSRF: the attacker's state and code in another browser (no or a wrong cookie).
    let mut victim = Client::default();
    assert_refused(&victim.get(&e, &url).await, "google_state_invalid");
    victim
        .cookies
        .insert("g_login".into(), "not-the-cookie".into());
    assert_refused(&victim.get(&e, &url).await, "google_state_invalid");
    assert_eq!(e.idp.token_calls.load(SeqCst), 0, "Google was never asked");

    // A made-up state.
    assert_refused(
        &c.get(&e, "/api/v1/auth/google/callback?code=abc&state=forged")
            .await,
        "google_state_invalid",
    );
    // No state at all.
    c.cookies.insert("g_login".into(), cookie.clone());
    assert_refused(
        &c.get(&e, "/api/v1/auth/google/callback?code=abc").await,
        "google_state_invalid",
    );

    // The legitimate browser still completes (the failed tries did not burn the state).
    c.cookies.insert("g_login".into(), cookie.clone());
    assert_signed_in(&c.get(&e, &url).await);
    assert_eq!(e.idp.token_calls.load(SeqCst), 1);

    // Replay with the cookie restored: refused before any call to Google.
    let mut replay = Client::default();
    replay.cookies.insert("g_login".into(), cookie);
    assert_refused(&replay.get(&e, &url).await, "google_state_invalid");
    assert_eq!(e.idp.token_calls.load(SeqCst), 1, "no second exchange");
    assert_eq!(count(&e, "SELECT count(*) FROM auth.sessions").await, 1);
}

#[tokio::test]
async fn expired_state_and_denied_consent() {
    let e = env().await;
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    kit_db::sqlx::query("UPDATE auth.google_logins SET expires_at = now() - interval '1 second'")
        .execute(e.db.db().pool())
        .await
        .expect("expire");
    let a = c
        .get(
            &e,
            &format!("/api/v1/auth/google/callback?code=x&state={}", flow.state),
        )
        .await;
    assert_refused(&a, "google_state_invalid");

    // The user pressed «cancel» at Google; the state is spent either way.
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    let url = format!(
        "/api/v1/auth/google/callback?error=access_denied&state={}",
        flow.state
    );
    let cookie = c.cookies["g_login"].clone();
    assert_refused(&c.get(&e, &url).await, "google_denied");
    c.cookies.insert("g_login".into(), cookie);
    assert_refused(&c.get(&e, &url).await, "google_state_invalid");
    assert_eq!(e.idp.token_calls.load(SeqCst), 0);
}

#[tokio::test]
async fn bad_tokens_never_sign_anyone_in() {
    let e = env().await;
    e.idp.serve_key(KID2, google_keys::KEY2_N_B64URL);
    type Mutate = fn(&mut Value);
    // (name, key used to sign, kid, alg, claim edit, expected error code)
    let cases: Vec<(&str, &str, &str, &str, Mutate, &str)> = vec![
        (
            "signed with someone else's key",
            google_keys::KEY2_PKCS8_B64,
            KID1,
            "RS256",
            |_| {},
            "google_failed",
        ),
        (
            "unknown kid",
            google_keys::KEY1_PKCS8_B64,
            "kid-none",
            "RS256",
            |_| {},
            "google_failed",
        ),
        (
            "alg none",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "none",
            |_| {},
            "google_failed",
        ),
        (
            "alg HS256",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "HS256",
            |_| {},
            "google_failed",
        ),
        (
            "wrong aud",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["aud"] = json!("other-client"),
            "google_failed",
        ),
        (
            "aud list without us",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["aud"] = json!(["a", "b"]),
            "google_failed",
        ),
        (
            "aud list, azp missing",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| {
                c["aud"] = json!([CLIENT_ID, "other"]);
                c.as_object_mut().expect("obj").remove("azp");
            },
            "google_failed",
        ),
        (
            "wrong azp",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["azp"] = json!("other-client"),
            "google_failed",
        ),
        (
            "wrong iss",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["iss"] = json!("https://evil.example"),
            "google_failed",
        ),
        (
            "look-alike iss",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["iss"] = json!("https://accounts.google.com.evil.example"),
            "google_failed",
        ),
        (
            "expired",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["exp"] = json!(now() - 3600),
            "google_failed",
        ),
        (
            "expired beyond skew",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["exp"] = json!(now() - 120),
            "google_failed",
        ),
        (
            "issued in the future",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["iat"] = json!(now() + 3600),
            "google_failed",
        ),
        (
            "wrong nonce",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["nonce"] = json!("another-nonce"),
            "google_failed",
        ),
        (
            "no nonce",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| {
                c.as_object_mut().expect("obj").remove("nonce");
            },
            "google_failed",
        ),
        (
            "e-mail not verified",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| c["email_verified"] = json!(false),
            "google_email_unverified",
        ),
        (
            "e-mail verification missing",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| {
                c.as_object_mut().expect("obj").remove("email_verified");
            },
            "google_email_unverified",
        ),
        (
            "no sub",
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            |c| {
                c.as_object_mut().expect("obj").remove("sub");
            },
            "google_failed",
        ),
    ];
    for (name, key, kid, alg, edit, want) in cases {
        let mut c = Client::default();
        let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
        let mut cl = claims(&flow.nonce, "sub-bad", "bad@example.com");
        edit(&mut cl);
        let code = code_for(&flow, &sign(key, kid, alg, &cl), &e);
        let a = c
            .get(
                &e,
                &format!(
                    "/api/v1/auth/google/callback?code={code}&state={}",
                    flow.state
                ),
            )
            .await;
        assert_eq!(a.status, StatusCode::FOUND, "{name}");
        assert_eq!(a.location(), format!("/panel/login?error={want}"), "{name}");
        assert!(
            !a.set_cookies().iter().any(|c| c.starts_with("sessionid=")),
            "{name}"
        );
    }
    assert_eq!(count(&e, "SELECT count(*) FROM auth.identities").await, 0);
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 0);

    // A token that is not a JWT at all, and a tampered payload.
    for token in ["not-a-jwt", "a.b.c", ""] {
        let mut c = Client::default();
        let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
        let code = code_for(&flow, token, &e);
        let a = c
            .get(
                &e,
                &format!(
                    "/api/v1/auth/google/callback?code={code}&state={}",
                    flow.state
                ),
            )
            .await;
        assert_refused(&a, "google_failed");
    }
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    let good = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "sub-x", "x@example.com"),
    );
    let mut parts: Vec<String> = good.split('.').map(str::to_owned).collect();
    parts[1] = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&claims(&flow.nonce, "sub-admin", "x@example.com")).expect("json"),
    );
    let code = code_for(&flow, &parts.join("."), &e);
    let a = c
        .get(
            &e,
            &format!(
                "/api/v1/auth/google/callback?code={code}&state={}",
                flow.state
            ),
        )
        .await;
    assert_refused(&a, "google_failed");
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 0);
}

#[tokio::test]
async fn token_endpoint_failures_and_wrong_pkce_are_refused() {
    let e = env().await;
    // Google refuses the code (or the verifier does not match).
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    let a = c
        .get(
            &e,
            &format!(
                "/api/v1/auth/google/callback?code=unregistered&state={}",
                flow.state
            ),
        )
        .await;
    assert_refused(&a, "google_failed");

    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "s", "p@example.com"),
    );
    // Registered against another challenge: the verifier we send cannot match it.
    e.idp.register("code-pkce", &token, "some-other-challenge");
    let a = c
        .get(
            &e,
            &format!(
                "/api/v1/auth/google/callback?code=code-pkce&state={}",
                flow.state
            ),
        )
        .await;
    assert_refused(&a, "google_failed");

    // Google unreachable.
    e.idp.state.lock().expect("lock").token_down = true;
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    let a = c
        .get(
            &e,
            &format!("/api/v1/auth/google/callback?code=x&state={}", flow.state),
        )
        .await;
    assert_refused(&a, "google_failed");
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 0);
}

/// A sign-in as `sub` whose token is signed with `key` and names `kid`.
async fn with_kid(e: &Env, kid: &str, key: &str, sub: &str) -> Answer {
    let mut c = Client::default();
    let (flow, _) = start(e, &mut c, "/api/v1/auth/google/start").await;
    let token = sign(
        key,
        kid,
        "RS256",
        &claims(&flow.nonce, sub, &format!("{sub}@example.com")),
    );
    let code = code_for(&flow, &token, e);
    c.get(
        e,
        &format!(
            "/api/v1/auth/google/callback?code={code}&state={}",
            flow.state
        ),
    )
    .await
}

#[tokio::test]
async fn jwks_is_cached_and_an_unknown_kid_does_not_refetch_within_the_interval() {
    let e = env_with(Opts {
        refetch_secs: Some(3600),
        ..Opts::default()
    })
    .await;
    for sub in ["sub-a", "sub-b"] {
        let mut c = Client::default();
        assert_signed_in(&login(&e, &mut c, sub, &format!("{sub}@example.com")).await);
    }
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 1, "the cache was used");
    // Google rotates, but an unknown kid right after a fetch does not hit Google again, however
    // many tokens name one.
    e.idp.serve_key(KID2, google_keys::KEY2_N_B64URL);
    for (kid, sub) in [(KID2, "sub-c"), ("kid-never-published", "sub-d")] {
        let a = with_kid(&e, kid, google_keys::KEY2_PKCS8_B64, sub).await;
        assert_refused(&a, "google_failed");
    }
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 1, "refetch is throttled");
}

#[tokio::test]
async fn sign_ins_during_the_first_key_fetch_wait_for_it() {
    let e = env().await;
    let (mut a, mut b, mut c) = (Client::default(), Client::default(), Client::default());
    let (x, y, z) = tokio::join!(
        login(&e, &mut a, "sub-a", "a@example.com"),
        login(&e, &mut b, "sub-b", "b@example.com"),
        login(&e, &mut c, "sub-c", "c@example.com"),
    );
    for answer in [x, y, z] {
        assert_signed_in(&answer);
    }
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 1);
}

#[tokio::test]
async fn a_rotated_key_is_fetched_once_after_the_interval() {
    let e = env_with(Opts {
        refetch_secs: Some(1),
        ..Opts::default()
    })
    .await;
    let mut c = Client::default();
    assert_signed_in(&login(&e, &mut c, "sub-a", "a@example.com").await);
    e.idp.serve_key(KID2, google_keys::KEY2_N_B64URL);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // The new kid triggers one refetch; after it both keys are cached.
    assert_signed_in(&with_kid(&e, KID2, google_keys::KEY2_PKCS8_B64, "sub-b").await);
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 2);
    assert_signed_in(&with_kid(&e, KID1, google_keys::KEY1_PKCS8_B64, "sub-c").await);
    assert_signed_in(&with_kid(&e, KID2, google_keys::KEY2_PKCS8_B64, "sub-d").await);
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 2);
}

#[tokio::test]
async fn jwks_outage_fails_closed_without_a_cache() {
    let e = env().await;
    e.idp.state.lock().expect("lock").jwks_down = true;
    let mut c = Client::default();
    assert_refused(
        &login(&e, &mut c, "sub-a", "a@example.com").await,
        "google_failed",
    );
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 0);
}

#[tokio::test]
async fn a_failed_key_fetch_is_retried_soon_but_not_at_once() {
    // The default interval: a minute.
    let e = env().await;
    e.idp.state.lock().expect("lock").jwks_down = true;
    let mut c = Client::default();
    let first = login(&e, &mut c, "sub-a", "a@example.com").await;
    assert_refused(&first, "google_failed");
    e.idp.state.lock().expect("lock").jwks_down = false;
    let second = login(&e, &mut c, "sub-a", "a@example.com").await;
    assert_refused(&second, "google_failed");
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 1, "no call per sign-in");
    tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
    assert_signed_in(&login(&e, &mut c, "sub-a", "a@example.com").await);
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 2);
}

#[tokio::test]
async fn a_browser_that_leaves_during_the_key_fetch_does_not_stop_the_others() {
    // The default interval: a minute.
    let e = env().await;
    let mut gone = Client::default();
    tokio::select! {
        _ = login(&e, &mut gone, "sub-a", "a@example.com") => panic!("the fetch was too fast"),
        () = async {
            while e.idp.jwks_calls.load(SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        } => {}
    }
    tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
    let mut c = Client::default();
    assert_signed_in(&login(&e, &mut c, "sub-b", "b@example.com").await);
    assert_eq!(e.idp.jwks_calls.load(SeqCst), 2);
}

#[tokio::test]
async fn a_sign_in_whose_session_cannot_be_stored_creates_no_account() {
    let e = env().await;
    kit_db::sqlx::query("ALTER TABLE auth.sessions ADD CONSTRAINT refuse CHECK (false) NOT VALID")
        .execute(e.db.db().pool())
        .await
        .expect("refuse");
    let a = login(&e, &mut Client::default(), "sub-a", "a@example.com").await;
    assert_refused(&a, "google_failed");
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 0);
}

/// Google may have checked such an address years ago; its owner of today gets an own account.
#[tokio::test]
async fn an_address_google_does_not_host_is_not_added_to_the_account() {
    let e = env().await;
    for (email, added) in [
        ("old@company.example", false),
        ("ana@gmail.com", true),
        ("ana@gmail.com.example", false),
    ] {
        let (_, a) = login_with(&e, &mut Client::default(), |nonce| {
            let mut c = claims(nonce, email, email);
            c.as_object_mut().expect("obj").remove("hd");
            c
        })
        .await;
        assert_signed_in(&a);
        let google = user_for(&e, "google", email).await;
        assert!(google.is_some());
        let expected = if added { google } else { None };
        assert_eq!(user_for(&e, "email", email).await, expected, "{email}");
    }
}

#[tokio::test]
async fn an_existing_email_is_never_linked_silently() {
    let e = env().await;
    let existing = customer(&e, "ana@example.com", "active").await;
    let mut c = Client::default();
    // A brand-new Google sub that carries the e-mail of an existing customer.
    let a = login(&e, &mut c, "sub-intruder", "Ana@example.com").await;
    assert_refused(&a, "google_account_exists");
    assert_eq!(user_for(&e, "google", "sub-intruder").await, None);
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 1);

    // The same goes for a blocked account (nothing about its state is revealed).
    let _blocked = customer(&e, "blocked@example.com", "blocked").await;
    let a = login(&e, &mut Client::default(), "sub-b", "blocked@example.com").await;
    assert_refused(&a, "google_account_exists");

    // The safe path: sign in the usual way, then link from the profile.
    let mut s = Client::default();
    open_session(&e, &mut s, existing, "customer").await;
    let st = s.get(&e, "/api/v1/me/google").await;
    assert_eq!(
        st.body,
        json!({"enabled": true, "linked": false, "can_unlink": false})
    );
    let (flow, _) = start(
        &e,
        &mut s,
        "/api/v1/auth/google/link?next=/panel/profile%3Ftab%3Dsecurity",
    )
    .await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "sub-ana", "ana@gmail.example"),
    );
    let code = code_for(&flow, &token, &e);
    let a = s
        .get(
            &e,
            &format!(
                "/api/v1/auth/google/callback?code={code}&state={}",
                flow.state
            ),
        )
        .await;
    assert_eq!(a.status, StatusCode::FOUND);
    assert_eq!(a.location(), "/panel/profile?tab=security&google=linked");
    assert_eq!(user_for(&e, "google", "sub-ana").await, Some(existing));
    // Linking added no e-mail identity and emitted no registration.
    assert_eq!(user_for(&e, "email", "ana@gmail.example").await, None);
    assert_eq!(
        count(
            &e,
            "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'auth.customer_registered'"
        )
        .await,
        0
    );
    let st = s.get(&e, "/api/v1/me/google").await;
    assert_eq!(
        st.body,
        json!({"enabled": true, "linked": true, "can_unlink": true})
    );

    // From now on Google signs in to that account.
    let mut g = Client::default();
    let a = login(&e, &mut g, "sub-ana", "ana@gmail.example").await;
    assert_signed_in(&a);
    let me = g.get(&e, "/api/v1/me").await;
    assert_eq!(me.body["user"]["id"], existing.to_string());
}

/// Starts a link in `s` and lets Google answer; returns the callback URL, not yet opened.
async fn link_answer(e: &Env, s: &mut Client, sub: &str) -> String {
    let (flow, _) = start(e, s, "/api/v1/auth/google/link").await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, sub, "g@gmail.example"),
    );
    let code = code_for(&flow, &token, e);
    format!(
        "/api/v1/auth/google/callback?code={code}&state={}",
        flow.state
    )
}

#[tokio::test]
async fn a_session_that_ends_during_the_link_links_nothing() {
    let e = env().await;
    let ana = customer(&e, "ana@example.com", "active").await;
    let mut s = Client::default();
    open_session(&e, &mut s, ana, "customer").await;
    let url = link_answer(&e, &mut s, "sub-thief").await;
    // The owner signs everything out while the callback talks to Google.
    let mut hold = e.db.db().pool().begin().await.expect("tx");
    kit_db::sqlx::query("SELECT 1 FROM auth.users WHERE id = $1 FOR UPDATE")
        .bind(ana)
        .execute(&mut *hold)
        .await
        .expect("hold");
    kit_db::sqlx::query("UPDATE auth.sessions SET revoked_at = now() WHERE user_id = $1")
        .bind(ana)
        .execute(&mut *hold)
        .await
        .expect("end");
    let (a, ()) = tokio::join!(s.get(&e, &url), async {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        hold.commit().await.expect("release");
    });
    assert_eq!(
        a.location(),
        "/panel/profile?google_error=google_state_invalid"
    );
    assert_eq!(user_for(&e, "google", "sub-thief").await, None);
}

#[tokio::test]
async fn a_link_tells_the_email_on_file_and_needs_an_unlocked_account() {
    let locked = env_with(Opts {
        kyc_level: Some(2),
        ..Opts::default()
    })
    .await;
    let ana = customer(&locked, "ana@example.com", "active").await;
    let mut s = Client::default();
    open_session(&locked, &mut s, ana, "customer").await;
    let url = link_answer(&locked, &mut s, "sub-ana").await;
    assert_eq!(
        s.get(&locked, &url).await.location(),
        "/panel/profile?google_error=kyc_locked"
    );
    assert_eq!(user_for(&locked, "google", "sub-ana").await, None);

    let e = env_with(Opts {
        kyc_level: Some(1),
        ..Opts::default()
    })
    .await;
    let ana = customer(&e, "ana@example.com", "active").await;
    let mut s = Client::default();
    open_session(&e, &mut s, ana, "customer").await;
    let url = link_answer(&e, &mut s, "sub-ana").await;
    assert_eq!(
        s.get(&e, &url).await.location(),
        "/panel/profile?google=linked"
    );
    let notice: (Uuid, String, Option<String>) =
        kit_db::sqlx::query_as("SELECT id, kind, email FROM auth.contact_notices")
            .fetch_one(e.db.db().pool())
            .await
            .expect("one notice");
    assert_eq!(notice.1, "google");
    assert_eq!(notice.2.as_deref(), Some("ana@example.com"));
    let event: Value =
        kit_db::sqlx::query_scalar("SELECT payload FROM kit_jobs.jobs WHERE kind = $1")
            .bind(mod_auth::CONTACT_CHANGED)
            .fetch_one(e.db.db().pool())
            .await
            .expect("one event");
    assert_eq!(
        event,
        json!({"notice_id": notice.0, "user_id": ana, "kind": "google"})
    );
}

#[tokio::test]
async fn linking_and_unlinking_end_the_other_sessions() {
    let e = env().await;
    let user = customer(&e, "zoe@example.com", "active").await;
    let mut here = Client::with_csrf(&e).await;
    open_session(&e, &mut here, user, "customer").await;
    let mut other = Client::with_csrf(&e).await;
    open_session(&e, &mut other, user, "customer").await;
    let url = link_answer(&e, &mut here, "sub-zoe").await;
    let linked = here.get(&e, &url).await;
    assert_eq!(linked.location(), "/panel/profile?google=linked");
    let me = "/api/v1/me/google";
    assert_eq!(other.get(&e, me).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(here.get(&e, me).await.status, StatusCode::OK);

    // Somebody who came in with the Google account leaves with it.
    let mut stranger = Client::default();
    assert_signed_in(&login(&e, &mut stranger, "sub-zoe", "z@example.com").await);
    let a = here.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    assert_eq!(stranger.get(&e, me).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(here.get(&e, me).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_sign_in_during_the_unlink_opens_no_session() {
    let e = env().await;
    let user = customer(&e, "zoe@example.com", "active").await;
    let mut here = Client::with_csrf(&e).await;
    open_session(&e, &mut here, user, "customer").await;
    let url = link_answer(&e, &mut here, "sub-zoe").await;
    let linked = here.get(&e, &url).await;
    assert_eq!(linked.location(), "/panel/profile?google=linked");
    // The unlink holds the user row and is not committed yet.
    let mut tx = e.db.db().pool().begin().await.expect("tx");
    for sql in [
        "SELECT 1 FROM auth.users WHERE id = $1 FOR UPDATE",
        "DELETE FROM auth.identities WHERE user_id = $1 AND kind = 'google'",
    ] {
        kit_db::sqlx::query(sql)
            .bind(user)
            .execute(&mut *tx)
            .await
            .expect("unlink");
    }
    let mut late = Client::default();
    let commit = async {
        e.db.wait_for_locks(1).await;
        tx.commit().await.expect("commit");
    };
    tokio::join!(login(&e, &mut late, "sub-zoe", "zoe@example.com"), commit);
    let me = late.get(&e, "/api/v1/me/google").await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED, "{}", me.body);
}

#[tokio::test]
async fn a_first_sign_in_on_two_devices_at_once_shares_the_account() {
    let e = env().await;
    // What the other device's sign-in has written and not committed yet.
    let mut tx = e.db.db().pool().begin().await.expect("tx");
    kit_db::sqlx::raw_sql(
        "WITH u AS (INSERT INTO auth.users (id) VALUES (gen_random_uuid()) RETURNING id)
         INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         SELECT gen_random_uuid(), u.id, k, v, now()
           FROM u, (VALUES ('google', 'sub-twin'), ('email', 'twin@example.com')) i (k, v)",
    )
    .execute(&mut *tx)
    .await
    .expect("other device");
    let mut here = Client::default();
    let commit = async {
        e.db.wait_for_locks(1).await;
        tx.commit().await.expect("commit");
    };
    let (answer, ()) = tokio::join!(login(&e, &mut here, "sub-twin", "twin@example.com"), commit);
    assert_signed_in(&answer);
    // The cookie lasts as long as the session can, not only as long as an unused one.
    let ninety_days = format!("Max-Age={}", 90 * 86_400);
    let session = answer.set_cookies();
    let session = session.iter().find(|c| c.starts_with("sessionid="));
    assert!(
        session.is_some_and(|c| c.contains(&ninety_days)),
        "{session:?}"
    );
    let users: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.users")
        .fetch_one(e.db.db().pool())
        .await
        .expect("users");
    assert_eq!(users, 1);
}

#[tokio::test]
async fn a_sign_in_beside_a_link_adds_no_email_to_the_account() {
    let e = env().await;
    let owner = customer(&e, "bar@example.com", "active").await;
    // The link of another device, not committed yet.
    let mut tx = e.db.db().pool().begin().await.expect("tx");
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES (gen_random_uuid(), $1, 'google', 'sub-both', now())",
    )
    .bind(owner)
    .execute(&mut *tx)
    .await
    .expect("link");
    let mut here = Client::default();
    let commit = async {
        e.db.wait_for_locks(1).await;
        tx.commit().await.expect("commit");
    };
    let (answer, ()) = tokio::join!(login(&e, &mut here, "sub-both", "foo@example.com"), commit);
    assert_signed_in(&answer);
    assert_eq!(user_for(&e, "email", "foo@example.com").await, None);
    assert_eq!(count(&e, "SELECT count(*) FROM auth.users").await, 1);
}

#[tokio::test]
async fn link_rules() {
    let e = env().await;
    let ana = customer(&e, "ana@example.com", "active").await;
    let bob = customer(&e, "bob@example.com", "active").await;
    let mut a_s = Client::default();
    open_session(&e, &mut a_s, ana, "customer").await;
    let mut b_s = Client::default();
    open_session(&e, &mut b_s, bob, "customer").await;

    async fn link(e: &Env, s: &mut Client, sub: &str) -> Answer {
        link_from(e, s, sub, "").await
    }
    async fn link_from(e: &Env, s: &mut Client, sub: &str, query: &str) -> Answer {
        let (flow, _) = start(e, s, &format!("/api/v1/auth/google/link{query}")).await;
        let token = sign(
            google_keys::KEY1_PKCS8_B64,
            KID1,
            "RS256",
            &claims(&flow.nonce, sub, "g@gmail.example"),
        );
        let code = code_for(&flow, &token, e);
        s.get(
            e,
            &format!(
                "/api/v1/auth/google/callback?code={code}&state={}",
                flow.state
            ),
        )
        .await
    }

    let a = link(&e, &mut a_s, "sub-ana").await;
    assert_eq!(a.location(), "/panel/profile?google=linked");
    // Linking the same Google account again is a no-op success.
    let a = link(&e, &mut a_s, "sub-ana").await;
    assert_eq!(a.location(), "/panel/profile?google=linked");
    // A page whose address is not ASCII is found again, too.
    let a = link_from(&e, &mut a_s, "sub-ana", "?next=/p%3Ftab%3D%D8%A7").await;
    assert_eq!(a.location(), "/p?tab=%D8%A7&google=linked");
    // Another customer cannot take a Google account that is already linked.
    let a = link(&e, &mut b_s, "sub-ana").await;
    assert_eq!(a.location(), "/panel/profile?google_error=google_in_use");
    assert_eq!(user_for(&e, "google", "sub-ana").await, Some(ana));
    // One Google account per customer: a different sub needs an unlink first.
    let a = link(&e, &mut a_s, "sub-other").await;
    assert_eq!(
        a.location(),
        "/panel/profile?google_error=google_already_linked"
    );

    // The link must finish in the session that started it.
    let (flow, _) = start(&e, &mut b_s, "/api/v1/auth/google/link").await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "sub-bob", "bob@gmail.example"),
    );
    let code = code_for(&flow, &token, &e);
    let url = format!(
        "/api/v1/auth/google/callback?code={code}&state={}",
        flow.state
    );
    let mut other = Client::default();
    open_session(&e, &mut other, ana, "customer").await;
    other
        .cookies
        .insert("g_login".into(), b_s.cookies["g_login"].clone());
    let a = other.get(&e, &url).await;
    assert_eq!(
        a.location(),
        "/panel/profile?google_error=google_state_invalid"
    );
    // ... nor without any session (signed out in between).
    let mut anon = Client::default();
    anon.cookies
        .insert("g_login".into(), b_s.cookies["g_login"].clone());
    let a = anon.get(&e, &url).await;
    assert_eq!(a.status, StatusCode::FOUND);
    assert_eq!(user_for(&e, "google", "sub-bob").await, None);
    // Anonymous visitors cannot start a link at all.
    let a = Client::default().get(&e, "/api/v1/auth/google/link").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn staff_never_sign_in_or_link_through_google() {
    let e = env().await;
    let staff = mod_auth::create_staff(
        &e.auth,
        "boss@example.com",
        "correct horse battery",
        &["owner"],
    )
    .await
    .expect("staff")
    .user_id;

    // A Google account with the staff member's e-mail does not become that account or a copy.
    let a = login(&e, &mut Client::default(), "sub-boss", "boss@example.com").await;
    assert_refused(&a, "google_account_exists");
    assert_eq!(user_for(&e, "google", "sub-boss").await, None);

    // Even a Google identity that somehow exists on a staff user cannot open a session.
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'google', 'sub-boss2', now())",
    )
    .bind(kit_db::new_id())
    .bind(staff)
    .execute(e.db.db().pool())
    .await
    .expect("identity");
    let a = login(&e, &mut Client::default(), "sub-boss2", "boss@example.com").await;
    assert_refused(&a, "staff_not_allowed");

    // A staff session cannot start a link, and a customer who also holds a staff role cannot
    // finish one.
    let mut s = Client::default();
    open_session(&e, &mut s, staff, "staff").await;
    let a = s.get(&e, "/api/v1/auth/google/link").await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(a.body["error"]["code"], "customer_session_required");
    let a = s.get(&e, "/api/v1/me/google").await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);

    let hybrid = customer(&e, "hybrid@example.com", "active").await;
    kit_db::sqlx::query(
        "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = 'owner'",
    )
    .bind(hybrid)
    .execute(e.db.db().pool())
    .await
    .expect("staff role");
    let mut h = Client::default();
    open_session(&e, &mut h, hybrid, "customer").await;
    let (flow, _) = start(&e, &mut h, "/api/v1/auth/google/link").await;
    let token = sign(
        google_keys::KEY1_PKCS8_B64,
        KID1,
        "RS256",
        &claims(&flow.nonce, "sub-hybrid", "h@gmail.example"),
    );
    let code = code_for(&flow, &token, &e);
    let a = h
        .get(
            &e,
            &format!(
                "/api/v1/auth/google/callback?code={code}&state={}",
                flow.state
            ),
        )
        .await;
    assert_eq!(
        a.location(),
        "/panel/profile?google_error=staff_not_allowed"
    );
    assert_eq!(user_for(&e, "google", "sub-hybrid").await, None);
}

#[tokio::test]
async fn blocked_accounts_get_no_session() {
    let e = env().await;
    let id = customer(&e, "gone@example.com", "blocked").await;
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'google', 'sub-gone', now())",
    )
    .bind(kit_db::new_id())
    .bind(id)
    .execute(e.db.db().pool())
    .await
    .expect("identity");
    let a = login(&e, &mut Client::default(), "sub-gone", "gone@example.com").await;
    assert_refused(&a, "account_blocked");
}

#[tokio::test]
async fn the_only_sign_in_method_cannot_be_unlinked() {
    // E-mail codes are available: a Google-created account has an e-mail identity, so unlinking
    // is allowed and the account keeps working with codes.
    let e = env().await;
    let mut c = Client::default();
    assert_signed_in(&login(&e, &mut c, "sub-ana", "ana@example.com").await);
    let st = c.get(&e, "/api/v1/me/google").await;
    assert_eq!(
        st.body,
        json!({"enabled": true, "linked": true, "can_unlink": true})
    );

    // Remove the e-mail identity: Google is now the only method.
    kit_db::sqlx::query("DELETE FROM auth.identities WHERE kind = 'email'")
        .execute(e.db.db().pool())
        .await
        .expect("delete");
    let st = c.get(&e, "/api/v1/me/google").await;
    assert_eq!(st.body["can_unlink"], false);
    let a = c.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
    assert_eq!(a.status, StatusCode::CONFLICT);
    assert_eq!(a.body["error"]["code"], "last_sign_in_method");
    assert_eq!(
        count(
            &e,
            "SELECT count(*) FROM auth.identities WHERE kind = 'google'"
        )
        .await,
        1
    );

    // An identity whose channel is switched off does not count as a way to sign in.
    let user = user_for(&e, "google", "sub-ana").await.expect("user");
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'phone', '+989121234567', now())",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .execute(e.db.db().pool())
    .await
    .expect("phone");
    let only_email = env_with(Opts {
        channels: vec!["email"],
        ..Opts::default()
    })
    .await;
    let mut c2 = Client::default();
    assert_signed_in(&login(&only_email, &mut c2, "sub-x", "x@example.com").await);
    kit_db::sqlx::query(
        "UPDATE auth.identities SET kind = 'phone', value = '+989129999999' WHERE kind = 'email'",
    )
    .execute(only_email.db.db().pool())
    .await
    .expect("swap");
    let a = c2
        .call(&only_email.app, "DELETE", "/api/v1/me/google", None)
        .await;
    assert_eq!(
        a.status,
        StatusCode::CONFLICT,
        "phone does not work without the SMS channel"
    );

    // With a method that works, unlinking succeeds and Google sign-in then stops matching.
    let a = c.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
    assert_eq!(
        a.status,
        StatusCode::NO_CONTENT,
        "phone + SMS channel is a way in"
    );
    assert_eq!(user_for(&e, "google", "sub-ana").await, None);
    let a = c.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND, "nothing left to unlink");

    // Unlink needs the CSRF header like every unsafe call.
    let user2 = customer(&e, "z@example.com", "active").await;
    let mut z = Client::default();
    open_session(&e, &mut z, user2, "customer").await;
    z.cookies.remove("csrftoken");
    let a = z.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(a.body["error"]["code"], "csrf_failed");
}

#[tokio::test]
async fn telegram_counts_as_another_method_only_when_configured() {
    for (telegram, support_only, want) in [
        (true, false, StatusCode::NO_CONTENT),
        (true, true, StatusCode::CONFLICT),
        (false, false, StatusCode::CONFLICT),
    ] {
        let e = env_with(Opts {
            telegram,
            support_only,
            ..Opts::default()
        })
        .await;
        let mut c = Client::default();
        assert_signed_in(&login(&e, &mut c, "sub-t", "t@example.com").await);
        let user = user_for(&e, "google", "sub-t").await.expect("user");
        kit_db::sqlx::query("DELETE FROM auth.identities WHERE kind = 'email'")
            .execute(e.db.db().pool())
            .await
            .expect("delete");
        kit_db::sqlx::query(
            "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'telegram', '42', now())",
        )
        .bind(kit_db::new_id())
        .bind(user)
        .execute(e.db.db().pool())
        .await
        .expect("telegram");
        let a = c.call(&e.app, "DELETE", "/api/v1/me/google", None).await;
        assert_eq!(
            a.status, want,
            "telegram: {telegram}, support only: {support_only}"
        );
    }
}

#[tokio::test]
async fn both_steps_are_limited_per_address() {
    let e = env().await;
    let fill = async |prefix: &str, count: i32| {
        kit_db::sqlx::query("UPDATE auth.rate_limits SET count = $2 WHERE starts_with(key, $1)")
            .bind(prefix)
            .bind(count)
            .execute(e.db.db().pool())
            .await
            .expect("fill")
            .rows_affected()
    };
    let mut c = Client::default();
    let (flow, _) = start(&e, &mut c, "/api/v1/auth/google/start").await;
    assert_eq!(fill("google-start-ip:", 30).await, 1);
    let a = c.get(&e, "/api/v1/auth/google/start").await;
    assert_refused(&a, "rate_limited");
    let forged = "/api/v1/auth/google/callback?code=x&state=forged";
    assert_refused(&c.get(&e, forged).await, "google_state_invalid");
    assert_eq!(fill("google-cb-ip:", 60).await, 1);
    let url = format!("/api/v1/auth/google/callback?code=x&state={}", flow.state);
    assert_refused(&c.get(&e, &url).await, "rate_limited");
    assert_eq!(e.idp.token_calls.load(SeqCst), 0);
}

#[tokio::test]
async fn the_callback_counts_for_the_ipv6_network_too() {
    let e = env().await;
    for client in ["2001:db8:1:1::1", "2001:db8:1:2::1"] {
        let request = Request::get("/api/v1/auth/google/callback?code=x&state=y")
            .header("x-real-ip", client)
            .body(Body::empty())
            .expect("request");
        e.app.clone().oneshot(request).await.expect("response");
    }
    let count: Option<i64> = kit_db::sqlx::query_scalar(
        "SELECT sum(count)::bigint FROM auth.rate_limits WHERE starts_with(key, 'google-cb-net:')",
    )
    .fetch_one(e.db.db().pool())
    .await
    .expect("counters");
    assert_eq!(count, Some(2));
}
