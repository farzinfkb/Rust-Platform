//! Staff API tokens. Fixtures are inserted with SQL; the token endpoints
//! themselves are exercised through the real router, layers included.

#[path = "support/source_roles.rs"]
mod source_roles;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
    middleware,
};
use http_body_util::BodyExt;
use kit_api::Api;
use kit_db::{Uuid, testing::TestDb};
use mod_auth::{AppMeta, Auth, AuthConfig, Branding, MemorySender, OtpPolicy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CSRF: &str = "csrf-test-token";

const KNOWN: &[&str] = &[
    "admin.access",
    "reseller.access",
    "users.view",
    "users.manage",
    "users.contact.manage",
    "staff.manage",
    "roles.manage",
    "orders.view",
    "tickets.view",
    "tickets.reply",
    "catalog.view",
    "training.view",
    "hr.manage",
    "hr.reports",
];

struct Env {
    db: TestDb,
    app: Router,
    auth: Auth,
}

async fn env() -> Env {
    let db = source_roles::test_db().await;
    let cfg = AuthConfig {
        server_key: [7u8; 32],
        production: false,
        secure_cookies: false,
        session_days: 30,
        otp: OtpPolicy::default(),
        otp_channels: vec!["email".into(), "sms".into()],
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
        known_permissions: KNOWN.iter().map(|s| (*s).to_owned()).collect(),
        client_ip_header: "x-real-ip".into(),
        telegram: None,
    };
    // The source app's identity-bound areas, as it registers them.
    let auth = Auth::new(db.db().clone(), cfg, Arc::new(MemorySender::default()))
        .expect("auth")
        .with_not_delegable(&["reseller.access", "training.view"]);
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
    Env { db, app, auth }
}

impl Env {
    fn pool(&self) -> &kit_db::sqlx::PgPool {
        self.db.db().pool()
    }

    /// A fresh authenticator code for the owner of the session, whatever codes were used before.
    async fn fresh_code(&self, session: &str) -> String {
        use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::Aead};
        let nonce = [3u8; 12];
        let mut sealed = nonce.to_vec();
        sealed.extend(
            ChaCha20Poly1305::new((&self.auth.config().server_key).into())
                .encrypt((&nonce).into(), TOTP_SECRET.as_slice())
                .expect("seal"),
        );
        kit_db::sqlx::query(
            "UPDATE auth.staff_credentials SET totp_sealed = $1, totp_last_step = 0
              WHERE user_id = (SELECT user_id FROM auth.sessions WHERE token_hash = $2)",
        )
        .bind(sealed)
        .bind(Sha256::digest(session.as_bytes()).to_vec())
        .execute(self.pool())
        .await
        .expect("secret");
        kit_db::sqlx::query("DELETE FROM auth.rate_limits WHERE key LIKE 'staff-stepup%'")
            .execute(self.pool())
            .await
            .expect("limits");
        totp(TOTP_SECRET)
    }

    /// One request; `session` is a raw session token (cookie), CSRF is always satisfied. A request for
    /// a new token gets a good code unless it brings its own.
    async fn call(
        &self,
        method: &str,
        path: &str,
        mut body: Option<Value>,
        session: Option<&str>,
    ) -> (StatusCode, Value, HeaderMap) {
        if let ("POST", TOKENS, Some(v), Some(s)) = (method, path, &mut body, session)
            && v.get("code").is_none()
        {
            v["code"] = json!(self.fresh_code(s).await);
        }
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
        let bytes = body.collect().await.expect("body").to_bytes();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json")
        };
        (parts.status, v, parts.headers)
    }

    async fn role(&self, name: &str, perms: &[&str]) -> Uuid {
        let id = kit_db::new_id();
        let perms: Vec<String> = perms.iter().map(|s| (*s).to_owned()).collect();
        kit_db::sqlx::query(
            "INSERT INTO auth.roles (id, name, staff, perms) VALUES ($1, $2, true, $3)",
        )
        .bind(id)
        .bind(name)
        .bind(perms)
        .execute(self.pool())
        .await
        .expect("role");
        id
    }

    /// A staff account (fixture row) with roles; returns its id.
    async fn staff(&self, email: &str, roles: &[&str]) -> Uuid {
        let id = kit_db::new_id();
        kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, $2)")
            .bind(id)
            .bind(email.split('@').next())
            .execute(self.pool())
            .await
            .expect("user");
        kit_db::sqlx::query(
            "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
             VALUES ($1, $2, 'email', $3, now())",
        )
        .bind(kit_db::new_id())
        .bind(id)
        .bind(email)
        .execute(self.pool())
        .await
        .expect("identity");
        kit_db::sqlx::query(
            "INSERT INTO auth.staff_credentials (user_id, email, password_hash, totp_sealed)
             VALUES ($1, $2, 'not-a-hash', '\\x00')",
        )
        .bind(id)
        .bind(email)
        .execute(self.pool())
        .await
        .expect("credentials");
        for r in roles {
            self.give(id, r).await;
        }
        id
    }

    async fn give(&self, user: Uuid, role: &str) {
        kit_db::sqlx::query(
            "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = $2",
        )
        .bind(user)
        .bind(role)
        .execute(self.pool())
        .await
        .expect("give role");
    }

    /// A customer account with a verified phone (and optional display name).
    async fn customer(&self, phone: &str, name: Option<&str>) -> Uuid {
        let id = kit_db::new_id();
        kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, $2)")
            .bind(id)
            .bind(name)
            .execute(self.pool())
            .await
            .expect("user");
        kit_db::sqlx::query(
            "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
             VALUES ($1, $2, 'phone', $3, now())",
        )
        .bind(kit_db::new_id())
        .bind(id)
        .bind(phone)
        .execute(self.pool())
        .await
        .expect("identity");
        self.give(id, "customer").await;
        id
    }

    /// Opens a session for `user` directly; returns the raw cookie token.
    async fn session(&self, user: Uuid, kind: &str) -> String {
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

    /// A staff account with a staff session: `(id, token)`.
    async fn staff_session(&self, email: &str, roles: &[&str]) -> (Uuid, String) {
        let id = self.staff(email, roles).await;
        let token = self.session(id, "staff").await;
        (id, token)
    }

    async fn total_user(&self, email: &str) -> Uuid {
        kit_db::sqlx::query_scalar("SELECT user_id FROM auth.staff_credentials WHERE email = $1")
            .bind(email)
            .fetch_one(self.pool())
            .await
            .expect("user")
    }

    async fn count(&self, sql: &str, id: Uuid) -> i64 {
        kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(id)
            .fetch_one(self.pool())
            .await
            .expect("count")
    }

    /// A count query without parameters.
    async fn total(&self, sql: &str) -> i64 {
        kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(self.pool())
            .await
            .expect("total")
    }

    async fn audits(&self, action: &str, target: Uuid) -> i64 {
        kit_db::sqlx::query_scalar(
            "SELECT count(*) FROM auth.admin_audit WHERE action = $1 AND target_id = $2",
        )
        .bind(action)
        .bind(target)
        .fetch_one(self.pool())
        .await
        .expect("audit count")
    }

    /// A request authenticated only by `Authorization: Bearer` (no cookies at all).
    async fn bearer(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        token: &str,
    ) -> (StatusCode, Value, HeaderMap) {
        self.raw(
            method,
            path,
            body,
            &[("authorization", format!("Bearer {token}"))],
        )
        .await
    }

    /// A request with exactly the given headers.
    async fn raw(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, String)],
    ) -> (StatusCode, Value, HeaderMap) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("x-real-ip", "10.0.0.1");
        for (k, v) in headers {
            b = b.header(*k, v);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .expect("request");
        let resp = self.app.clone().oneshot(req).await.expect("response");
        let (parts, body) = resp.into_parts();
        let bytes = body.collect().await.expect("body").to_bytes();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json")
        };
        (parts.status, v, parts.headers)
    }

    /// Creates a token through the API as the session's owner; returns `(id, secret)`.
    async fn mint(&self, session: &str, scopes: &[&str]) -> (Uuid, String) {
        let (st, v, _) = self
            .call(
                "POST",
                "/api/v1/me/api-tokens",
                Some(json!({"name": "bot", "scopes": scopes})),
                Some(session),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        (
            v["id"].as_str().expect("id").parse().expect("uuid"),
            v["token"].as_str().expect("token").to_owned(),
        )
    }
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

const TOKENS: &str = "/api/v1/me/api-tokens";
const TOTP_SECRET: &[u8; 20] = b"12345678901234567890";

/// RFC 6238, apart from the crate's own code.
fn totp(secret: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let step = chrono::Utc::now().timestamp() / 30;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("key");
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let at = usize::from(h[19] & 0xf);
    let n = u32::from_be_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]) & 0x7fff_ffff;
    format!("{:06}", n % 1_000_000)
}

/// A token outlives its session: a stolen session alone must not get to one.
#[tokio::test]
async fn a_token_needs_a_fresh_authenticator_code() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let good = e.fresh_code(&s).await;
    let ask = async |c: &str| {
        let body = json!({"name": "bot", "scopes": ["orders.view"], "code": c});
        let (st, v, _) = e.call("POST", TOKENS, Some(body), Some(&s)).await;
        (st, code(&v).to_owned())
    };
    let refused = (StatusCode::UNPROCESSABLE_ENTITY, "totp_invalid".to_owned());
    let wrong = if good == "000000" { "000001" } else { "000000" };
    assert_eq!(ask(wrong).await, refused);
    assert_eq!(ask(&good).await.0, StatusCode::CREATED);
    assert_eq!(ask(&good).await, refused, "a code works once");
    for _ in 0..7 {
        ask(wrong).await;
    }
    assert_eq!(ask(wrong).await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(e.total("SELECT count(*) FROM auth.api_tokens").await, 1);
}

#[tokio::test]
async fn create_shows_the_token_once_and_nothing_else_ever_does() {
    let e = env().await;
    let (user, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (st, v, h) = e
        .call(
            "POST",
            TOKENS,
            Some(json!({"name": "  Reports bot ", "scopes": ["users.view", "users.view", "orders.view"]})),
            Some(&s),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    let token = v["token"].as_str().expect("token");
    assert!(token.starts_with("pat_"));
    assert_eq!(token.len(), 4 + 43, "pat_ + 32 bytes base64url");
    assert_eq!(v["prefix"], token[..8]);
    assert_eq!(v["name"], "Reports bot");
    assert_eq!(
        v["scopes"],
        json!(["orders.view", "users.view"]),
        "deduplicated, sorted"
    );
    // The default lifetime is 90 days.
    let days: i64 = e
        .total("SELECT extract(day FROM expires_at - created_at)::bigint FROM auth.api_tokens")
        .await;
    assert_eq!(days, 90);
    // Only the hash is stored.
    let hashed: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.api_tokens WHERE token_hash = $1 AND prefix = $2",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(&token[..8])
    .fetch_one(e.pool())
    .await
    .expect("count");
    assert_eq!(hashed, 1);
    let plain: i64 = kit_db::sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM auth.api_tokens t WHERE t::text LIKE '%' || $1 || '%')
              + (SELECT count(*) FROM auth.admin_audit a WHERE a::text LIKE '%' || $1 || '%')",
    )
    .bind(token)
    .fetch_one(e.pool())
    .await
    .expect("count");
    assert_eq!(plain, 0, "the plain token is nowhere in the database");
    // The list shows the prefix, never the token or its hash.
    let (st, list, _) = e.call("GET", TOKENS, None, Some(&s)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["count"], 1);
    assert_eq!(list["results"][0]["prefix"], token[..8]);
    let text = list.to_string();
    assert!(!text.contains(token) && !text.contains("token_hash") && !text.contains("\"token\""));
    assert_eq!(e.audits("api_token.create", user).await, 1);
}

#[tokio::test]
async fn scopes_must_be_a_known_subset_of_the_callers_permissions() {
    let e = env().await;
    e.role("viewer", &["users.view", "orders.view"]).await;
    let (_, s) = e.staff_session("v@example.com", &["viewer"]).await;
    let create = |body: Value| {
        let e = &e;
        let s = s.clone();
        async move { e.call("POST", TOKENS, Some(body), Some(&s)).await }
    };
    // Allowed: a subset of what the caller holds.
    let (st, _, _) = create(json!({"name": "a", "scopes": ["orders.view"]})).await;
    assert_eq!(st, StatusCode::CREATED);
    // Not held (a real permission): escalation.
    let (st, v, _) = create(json!({"name": "a", "scopes": ["orders.view", "users.manage"]})).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    // Unknown names are a validation error, not a permission question.
    let (st, v, _) = create(json!({"name": "a", "scopes": ["made.up"]})).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    let m = mod_auth::MESSAGES
        .iter()
        .find(|m| m.code == "permission_unknown")
        .expect("message");
    assert_eq!(
        v["error"]["fields"]["scopes"][0], m.fa,
        "field code resolved from the catalog"
    );
    // Empty scopes, bad names, bad lifetimes.
    for body in [
        json!({"name": "a", "scopes": []}),
        json!({"name": "", "scopes": ["orders.view"]}),
        json!({"name": "   ", "scopes": ["orders.view"]}),
        json!({"name": "x".repeat(81), "scopes": ["orders.view"]}),
        json!({"name": "a", "scopes": ["orders.view"], "expires_in_days": 0}),
        json!({"name": "a", "scopes": ["orders.view"], "expires_in_days": 366}),
        json!({"name": "a", "scopes": ["orders.view"], "expires_in_days": -5}),
        json!({"scopes": ["orders.view"]}),
    ] {
        let (st, v, _) = create(body.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body} -> {v}");
    }
    let (st, v, _) =
        create(json!({"name": "a", "scopes": ["orders.view"], "expires_in_days": 365})).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let (st, v, _) =
        create(json!({"name": "a", "scopes": ["orders.view"], "expires_in_days": 7})).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let days: Vec<i64> = kit_db::sqlx::query_scalar(
        "SELECT extract(day FROM expires_at - created_at)::bigint FROM auth.api_tokens ORDER BY 1",
    )
    .fetch_all(e.pool())
    .await
    .expect("days");
    assert_eq!(days, vec![7, 90, 365]);
}

#[tokio::test]
async fn at_most_25_live_tokens_per_account() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let mut last = Uuid::nil();
    for _ in 0..25 {
        last = e.mint(&s, &["users.view"]).await.0;
    }
    let (st, v, _) = e
        .call(
            "POST",
            TOKENS,
            Some(json!({"name": "x", "scopes": ["users.view"]})),
            Some(&s),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, "token_limit_reached")
    );
    // Revoking one frees a slot.
    let (st, _, _) = e
        .call("DELETE", &format!("{TOKENS}/{last}"), None, Some(&s))
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    e.mint(&s, &["users.view"]).await;
}

#[tokio::test]
async fn bearer_works_inside_its_scopes_and_is_denied_outside_them() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let target = e.customer("+989121110000", Some("Sara")).await;
    let (_, view_only) = e.mint(&s, &["users.view"]).await;
    let (_, manage) = e.mint(&s, &["users.manage"]).await;
    // Inside the scope (the owner holds everything, the token only users.view).
    let (st, v, _) = e
        .bearer("GET", "/api/v1/admin/users", None, &view_only)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // Outside it, although the owner could do it.
    let (st, v, _) = e
        .bearer("GET", "/api/v1/admin/staff", None, &view_only)
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    let (st, _, _) = e
        .bearer(
            "POST",
            &format!("/api/v1/admin/users/{target}/block"),
            None,
            &view_only,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // An unsafe call needs no CSRF header with a Bearer token (no cookie to ride on).
    let (st, v, _) = e
        .bearer(
            "POST",
            &format!("/api/v1/admin/users/{target}/block"),
            None,
            &manage,
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{v}");
    // The scheme name is case-insensitive.
    let (st, _, _) = e
        .raw(
            "GET",
            "/api/v1/admin/users",
            None,
            &[("authorization", format!("bearer {view_only}"))],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // A session cookie value is not a token, and a malformed token is just 401.
    for bad in [
        s.clone(),
        "pat_nope".to_owned(),
        String::new(),
        "x".repeat(500),
        format!("pat_{}", "x".repeat(500)),
    ] {
        let (st, v, _) = e.bearer("GET", "/api/v1/admin/users", None, &bad).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::UNAUTHORIZED, "not_authenticated"),
            "{bad:.20}"
        );
    }
}

#[tokio::test]
async fn a_bearer_request_never_sets_cookies() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (_, token) = e.mint(&s, &["users.view"]).await;
    // Without Bearer the endpoint sets the csrftoken cookie (so the check below means something).
    let (_, _, h) = e.raw("GET", "/api/v1/public/config", None, &[]).await;
    assert!(h.get(header::SET_COOKIE).is_some());
    let (st, _, h) = e.bearer("GET", "/api/v1/public/config", None, &token).await;
    assert_eq!(st, StatusCode::OK);
    assert!(h.get_all(header::SET_COOKIE).iter().next().is_none());
    // Not even a rejected one: the bad token answers 401 with no cookie either.
    let (_, _, h) = e
        .bearer("GET", "/api/v1/public/config", None, "pat_bad")
        .await;
    assert!(h.get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn a_role_downgrade_shrinks_the_token_at_once() {
    let e = env().await;
    e.role("wide", &["users.view", "users.manage"]).await;
    e.role("narrow", &["users.view"]).await;
    let (user, s) = e.staff_session("w@example.com", &["wide"]).await;
    let (_, token) = e.mint(&s, &["users.view", "users.manage"]).await;
    let target = e.customer("+989121110000", None).await;
    let block = format!("/api/v1/admin/users/{target}/block");
    let (st, _, _) = e.bearer("POST", &block, None, &token).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    // Downgrade: wide -> narrow. The same token loses users.manage on the next request.
    kit_db::sqlx::query("DELETE FROM auth.user_roles WHERE user_id = $1")
        .bind(user)
        .execute(e.pool())
        .await
        .expect("drop roles");
    e.give(user, "narrow").await;
    let (st, v, _) = e
        .bearer(
            "POST",
            &format!("/api/v1/admin/users/{target}/unblock"),
            None,
            &token,
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    let (st, _, _) = e.bearer("GET", "/api/v1/admin/users", None, &token).await;
    assert_eq!(st, StatusCode::OK);
    // And it never grows back by itself being older: give the wide role back, scopes still apply.
    e.give(user, "wide").await;
    let (st, _, _) = e
        .bearer(
            "POST",
            &format!("/api/v1/admin/users/{target}/unblock"),
            None,
            &token,
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    // Nothing of the scopes left: the token is dead (401).
    kit_db::sqlx::query("DELETE FROM auth.user_roles WHERE user_id = $1")
        .bind(user)
        .execute(e.pool())
        .await
        .expect("drop roles");
    let (st, _, _) = e.bearer("GET", "/api/v1/admin/users", None, &token).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_never_exceeds_the_owner_even_with_scopes_the_owner_lost() {
    let e = env().await;
    e.role("wide", &["users.view", "users.manage"]).await;
    let (_, s) = e.staff_session("w@example.com", &["wide"]).await;
    let (_, token) = e.mint(&s, &["users.manage"]).await;
    // The role itself is edited (no user_roles change): permissions come from the role row.
    kit_db::sqlx::query("UPDATE auth.roles SET perms = '{users.view}' WHERE name = 'wide'")
        .execute(e.pool())
        .await
        .expect("edit role");
    let (st, _, _) = e
        .bearer(
            "POST",
            "/api/v1/admin/users/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70/block",
            None,
            &token,
        )
        .await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "users.manage is gone, nothing is left"
    );
}

#[tokio::test]
async fn revoked_expired_blocked_and_former_staff_tokens_all_get_the_same_401() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (_, unknown_body, _) = e
        .bearer("GET", "/api/v1/admin/users", None, "pat_unknown")
        .await;
    let url = "/api/v1/admin/users";

    // Revoked (through the API).
    let (id, t) = e.mint(&s, &["users.view"]).await;
    assert_eq!(e.bearer("GET", url, None, &t).await.0, StatusCode::OK);
    let (st, _, _) = e
        .call("DELETE", &format!("{TOKENS}/{id}"), None, Some(&s))
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, body, h) = e.bearer("GET", url, None, &t).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body, unknown_body, "revoked looks exactly like unknown");
    assert_eq!(h[header::WWW_AUTHENTICATE], "Bearer");
    // Revoking again is fine (idempotent), another id is 404.
    let (st, _, _) = e
        .call("DELETE", &format!("{TOKENS}/{id}"), None, Some(&s))
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _, _) = e
        .call(
            "DELETE",
            &format!("{TOKENS}/{}", kit_db::new_id()),
            None,
            Some(&s),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = e
        .call("DELETE", &format!("{TOKENS}/not-a-uuid"), None, Some(&s))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Expired.
    let (id, t) = e.mint(&s, &["users.view"]).await;
    kit_db::sqlx::query(
        "UPDATE auth.api_tokens SET created_at = now() - interval '2 days',
                expires_at = now() - interval '1 day' WHERE id = $1",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("expire");
    let (st, body, _) = e.bearer("GET", url, None, &t).await;
    assert_eq!((st, &body), (StatusCode::UNAUTHORIZED, &unknown_body));

    // Owner blocked, then unblocked (the token works again only if it was not revoked: blocking
    // through SQL here does not revoke, so this checks the status join on its own).
    let (_, t) = e.mint(&s, &["users.view"]).await;
    let owner: Uuid = kit_db::sqlx::query_scalar("SELECT user_id FROM auth.sessions LIMIT 1")
        .fetch_one(e.pool())
        .await
        .expect("owner");
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(owner)
        .execute(e.pool())
        .await
        .expect("block");
    let (st, body, _) = e.bearer("GET", url, None, &t).await;
    assert_eq!((st, &body), (StatusCode::UNAUTHORIZED, &unknown_body));
    kit_db::sqlx::query("UPDATE auth.users SET status = 'active' WHERE id = $1")
        .bind(owner)
        .execute(e.pool())
        .await
        .expect("unblock");
    assert_eq!(e.bearer("GET", url, None, &t).await.0, StatusCode::OK);

    // No longer staff.
    kit_db::sqlx::query("DELETE FROM auth.staff_credentials WHERE user_id = $1")
        .bind(owner)
        .execute(e.pool())
        .await
        .expect("demote");
    let (st, body, _) = e.bearer("GET", url, None, &t).await;
    assert_eq!((st, &body), (StatusCode::UNAUTHORIZED, &unknown_body));
}

#[tokio::test]
async fn a_token_cannot_create_list_or_revoke_tokens() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (id, t) = e
        .mint(&s, &["users.view", "users.manage", "orders.view"])
        .await;
    let own = e
        .bearer(
            "POST",
            TOKENS,
            Some(json!({"name": "child", "scopes": ["users.view"]})),
            &t,
        )
        .await;
    assert_eq!(
        (own.0, code(&own.1)),
        (StatusCode::FORBIDDEN, "session_required")
    );
    let own = e.bearer("GET", TOKENS, None, &t).await;
    assert_eq!(
        (own.0, code(&own.1)),
        (StatusCode::FORBIDDEN, "session_required")
    );
    let own = e
        .bearer("DELETE", &format!("{TOKENS}/{id}"), None, &t)
        .await;
    assert_eq!(
        (own.0, code(&own.1)),
        (StatusCode::FORBIDDEN, "session_required")
    );
    // Nothing was created or revoked.
    assert_eq!(e.total("SELECT count(*) FROM auth.api_tokens").await, 1);
    assert_eq!(
        e.total("SELECT count(*) FROM auth.api_tokens WHERE revoked_at IS NULL")
            .await,
        1
    );
    // A customer session or no credentials at all: refused too.
    let c = e.customer("+989121112222", None).await;
    let cs = e.session(c, "customer").await;
    let (st, v, _) = e
        .call(
            "POST",
            TOKENS,
            Some(json!({"name": "x", "scopes": ["users.view"]})),
            Some(&cs),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "session_required"));
    let (st, v, _) = e.call("GET", TOKENS, None, None).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNAUTHORIZED, "not_authenticated")
    );
    // The owner's own tokens are invisible to another staff member.
    let (_, s2) = e.staff_session("p@example.com", &["owner"]).await;
    let (_, l, _) = e.call("GET", TOKENS, None, Some(&s2)).await;
    assert_eq!(l["count"], 0);
    let (st, _, _) = e
        .call("DELETE", &format!("{TOKENS}/{id}"), None, Some(&s2))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        e.total("SELECT count(*) FROM auth.api_tokens WHERE revoked_at IS NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn cookie_plus_bearer_is_ambiguous() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (_, t) = e.mint(&s, &["users.view", "users.manage"]).await;
    let both = |token: &str| {
        vec![
            ("cookie", format!("sessionid={s}; csrftoken={CSRF}")),
            ("x-csrftoken", CSRF.to_owned()),
            ("authorization", format!("Bearer {token}")),
        ]
    };
    for (method, path) in [
        ("GET", "/api/v1/admin/users"),
        ("POST", TOKENS),
        ("GET", "/api/v1/public/config"),
    ] {
        for token in [t.as_str(), "pat_garbage", "whatever"] {
            let (st, v, _) = e.raw(method, path, Some(json!({})), &both(token)).await;
            assert_eq!(
                (st, code(&v)),
                (StatusCode::BAD_REQUEST, "ambiguous_credentials"),
                "{method} {path}"
            );
        }
    }
    // No CSRF header and a Bearer: still 400 rather than a CSRF 403 (the cookie is what is wrong).
    let (st, v, _) = e
        .raw(
            "POST",
            "/api/v1/admin/users/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70/block",
            None,
            &[
                ("cookie", format!("sessionid={s}")),
                ("authorization", format!("Bearer {t}")),
            ],
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "ambiguous_credentials")
    );
    // Two Authorization headers are ambiguous as well.
    let (st, v, _) = e
        .raw(
            "GET",
            "/api/v1/admin/users",
            None,
            &[
                ("authorization", format!("Bearer {t}")),
                ("authorization", format!("Bearer {t}")),
            ],
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "ambiguous_credentials")
    );
    // A csrftoken cookie alone (no session cookie) does not make a Bearer request ambiguous.
    let (st, _, _) = e
        .raw(
            "GET",
            "/api/v1/admin/users",
            None,
            &[
                ("cookie", format!("csrftoken={CSRF}")),
                ("authorization", format!("Bearer {t}")),
            ],
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // The cookie session alone still works and is CSRF checked as before.
    let (st, _, _) = e.call("GET", "/api/v1/admin/users", None, Some(&s)).await;
    assert_eq!(st, StatusCode::OK);
    let (st, v, _) = e
        .raw(
            "POST",
            TOKENS,
            Some(json!({"name": "a", "scopes": ["users.view"]})),
            &[("cookie", format!("sessionid={s}"))],
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "csrf_failed"));
}

#[tokio::test]
async fn admin_lists_and_revokes_a_staff_members_tokens_with_an_audit_row() {
    let e = env().await;
    e.role("ops", &["orders.view"]).await;
    e.role("mgr", &["staff.manage"]).await;
    let (_, owner) = e.staff_session("o@example.com", &["owner"]).await;
    let owner_s = owner.clone();
    let (ops, ops_s) = e.staff_session("ops@example.com", &["ops"]).await;
    let (_, t) = e.mint(&ops_s, &["orders.view"]).await;
    let (other_id, _) = e.mint(&owner, &["users.view"]).await;
    let (tid, _) = e.mint(&ops_s, &["orders.view"]).await;

    // List: ids, prefixes and scopes, never a secret.
    let url = format!("/api/v1/admin/users/{ops}/api-tokens");
    let (st, v, _) = e.call("GET", &url, None, Some(&owner)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["count"], 2);
    let text = v.to_string();
    assert!(!text.contains(&t) && !text.contains("token_hash"));
    assert_eq!(v["results"][0]["scopes"], json!(["orders.view"]));

    // Revoke one: 204, audited once, effective at once; the other token lives on.
    let rev = format!("{url}/{tid}/revoke");
    let (st, v, _) = e.call("POST", &rev, None, Some(&owner)).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{v}");
    assert_eq!(e.audits("api_token.revoke", ops).await, 1);
    let detail: Value = kit_db::sqlx::query_scalar(
        "SELECT detail FROM auth.admin_audit WHERE action = 'api_token.revoke'",
    )
    .fetch_one(e.pool())
    .await
    .expect("detail");
    assert_eq!(detail, json!({"token_id": tid}));
    // The other token still authenticates (unknown route: 404, a revoked one would be 401).
    assert_eq!(
        e.bearer("GET", "/api/v1/admin/nothing", None, &t).await.0,
        StatusCode::NOT_FOUND
    );
    // Repeating writes no second row.
    let (st, _, _) = e.call("POST", &rev, None, Some(&owner)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(e.audits("api_token.revoke", ops).await, 1);
    // A token of somebody else under this user's path, an unknown id, a bad id: 404.
    for bad in [
        other_id.to_string(),
        kit_db::new_id().to_string(),
        "nope".to_owned(),
    ] {
        let (st, _, _) = e
            .call("POST", &format!("{url}/{bad}/revoke"), None, Some(&owner))
            .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{bad}");
    }
    assert_eq!(
        e.total("SELECT count(*) FROM auth.api_tokens WHERE revoked_at IS NOT NULL")
            .await,
        1
    );
    // Unknown user.
    let (st, _, _) = e
        .call(
            "GET",
            &format!("/api/v1/admin/users/{}/api-tokens", kit_db::new_id()),
            None,
            Some(&owner),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Guards: the caller needs staff.manage, every permission the target holds, and not self.
    let (_, mgr_s) = e.staff_session("m@example.com", &["mgr"]).await;
    let (st, v, _) = e.call("POST", &rev, None, Some(&mgr_s)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e.call("GET", &url, None, Some(&mgr_s)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e.call("GET", &url, None, Some(&ops_s)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    // Not on oneself (own tokens go through /me), whoever you are.
    let owner = e.total_user("o@example.com").await;
    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/users/{owner}/api-tokens/{other_id}/revoke"),
            None,
            Some(&owner_s),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "self_action_denied")
    );
}

#[tokio::test]
async fn ending_sessions_revokes_tokens_block_disable_sessions_revoke_and_totp_reset() {
    let e = env().await;
    e.role("ops", &["orders.view"]).await;
    let (_, owner) = e.staff_session("o@example.com", &["owner"]).await;
    for (name, path) in [
        ("block", "/api/v1/admin/users/{id}/block"),
        ("disable", "/api/v1/admin/staff/{id}/disable"),
        ("sessions", "/api/v1/admin/users/{id}/sessions/revoke"),
        ("totp", "/api/v1/admin/staff/{id}/totp/reset"),
    ] {
        let (id, ops_s) = e
            .staff_session(&format!("{name}@example.com"), &["ops"])
            .await;
        let (_, t) = e.mint(&ops_s, &["orders.view"]).await;
        let (_, t2) = e.mint(&ops_s, &["orders.view"]).await;
        let before = e.bearer("GET", "/api/v1/admin/nothing", None, &t).await.0;
        assert_eq!(
            before,
            StatusCode::NOT_FOUND,
            "{name}: authenticated before (unknown route)"
        );
        let (st, v, _) = e
            .call(
                "POST",
                &path.replace("{id}", &id.to_string()),
                None,
                Some(&owner),
            )
            .await;
        assert!(st.is_success(), "{name}: {v}");
        for tok in [&t, &t2] {
            let (st, _, _) = e.bearer("GET", "/api/v1/admin/nothing", None, tok).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{name}");
        }
        let live: i64 = e
            .count(
                "SELECT count(*) FROM auth.api_tokens WHERE revoked_at IS NULL AND user_id = $1",
                id,
            )
            .await;
        assert_eq!(live, 0, "{name}");
    }
}

#[tokio::test]
async fn last_used_is_written_at_most_once_a_minute() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (id, t) = e.mint(&s, &["users.view"]).await;
    let used = || async {
        let v: Option<chrono::DateTime<chrono::Utc>> =
            kit_db::sqlx::query_scalar("SELECT last_used_at FROM auth.api_tokens WHERE id = $1")
                .bind(id)
                .fetch_one(e.pool())
                .await
                .expect("last used");
        v
    };
    assert!(used().await.is_none(), "creating is not using");
    e.bearer("GET", "/api/v1/admin/users", None, &t).await;
    let first = used().await.expect("set on first use");
    e.bearer("GET", "/api/v1/admin/users", None, &t).await;
    e.bearer("GET", "/api/v1/admin/users", None, &t).await;
    assert_eq!(used().await, Some(first), "not rewritten within a minute");
    kit_db::sqlx::query(
        "UPDATE auth.api_tokens SET last_used_at = now() - interval '2 minutes' WHERE id = $1",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("age");
    e.bearer("GET", "/api/v1/admin/users", None, &t).await;
    assert!(used().await.expect("set") > first - chrono::Duration::seconds(1));
    let age: i64 = e
        .total("SELECT extract(epoch FROM now() - last_used_at)::bigint FROM auth.api_tokens")
        .await;
    assert!(age < 60, "refreshed after the minute passed");
    // A rejected request does not count as use.
    kit_db::sqlx::query(
        "UPDATE auth.api_tokens SET last_used_at = NULL, revoked_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("revoke");
    e.bearer("GET", "/api/v1/admin/users", None, &t).await;
    assert!(used().await.is_none());
}

#[test]
fn debug_output_redacts_token_material() {
    let created = mod_auth::ApiTokenCreated {
        id: kit_db::new_id(),
        name: "n".into(),
        prefix: "pat_AbCd".into(),
        scopes: vec!["users.view".into()],
        created_at: chrono::Utc::now(),
        expires_at: chrono::Utc::now(),
        token: "pat_AbCdSECRETSECRETSECRET".into(),
    };
    let req = mod_auth::ApiTokenCreate {
        name: "SECRETNAME".into(),
        scopes: vec!["users.view".into()],
        expires_in_days: None,
        code: "123456".into(),
    };
    let shown = format!(
        "{created:?}{created:#?}{req:?}{:?}",
        mod_auth::TokenInfo {
            id: kit_db::new_id(),
            user_id: kit_db::new_id()
        }
    );
    assert!(!shown.contains("SECRET"), "{shown}");
    assert!(shown.contains("[redacted]"));
}

#[tokio::test]
async fn a_token_is_refused_on_signed_in_user_routes() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (_, t) = e.mint(&s, &["users.view"]).await;
    // The same owner, by session: fine. By token: scopes are the only authority.
    for path in ["/api/v1/me", "/api/v1/me/sessions"] {
        assert_eq!(
            e.call("GET", path, None, Some(&s)).await.0,
            StatusCode::OK,
            "{path}"
        );
        let (st, v, _) = e.bearer("GET", path, None, &t).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, "session_required"),
            "{path}"
        );
    }
    let (st, v, _) = e.bearer("POST", "/api/v1/auth/logout", None, &t).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "session_required"));
    // A permission route inside the scope still works.
    assert_eq!(
        e.bearer("GET", "/api/v1/admin/users", None, &t).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn identity_bound_scopes_are_not_delegable_and_dropped_if_stored() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    for p in [
        "admin.access",
        "staff.manage",
        "roles.manage",
        "users.contact.manage",
        "reseller.access",
        "training.view",
    ] {
        let (st, v, _) = e
            .call(
                "POST",
                TOKENS,
                Some(json!({"name": "a", "scopes": ["users.view", p]})),
                Some(&s),
            )
            .await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            "{p}"
        );
        let m = mod_auth::MESSAGES
            .iter()
            .find(|m| m.code == "scope_not_delegable")
            .expect("message");
        assert_eq!(v["error"]["fields"]["scopes"][0], m.fa, "{p}");
    }
    assert_eq!(e.total("SELECT count(*) FROM auth.api_tokens").await, 0);
    // Defence in depth: a row that somehow holds them loses them; with nothing else it is dead.
    let (id, t) = e.mint(&s, &["users.view"]).await;
    kit_db::sqlx::query("UPDATE auth.api_tokens SET scopes = '{users.view,admin.access,reseller.access}' WHERE id = $1")
        .bind(id)
        .execute(e.pool())
        .await
        .expect("tamper");
    assert_eq!(
        e.bearer("GET", "/api/v1/admin/users", None, &t).await.0,
        StatusCode::OK
    );
    kit_db::sqlx::query("UPDATE auth.api_tokens SET scopes = '{admin.access,reseller.access,training.view}' WHERE id = $1")
        .bind(id)
        .execute(e.pool())
        .await
        .expect("tamper");
    assert_eq!(
        e.bearer("GET", "/api/v1/admin/users", None, &t).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_stored_token_no_longer_manages_staff_or_roles() {
    let e = env().await;
    let (_, s) = e.staff_session("o@example.com", &["owner"]).await;
    let (id, t) = e.mint(&s, &["users.view"]).await;
    // A token made before these scopes were refused.
    kit_db::sqlx::query(
        "UPDATE auth.api_tokens
            SET scopes = '{users.view,staff.manage,roles.manage,users.contact.manage}' WHERE id = $1",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("old token");
    // A role the token may grant: only the missing permission stands in the way.
    e.role("viewer", &["users.view"]).await;
    let customer = e.customer("+989121112222", None).await;
    let contact = format!("/api/v1/admin/users/{customer}/contact");
    for (path, body) in [
        (
            "/api/v1/admin/staff",
            json!({"email": "evil@example.com", "password": "correct horse battery", "roles": ["viewer"]}),
        ),
        (
            "/api/v1/admin/roles",
            json!({"name": "evil", "permissions": ["users.view"]}),
        ),
        (
            contact.as_str(),
            json!({"email": "evil2@example.com", "reason": "x"}),
        ),
    ] {
        let (st, v, _) = e.bearer("POST", path, Some(body), &t).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, "permission_denied"),
            "{path}: {v}"
        );
    }
    let (st, _, _) = e.bearer("GET", "/api/v1/admin/users", None, &t).await;
    assert_eq!(st, StatusCode::OK, "the rest of the token still works");
}

#[tokio::test]
async fn the_apps_non_delegable_scopes_are_visible_and_late_builders_panic() {
    let e = env().await;
    assert!(e.auth.not_delegable("admin.access"));
    assert!(e.auth.not_delegable("reseller.access"));
    assert!(e.auth.not_delegable("training.view"));
    assert!(!e.auth.not_delegable("users.view"));
    // A setting added after the state was shared would not reach the clones: refuse loudly.
    let shared = e.auth.clone();
    let late = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        e.auth.clone().with_not_delegable(&["users.view"])
    }));
    assert!(late.is_err(), "a builder after clone must panic");
    assert!(!shared.not_delegable("users.view"));
}

#[tokio::test]
async fn a_session_that_ends_while_its_token_is_made_gets_no_token() {
    let e = &env().await;
    e.role("orders", &["orders.view"]).await;
    let (user, session) = e.staff_session("a@example.com", &["orders"]).await;
    // "Sign out everywhere" holds the user row; the request waits for it with its session still
    // open in its own view.
    let mut hold = e.pool().begin().await.expect("tx");
    kit_db::sqlx::query("SELECT 1 FROM auth.users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *hold)
        .await
        .expect("hold");
    kit_db::sqlx::query("UPDATE auth.sessions SET revoked_at = now() WHERE user_id = $1")
        .bind(user)
        .execute(&mut *hold)
        .await
        .expect("end");
    let ((st, v, _), ()) = tokio::join!(
        e.call(
            "POST",
            TOKENS,
            Some(json!({"name": "bot", "scopes": ["orders.view"]})),
            Some(&session),
        ),
        async {
            e.db.wait_for_locks(1).await;
            hold.commit().await.expect("release");
        }
    );
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNAUTHORIZED, "not_authenticated")
    );
    assert_eq!(e.total("SELECT count(*) FROM auth.api_tokens").await, 0);
}

thread_local! {
    /// Statements sqlx reported on this thread. Each test has a thread of its own.
    static STATEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct CountStatements;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountStatements {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            STATEMENTS.set(STATEMENTS.get() + 1);
        }
    }
}

/// The price of being signed in: every request pays it.
#[tokio::test]
async fn a_signed_in_request_asks_the_database_once_who_it_is() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let e = env().await;
    e.role("second", &["orders.view"]).await;
    let (_, session) = e.staff_session("o@example.com", &["owner", "second"]).await;
    let (_, token) = e.mint(&session, &["users.view"]).await;
    // For the whole process: with a subscriber of one thread, another test can switch the event off.
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(CountStatements))
        .expect("the only subscriber");
    let sent = || STATEMENTS.replace(0);
    sent();
    // No such route: what is counted is the layer alone.
    let (code, ..) = e.call("GET", "/none", None, Some(&session)).await;
    assert_eq!((code, sent()), (StatusCode::NOT_FOUND, 1), "session");
    // The second time: the first use of a token also notes when that was.
    e.bearer("GET", "/none", None, &token).await;
    sent();
    e.bearer("GET", "/none", None, &token).await;
    assert_eq!(sent(), 1, "token");
}
