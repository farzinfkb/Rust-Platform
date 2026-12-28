//! Admin API: customers, staff, roles, anti-escalation rules and the audit trail.
//!
//! Fixtures are inserted with SQL (fast, no password hashing); staff creation through the API is
//! then checked end to end with the real password + TOTP sign-in.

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
use ports::audit::{AuditFilter, AuditSource as _};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CSRF: &str = "csrf-test-token";
const PASSWORD: &str = "correct horse battery";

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
    auth: Auth,
    app: Router,
}

async fn env() -> Env {
    env_with(None).await
}

/// The same app with a KYC port wired.
async fn env_with(kyc: Option<Arc<dyn ports::kyc::KycPort>>) -> Env {
    env_build(kyc, None).await
}

/// Media stand-in for the list: a public URL for every id in `ready`.
#[derive(Default)]
struct FakeMedia {
    ready: std::sync::Mutex<Vec<Uuid>>,
    /// Sizes of the `public_urls` calls (one batched call per page).
    calls: std::sync::Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl ports::media::MediaLookupPort for FakeMedia {
    async fn attachable(
        &self,
        _c: &mut ports::PgConnection,
        _o: Uuid,
        _p: &str,
        _i: &[Uuid],
    ) -> Result<Vec<Uuid>, ports::PortError> {
        Ok(Vec::new())
    }
    async fn ready_of_purpose(
        &self,
        _c: &mut ports::PgConnection,
        _p: &str,
        _i: Uuid,
    ) -> Result<bool, ports::PortError> {
        Ok(false)
    }
    async fn public_urls(
        &self,
        _c: &mut ports::PgConnection,
        ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>, ports::PortError> {
        self.calls.lock().expect("calls").push(ids.len());
        let ready = self.ready.lock().expect("ready");
        Ok(ids
            .iter()
            .filter(|i| ready.contains(i))
            .map(|i| (*i, format!("https://cdn.test/{i}.png")))
            .collect())
    }
}

async fn env_build(
    kyc: Option<Arc<dyn ports::kyc::KycPort>>,
    media: Option<Arc<FakeMedia>>,
) -> Env {
    let db = source_roles::test_db().await;
    kit_jobs::migrate(db.db().pool()).await.expect("kit_jobs");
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
    let mut auth = Auth::new(db.db().clone(), cfg, Arc::new(MemorySender::default()))
        .expect("auth")
        .with_permission_descriptions(&[("reseller.access", "Open the reseller area")]);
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
    Env { db, auth, app }
}

impl Env {
    fn pool(&self) -> &kit_db::sqlx::PgPool {
        self.db.db().pool()
    }

    /// One request; `session` is a raw session token (cookie), CSRF is always satisfied.
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        session: Option<&str>,
    ) -> (StatusCode, Value, HeaderMap) {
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

    /// Real sign-in (password, then TOTP from `uri`); the session token when it works.
    async fn login(&self, email: &str, password: &str, uri: &str) -> Option<String> {
        kit_db::sqlx::query("DELETE FROM auth.rate_limits")
            .execute(self.pool())
            .await
            .expect("limits");
        // A code is single use per 30 s step; start every sign-in from a clean slate.
        kit_db::sqlx::query("UPDATE auth.staff_credentials SET totp_last_step = 0")
            .execute(self.pool())
            .await
            .expect("step");
        let (st, ch, _) = self
            .call(
                "POST",
                "/api/v1/auth/staff/login",
                Some(json!({"email": email, "password": password})),
                None,
            )
            .await;
        if st != StatusCode::OK {
            return None;
        }
        let (st, _, headers) = self
            .call(
                "POST",
                "/api/v1/auth/staff/totp",
                Some(json!({"challenge": ch["challenge"], "code": totp_now(uri)})),
                None,
            )
            .await;
        if st != StatusCode::OK {
            return None;
        }
        headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|c| c.strip_prefix("sessionid="))
            .and_then(|c| c.split(';').next())
            .map(str::to_owned)
    }
}

fn totp_now(uri: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let b32 = uri
        .split("secret=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .expect("secret");
    let (mut bits, mut buf, mut secret) = (0u32, 0u32, Vec::new());
    for ch in b32.bytes() {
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
    let step = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_secs()
        / 30;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let o = (h[19] & 0xf) as usize;
    let n = (u32::from(h[o] & 0x7f) << 24)
        | (u32::from(h[o + 1]) << 16)
        | (u32::from(h[o + 2]) << 8)
        | u32::from(h[o + 3]);
    format!("{:06}", n % 1_000_000)
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

/// Walks the JSON and fails on any key that could carry a secret.
fn assert_no_secrets(v: &Value) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                let k = k.to_ascii_lowercase();
                assert!(
                    ![
                        "password",
                        "hash",
                        "sealed",
                        "secret",
                        "token",
                        "otpauth",
                        "code_hash"
                    ]
                    .iter()
                    .any(|bad| k.contains(bad)),
                    "secret-looking key {k}"
                );
                assert_no_secrets(v);
            }
        }
        Value::Array(a) => a.iter().for_each(assert_no_secrets),
        Value::String(s) => assert!(!s.contains("$argon2"), "password hash in a value"),
        _ => {}
    }
}

fn ids(v: &Value) -> Vec<String> {
    v["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["id"].as_str().expect("id").to_owned())
        .collect()
}

async fn owner(e: &Env, email: &str) -> (Uuid, String) {
    e.staff_session(email, &["owner"]).await
}

// ---- customers ---------------------------------------------------------------------------

#[tokio::test]
async fn customers_list_shows_avatar_url_only_when_there_is_one() {
    let media = Arc::new(FakeMedia::default());
    let e = &env_build(None, Some(media.clone())).await;
    e.role("viewer", &["users.view"]).await;
    let (_, vt) = e.staff_session("viewer@example.com", &["viewer"]).await;
    let with = e.customer("+989121234567", Some("With")).await;
    let gone = e.customer("+989121234568", Some("Gone")).await;
    let none = e.customer("+989121234569", Some("None")).await;
    let (pic, dead) = (kit_db::new_id(), kit_db::new_id());
    media.ready.lock().expect("ready").push(pic);
    for (user, avatar) in [(with, pic), (gone, dead)] {
        kit_db::sqlx::query("UPDATE auth.users SET avatar_media_id = $2 WHERE id = $1")
            .bind(user)
            .bind(avatar)
            .execute(e.pool())
            .await
            .expect("avatar");
    }
    let (st, v, _) = e.call("GET", "/api/v1/admin/users", None, Some(&vt)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let row = |id: Uuid| {
        v["results"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|r| r["id"] == id.to_string())
            .cloned()
            .expect("row")
    };
    assert_eq!(
        row(with)["avatar_url"],
        format!("https://cdn.test/{pic}.png")
    );
    // Deleted upload or no avatar: the key is absent, not null.
    assert!(row(gone).get("avatar_url").is_none());
    assert!(row(none).get("avatar_url").is_none());
    // One batched lookup for the whole page (two avatar ids), none to resolve for nobody.
    assert_eq!(*media.calls.lock().expect("calls"), vec![2]);

    // Without a media port the key is absent too, and the list still works.
    let plain = &env().await;
    plain.role("viewer", &["users.view"]).await;
    let (_, vt2) = plain.staff_session("viewer@example.com", &["viewer"]).await;
    let u = plain.customer("+989121234567", Some("X")).await;
    kit_db::sqlx::query("UPDATE auth.users SET avatar_media_id = $2 WHERE id = $1")
        .bind(u)
        .bind(pic)
        .execute(plain.pool())
        .await
        .expect("avatar");
    let (st, v, _) = plain
        .call("GET", "/api/v1/admin/users", None, Some(&vt2))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        v["results"]
            .as_array()
            .expect("rows")
            .iter()
            .all(|r| r.get("avatar_url").is_none())
    );
}

#[tokio::test]
async fn customers_list_search_detail_and_no_secrets() {
    let e = &env().await;
    e.role("viewer", &["users.view"]).await;
    let (_, vt) = e.staff_session("viewer@example.com", &["viewer"]).await;
    let sara = e.customer("+989121234567", Some("Sara Karimi")).await;
    let bob = e.customer("+989351112233", None).await;
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value) VALUES ($1, $2, 'email', 'sara@example.com')",
    )
    .bind(kit_db::new_id())
    .bind(sara)
    .execute(e.pool())
    .await
    .expect("email");
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, 'telegram', '777', now())",
    )
    .bind(kit_db::new_id())
    .bind(sara)
    .execute(e.pool())
    .await
    .expect("telegram");

    let get = |q: &str| {
        let path = format!("/api/v1/admin/users{q}");
        let vt = vt.clone();
        async move { e.call("GET", &path, None, Some(&vt)).await }
    };
    let (st, v, _) = get("").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["count"], 3);
    assert_no_secrets(&v);
    let sara_row = v["results"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["id"] == sara.to_string())
        .expect("sara");
    // Contact data is shown as stored, for support.
    assert_eq!(sara_row["phone"], "+989121234567");
    assert_eq!(sara_row["email"], "sara@example.com");
    assert_eq!(sara_row["roles"], json!(["customer"]));
    assert_eq!(sara_row["is_staff"], false);

    for (q, want) in [
        ("?search=09121234567", vec![sara]),
        ("?search=%2B98935", vec![bob]),
        ("?search=KARIMI", vec![sara]),
        ("?search=sara@exam", vec![sara]),
        ("?search=kar%20sar", vec![sara]),
        ("?search=4567", vec![sara]),
        ("?search=sara&status=blocked", vec![]),
        ("?search=sara&staff=true", vec![]),
        ("?search=09999999999", vec![]),
        ("?search=%25", vec![]),
        ("?status=blocked", vec![]),
    ] {
        let (st, v, _) = get(q).await;
        assert_eq!(st, StatusCode::OK, "{q}: {v}");
        let want: Vec<String> = want.iter().map(Uuid::to_string).collect();
        assert_eq!(ids(&v), want, "{q}");
    }
    let (_, v, _) = get(&format!("?search={sara}")).await;
    assert_eq!(ids(&v), vec![sara.to_string()]);
    let (_, v, _) = get("?staff=true").await;
    assert_eq!(v["count"], 1);
    let (_, v, _) = get("?staff=false").await;
    assert_eq!(v["count"], 2);
    let (_, v, _) = get("?page_size=2").await;
    assert_eq!(
        (v["results"].as_array().map(Vec::len), v["count"].as_i64()),
        (Some(2), Some(3))
    );
    assert_eq!(get("?page=2").await.0, StatusCode::NOT_FOUND);
    let (st, v, _) = get("?status=weird").await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );

    // Detail: identities as kind + verified + created; provider ids carry no value.
    let (st, d, _) = e
        .call(
            "GET",
            &format!("/api/v1/admin/users/{sara}"),
            None,
            Some(&vt),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{d}");
    assert_no_secrets(&d);
    assert_eq!(d["last_seen_at"], Value::Null);
    let idents = d["identities"].as_array().expect("identities");
    assert_eq!(idents.len(), 3);
    let by = |k: &str| idents.iter().find(|i| i["kind"] == k).expect("kind");
    assert_eq!(
        (
            by("phone")["verified"].clone(),
            by("phone")["value"].clone()
        ),
        (json!(true), json!("+989121234567"))
    );
    assert_eq!(by("email")["verified"], false);
    assert_eq!(by("telegram")["value"], Value::Null);
    assert!(by("phone")["created_at"].is_string());
    e.session(sara, "customer").await;
    let (_, d, _) = e
        .call(
            "GET",
            &format!("/api/v1/admin/users/{sara}"),
            None,
            Some(&vt),
        )
        .await;
    assert!(d["last_seen_at"].is_string());
    for bad in [Uuid::nil().to_string(), "not-a-uuid".to_owned()] {
        let (st, _, _) = e
            .call(
                "GET",
                &format!("/api/v1/admin/users/{bad}"),
                None,
                Some(&vt),
            )
            .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn customer_actions_block_unblock_and_end_sessions() {
    let e = &env().await;
    e.role("users_admin", &["users.view", "users.manage"]).await;
    let (admin, at) = e.staff_session("admin@example.com", &["users_admin"]).await;
    let c = e.customer("+989121234567", Some("C")).await;
    let (t1, t2) = (
        e.session(c, "customer").await,
        e.session(c, "customer").await,
    );
    let me = |t: String| async move { e.call("GET", "/api/v1/me", None, Some(&t)).await.0 };
    assert_eq!(me(t1.clone()).await, StatusCode::OK);

    let block = format!("/api/v1/admin/users/{c}/block");
    let (st, _, _) = e.call("POST", &block, None, Some(&at)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    // Sessions end in the same transaction: both die at once.
    assert_eq!(me(t1.clone()).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me(t2.clone()).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
            c
        )
        .await,
        0
    );
    let (_, d, _) = e
        .call("GET", &format!("/api/v1/admin/users/{c}"), None, Some(&at))
        .await;
    assert_eq!(d["status"], "blocked");
    assert_eq!(e.audits("user.block", c).await, 1);
    let (who, n): (Uuid, String) = kit_db::sqlx::query_as(
        "SELECT actor_id, detail->>'sessions_revoked' FROM auth.admin_audit WHERE action = 'user.block'",
    )
    .fetch_one(e.pool())
    .await
    .expect("audit row");
    assert_eq!((who, n.as_str()), (admin, "2"));
    // Idempotent: no second audit row.
    assert_eq!(
        e.call("POST", &block, None, Some(&at)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(e.audits("user.block", c).await, 1);

    let unblock = format!("/api/v1/admin/users/{c}/unblock");
    assert_eq!(
        e.call("POST", &unblock, None, Some(&at)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(e.audits("user.unblock", c).await, 1);
    assert_eq!(
        me(t1).await,
        StatusCode::UNAUTHORIZED,
        "old sessions stay ended"
    );
    let fresh = e.session(c, "customer").await;
    assert_eq!(me(fresh).await, StatusCode::OK);

    // End sessions on demand.
    e.session(c, "customer").await;
    kit_db::sqlx::raw_sql(kit_db::sqlx::AssertSqlSafe(format!(
        "INSERT INTO auth.identities (id, user_id, kind, value)
         VALUES (gen_random_uuid(), '{c}', 'telegram', '555001');
         INSERT INTO auth.telegram_logins (id, token_hash, browser_hash, telegram_id, status, expires_at)
         VALUES (gen_random_uuid(), 'a', 'a', 555001, 'confirmed', now() + interval '5 minutes'),
                (gen_random_uuid(), 'b', 'b', 555002, 'confirmed', now() + interval '5 minutes')"
    )))
    .execute(e.pool())
    .await
    .expect("telegram sign-ins");
    let path = format!("/api/v1/admin/users/{c}/sessions/revoke");
    let (st, v, _) = e.call("POST", &path, None, Some(&at)).await;
    assert_eq!((st, v["revoked"].as_u64()), (StatusCode::OK, Some(2)));
    let left: Vec<i64> = kit_db::sqlx::query_scalar("SELECT telegram_id FROM auth.telegram_logins")
        .fetch_all(e.pool())
        .await
        .expect("left");
    assert_eq!(
        left,
        [555_002],
        "a confirmed sign-in would open a new session"
    );
    assert_eq!(e.audits("user.sessions_revoke", c).await, 1);
    // `revoke-all` is the same action under the name the session screens use; also audited.
    let live = e.session(c, "customer").await;
    assert_eq!(me(live.clone()).await, StatusCode::OK);
    let all = format!("/api/v1/admin/users/{c}/sessions/revoke-all");
    let (st, v, _) = e.call("POST", &all, None, Some(&at)).await;
    assert_eq!((st, v["revoked"].as_u64()), (StatusCode::OK, Some(1)));
    assert_eq!(me(live).await, StatusCode::UNAUTHORIZED);
    assert_eq!(e.audits("user.sessions_revoke", c).await, 2);
    // A caller with only users.view cannot end sessions.
    e.role("viewer_only", &["users.view"]).await;
    let (_, vo) = e.staff_session("vo@example.com", &["viewer_only"]).await;
    let (st, v, _) = e.call("POST", &all, None, Some(&vo)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    assert_eq!(e.audits("user.sessions_revoke", c).await, 2);

    // Self-actions are refused.
    for p in ["block", "sessions/revoke", "sessions/revoke-all"] {
        let (st, v, _) = e
            .call(
                "POST",
                &format!("/api/v1/admin/users/{admin}/{p}"),
                None,
                Some(&at),
            )
            .await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, "self_action_denied"),
            "{p}"
        );
    }
    // Unknown and deleted accounts.
    let (st, _, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/users/{}/block", Uuid::nil()),
            None,
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    kit_db::sqlx::query("UPDATE auth.users SET status = 'deleted' WHERE id = $1")
        .bind(c)
        .execute(e.pool())
        .await
        .expect("delete");
    let (st, v, _) = e.call("POST", &block, None, Some(&at)).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "invalid_state"));
}

// ---- bulk customer edits ------------------------------------------------

const BULK: &str = "/api/v1/admin/customers/bulk";

fn bulk_item(v: &Value, id: Uuid) -> (String, Option<String>) {
    let r = v["results"]
        .as_array()
        .expect("results")
        .iter()
        .find(|r| r["id"] == json!(id))
        .expect("item");
    (
        r["status"].as_str().expect("status").to_owned(),
        r["code"].as_str().map(str::to_owned),
    )
}

#[tokio::test]
async fn bulk_block_and_unblock_report_each_account_and_audit_the_changed_ones() {
    let e = &env().await;
    e.role("users_admin", &["users.view", "users.manage"]).await;
    let (admin, at) = e.staff_session("admin@example.com", &["users_admin"]).await;
    let c1 = e.customer("+989121110001", Some("Alpha Person")).await;
    let c2 = e.customer("+989121110002", Some("Beta Person")).await;
    let c3 = e.customer("+989121110003", None).await;
    let deleted = e.customer("+989121110004", None).await;
    kit_db::sqlx::query("UPDATE auth.users SET status = 'deleted' WHERE id = $1")
        .bind(deleted)
        .execute(e.pool())
        .await
        .expect("delete");
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(c3)
        .execute(e.pool())
        .await
        .expect("pre-block");
    let staff = e.staff("support@example.com", &["support"]).await;
    let (t1a, t1b) = (
        e.session(c1, "customer").await,
        e.session(c1, "customer").await,
    );
    let t2 = e.session(c2, "customer").await;
    let _ = e.session(staff, "staff").await;
    let missing = Uuid::now_v7();
    let me = |t: String| async move { e.call("GET", "/api/v1/me", None, Some(&t)).await.0 };
    assert_eq!(me(t1a.clone()).await, StatusCode::OK);

    let ids = [c1, c2, c3, deleted, staff, admin, missing];
    let (st, v, _) = e
        .call(
            "POST",
            BULK,
            Some(json!({"ids": ids, "action": "block", "reason": " spam wave "})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // Request order is kept.
    assert_eq!(
        v["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|r| r["id"].as_str().expect("id").to_owned())
            .collect::<Vec<_>>(),
        ids.iter().map(ToString::to_string).collect::<Vec<_>>()
    );
    let item = |id| bulk_item(&v, id);
    assert_eq!(item(c1), ("ok".into(), None));
    assert_eq!(item(c2), ("ok".into(), None));
    assert_eq!(item(c3), ("unchanged".into(), None));
    assert_eq!(
        item(deleted),
        ("invalid".into(), Some("invalid_state".into()))
    );
    assert_eq!(
        item(staff),
        ("invalid".into(), Some("staff_account_protected".into()))
    );
    assert_eq!(
        item(admin),
        ("invalid".into(), Some("self_action_denied".into()))
    );
    assert_eq!(item(missing), ("not_found".into(), None));

    // Sessions end exactly as the single block does.
    for t in [t1a, t1b, t2] {
        assert_eq!(me(t).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
            c1
        )
        .await,
        0
    );
    // The staff account and the caller are untouched.
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.users WHERE id = $1 AND status = 'active'",
            staff
        )
        .await,
        1
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
            staff
        )
        .await,
        1
    );
    // Audit: one `user.block` row per changed account, none for the rest.
    for (id, n) in [
        (c1, 1),
        (c2, 1),
        (c3, 0),
        (deleted, 0),
        (staff, 0),
        (admin, 0),
    ] {
        assert_eq!(e.audits("user.block", id).await, n, "{id}");
    }
    let (who, sessions, reason): (Uuid, String, String) = kit_db::sqlx::query_as(
        "SELECT actor_id, detail->>'sessions_revoked', detail->>'reason'
           FROM auth.admin_audit WHERE action = 'user.block' AND target_id = $1",
    )
    .bind(c1)
    .fetch_one(e.pool())
    .await
    .expect("audit");
    assert_eq!(
        (who, sessions.as_str(), reason.as_str()),
        (admin, "2", "spam wave")
    );
    // No name, phone or e-mail in any audit row, nor in the answer.
    let all = e
        .total("SELECT count(*) FROM auth.admin_audit WHERE detail::text ~* '(Alpha|Beta|\\+98912|example\\.com)'")
        .await;
    assert_eq!(all, 0);
    let text = v.to_string();
    assert!(!text.contains("+98912") && !text.contains("Alpha"));

    // Again: everything already blocked is unchanged, nothing new is written.
    let (_, v2, _) = e
        .call(
            "POST",
            BULK,
            Some(json!({"ids": [c1, c2], "action": "block"})),
            Some(&at),
        )
        .await;
    assert_eq!(bulk_item(&v2, c1).0, "unchanged");
    assert_eq!(e.audits("user.block", c1).await, 1);

    // Unblock.
    let (st, v3, _) = e
        .call(
            "POST",
            BULK,
            Some(json!({"ids": [c1, c2, c3, staff, missing], "action": "unblock"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v3}");
    assert_eq!(bulk_item(&v3, c1).0, "ok");
    assert_eq!(bulk_item(&v3, c2).0, "ok");
    assert_eq!(bulk_item(&v3, c3).0, "ok");
    assert_eq!(
        bulk_item(&v3, staff),
        ("invalid".into(), Some("staff_account_protected".into()))
    );
    assert_eq!(bulk_item(&v3, missing).0, "not_found");
    assert_eq!(
        e.total("SELECT count(*) FROM auth.admin_audit WHERE action = 'user.unblock'")
            .await,
        3
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.users WHERE id = $1 AND status = 'active'",
            c1
        )
        .await,
        1
    );
    // Old sessions stay ended after unblock.
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
            c1
        )
        .await,
        0
    );
}

#[tokio::test]
async fn bulk_staff_are_never_changed_even_by_an_owner() {
    let e = &env().await;
    let (_, top) = owner(e, "top@example.com").await;
    let other = e.staff("other@example.com", &["support"]).await;
    let (st, v, _) = e
        .call(
            "POST",
            BULK,
            Some(json!({"ids": [other], "action": "block"})),
            Some(&top),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        bulk_item(&v, other),
        ("invalid".into(), Some("staff_account_protected".into()))
    );
    assert_eq!(e.total("SELECT count(*) FROM auth.admin_audit").await, 0);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.users WHERE id = $1 AND status = 'active'",
            other
        )
        .await,
        1
    );
}

#[tokio::test]
async fn bulk_checks_ids_reason_and_action_before_touching_anything() {
    let e = &env().await;
    e.role("users_admin", &["users.manage"]).await;
    let (_, at) = e.staff_session("admin@example.com", &["users_admin"]).await;
    let c = e.customer("+989121110001", None).await;
    let many: Vec<Uuid> = (0..101).map(|_| Uuid::now_v7()).collect();
    let hundred: Vec<Uuid> = many[..100].to_vec();
    let bad = [
        (json!({"ids": [], "action": "block"}), "ids"),
        (json!({"ids": many, "action": "block"}), "ids"),
        (json!({"ids": [c, c], "action": "block"}), "ids"),
        (
            json!({"ids": [c], "action": "block", "reason": "x".repeat(501)}),
            "reason",
        ),
        (
            json!({"ids": [c], "action": "unblock", "reason": "why"}),
            "reason",
        ),
    ];
    for (body, field) in bad {
        let (st, v, _) = e.call("POST", BULK, Some(body.clone()), Some(&at)).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            "{v}"
        );
        assert!(v["error"]["fields"].get(field).is_some(), "{field}: {v}");
    }
    for body in [
        json!({"ids": [c], "action": "delete"}),
        json!({"ids": [c], "action": "wallet"}),
        json!({"ids": [c]}),
        json!({"action": "block"}),
        json!({"ids": ["nope"], "action": "block"}),
    ] {
        let (st, _, _) = e.call("POST", BULK, Some(body), Some(&at)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.users WHERE id = $1 AND status = 'active'",
            c
        )
        .await,
        1
    );
    assert_eq!(e.total("SELECT count(*) FROM auth.admin_audit").await, 0);
    // Exactly 100 is fine.
    let (st, v, _) = e
        .call(
            "POST",
            BULK,
            Some(json!({"ids": hundred, "action": "block"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["results"].as_array().expect("results").len(), 100);
}

#[tokio::test]
async fn bulk_needs_users_manage_before_anything_runs() {
    let e = &env().await;
    e.role("viewer_only", &["users.view"]).await;
    e.role("tickets_only", &["tickets.view", "admin.access"])
        .await;
    let (_, vo) = e.staff_session("vo@example.com", &["viewer_only"]).await;
    let (_, to) = e.staff_session("to@example.com", &["tickets_only"]).await;
    let c = e.customer("+989121110001", None).await;
    let ct = e.session(c, "customer").await;
    for action in ["block", "unblock"] {
        let body = json!({"ids": [c], "action": action});
        assert_eq!(
            e.call("POST", BULK, Some(body.clone()), None).await.0,
            StatusCode::UNAUTHORIZED
        );
        for t in [&vo, &to, &ct] {
            let (st, v, _) = e.call("POST", BULK, Some(body.clone()), Some(t)).await;
            assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
        }
    }
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.users WHERE id = $1 AND status = 'active'",
            c
        )
        .await,
        1
    );
    assert_eq!(e.total("SELECT count(*) FROM auth.admin_audit").await, 0);
}

#[tokio::test]
async fn staff_targets_through_the_customer_endpoints_need_staff_manage_and_matching_permissions() {
    let e = &env().await;
    e.role("users_admin", &["users.view", "users.manage"]).await;
    e.role(
        "users_staff_admin",
        &["users.manage", "staff.manage", "admin.access"],
    )
    .await;
    let (_, plain) = e.staff_session("plain@example.com", &["users_admin"]).await;
    let (_, mid) = e
        .staff_session("mid@example.com", &["users_staff_admin"])
        .await;
    let (_, top) = owner(e, "top@example.com").await;
    let support = e.staff("support@example.com", &["support"]).await;
    let _ = e.session(support, "staff").await;
    let path = format!("/api/v1/admin/users/{support}/block");

    // users.manage alone is not enough for a staff account.
    let (st, v, _) = e.call("POST", &path, None, Some(&plain)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    // staff.manage without the staff member's own permissions (tickets.*, orders.view...) is not either.
    let (st, v, _) = e.call("POST", &path, None, Some(&mid)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/users/{support}/sessions/revoke"),
            None,
            Some(&mid),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    assert_eq!(
        e.call("POST", &path, None, Some(&top)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(e.audits("user.block", support).await, 1);
}

#[tokio::test]
async fn user_sessions_list_live_sessions_without_token_material() {
    let e = &env().await;
    e.role("viewer", &["users.view"]).await;
    e.role("manager", &["users.manage"]).await;
    e.role("viewer_staff", &["users.view", "staff.manage"])
        .await;
    let (_, vt) = e.staff_session("viewer@example.com", &["viewer"]).await;
    let (_, mt) = e.staff_session("manager@example.com", &["manager"]).await;
    let (_, vs) = e.staff_session("vs@example.com", &["viewer_staff"]).await;
    let (_, top) = owner(e, "top@example.com").await;
    let c = e.customer("+989121234567", Some("C")).await;
    let long_agent = "A".repeat(300);
    let live1 = e.session(c, "customer").await;
    let live2 = e.session(c, "customer").await;
    let revoked = e.session(c, "customer").await;
    let expired = e.session(c, "customer").await;
    for (tok, sql) in [
        (
            &live1,
            "UPDATE auth.sessions SET user_agent = 'Mozilla/5.0 test', created_at = now() - interval '2 hours' WHERE token_hash = $1",
        ),
        (
            &live2,
            "UPDATE auth.sessions SET user_agent = $2 WHERE token_hash = $1",
        ),
        (
            &revoked,
            "UPDATE auth.sessions SET revoked_at = now() WHERE token_hash = $1",
        ),
        (
            &expired,
            "UPDATE auth.sessions SET expires_at = now() - interval '1 minute' WHERE token_hash = $1",
        ),
    ] {
        let q = kit_db::sqlx::query(sql).bind(Sha256::digest(tok.as_bytes()).to_vec());
        let q = if sql.contains("$2") {
            q.bind(long_agent.clone())
        } else {
            q
        };
        q.execute(e.pool()).await.expect("update session");
    }
    kit_db::sqlx::query(
        "UPDATE auth.sessions SET ip_prefix = '203.0.113.0/24' WHERE token_hash = $1",
    )
    .bind(Sha256::digest(live1.as_bytes()).to_vec())
    .execute(e.pool())
    .await
    .expect("set prefix");
    let path = format!("/api/v1/admin/users/{c}/sessions");
    let (st, v, _) = e.call("GET", &path, None, Some(&vt)).await;
    assert_eq!(st, StatusCode::OK);
    assert_no_secrets(&v);
    let raw = v.to_string();
    for t in [&live1, &live2, &revoked, &expired] {
        assert!(!raw.contains(t.as_str()), "token in body");
    }
    assert_eq!(v["count"], 2);
    let rows = v["results"].as_array().expect("results");
    assert_eq!(rows.len(), 2, "revoked and expired sessions are excluded");
    // Newest first: live2 (now) before live1 (two hours ago).
    assert_eq!(rows[0]["user_agent"].as_str().map(str::len), Some(200));
    assert_eq!(rows[1]["user_agent"], "Mozilla/5.0 test");
    for r in rows {
        let mut keys: Vec<&str> = r
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "created_at",
                "device",
                "expires_at",
                "id",
                "ip",
                "last_seen_at",
                "staff",
                "user_agent"
            ]
        );
        assert_eq!(r["staff"], false);
    }
    // Only the masked network is ever shown; the device is a family label.
    assert_eq!(rows[1]["ip"], "203.0.113.0/24");
    assert_eq!(rows[0]["ip"], Value::Null);
    assert_eq!(rows[1]["device"], "Unknown device");

    // Permission checks: users.manage alone cannot view; unknown user is 404; no session is 401.
    let (st, v, _) = e.call("GET", &path, None, Some(&mt)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    let nil = format!("/api/v1/admin/users/{}/sessions", Uuid::nil());
    assert_eq!(
        e.call("GET", &nil, None, Some(&vt)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call("GET", &path, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );

    // A staff target needs staff.manage too, and the target's permissions.
    let support = e.staff("support@example.com", &["support"]).await;
    e.session(support, "staff").await;
    let sp = format!("/api/v1/admin/users/{support}/sessions");
    let (st, v, _) = e.call("GET", &sp, None, Some(&vt)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    let (st, v, _) = e.call("GET", &sp, None, Some(&vs)).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e.call("GET", &sp, None, Some(&top)).await;
    assert_eq!(st, StatusCode::OK);
    assert_no_secrets(&v);
    assert_eq!(v["results"][0]["staff"], true);
}

#[tokio::test]
async fn block_takes_an_optional_reason_shown_while_blocked() {
    let e = &env().await;
    e.role("users_admin", &["users.view", "users.manage"]).await;
    let (_, at) = e.staff_session("admin@example.com", &["users_admin"]).await;
    let detail = |c: Uuid| {
        let at = at.clone();
        async move {
            e.call("GET", &format!("/api/v1/admin/users/{c}"), None, Some(&at))
                .await
                .1
        }
    };
    let audit_reason = |c: Uuid| async move {
        let r: Option<String> = kit_db::sqlx::query_scalar(
            "SELECT detail->>'reason' FROM auth.admin_audit
              WHERE action = 'user.block' AND target_id = $1 ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(c)
        .fetch_one(e.pool())
        .await
        .expect("audit");
        r
    };

    // With a reason: trimmed, stored in the audit detail, shown while blocked, gone after unblock.
    let c = e.customer("+989121234567", None).await;
    let block = format!("/api/v1/admin/users/{c}/block");
    let (st, _, _) = e
        .call(
            "POST",
            &block,
            Some(json!({"reason": "  chargeback fraud  "})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(audit_reason(c).await.as_deref(), Some("chargeback fraud"));
    let d = detail(c).await;
    assert_eq!(d["status"], "blocked");
    assert_eq!(d["blocked_reason"], "chargeback fraud");
    let unblock = format!("/api/v1/admin/users/{c}/unblock");
    assert_eq!(
        e.call("POST", &unblock, None, Some(&at)).await.0,
        StatusCode::NO_CONTENT
    );
    let d = detail(c).await;
    assert_eq!(d["status"], "active");
    assert!(
        d.get("blocked_reason").is_none(),
        "cleared after unblock: {d}"
    );

    // Blocked again without a reason: the old reason does not come back.
    assert_eq!(
        e.call("POST", &block, None, Some(&at)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(audit_reason(c).await, None);
    assert!(detail(c).await.get("blocked_reason").is_none());

    // No body, an empty object, null reason and a blank reason all work and store nothing.
    for (i, body) in [
        None,
        Some(json!({})),
        Some(json!({"reason": null})),
        Some(json!({"reason": "   "})),
    ]
    .into_iter()
    .enumerate()
    {
        let c = e.customer(&format!("+98912000000{i}"), None).await;
        let path = format!("/api/v1/admin/users/{c}/block");
        let (st, _, _) = e.call("POST", &path, body.clone(), Some(&at)).await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{body:?}");
        assert_eq!(audit_reason(c).await, None, "{body:?}");
        assert!(detail(c).await.get("blocked_reason").is_none());
    }

    // Exactly 500 characters pass; 501 are a validation error and change nothing.
    let c = e.customer("+989129999999", None).await;
    let path = format!("/api/v1/admin/users/{c}/block");
    let (st, v, _) = e
        .call(
            "POST",
            &path,
            Some(json!({"reason": "x".repeat(501)})),
            Some(&at),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    assert_eq!(detail(c).await["status"], "active");
    assert_eq!(e.audits("user.block", c).await, 0);
    let (st, _, _) = e
        .call(
            "POST",
            &path,
            Some(json!({"reason": "x".repeat(500)})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(audit_reason(c).await.map(|r| r.len()), Some(500));
    // A malformed body is a validation error too.
    let c2 = e.customer("+989128888888", None).await;
    let (st, _, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/users/{c2}/block"),
            Some(json!("text")),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---- staff -------------------------------------------------------------------------------

#[tokio::test]
async fn staff_create_sign_in_disable_enable_and_totp_reset() {
    let e = &env().await;
    let (boss, bt) = owner(e, "boss@example.com").await;
    let create = |body: Value| {
        let bt = bt.clone();
        async move {
            e.call("POST", "/api/v1/admin/staff", Some(body), Some(&bt))
                .await
        }
    };

    let (st, v, h) = create(json!({
        "email": "New.Person@Example.com", "password": PASSWORD,
        "display_name": " New Person ", "roles": ["support"]}))
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(
        h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let id: Uuid = v["id"].as_str().expect("id").parse().expect("uuid");
    let uri = v["otpauth_uri"].as_str().expect("uri").to_owned();
    assert!(uri.starts_with("otpauth://totp/"));
    assert!(
        !v.to_string().contains(PASSWORD),
        "the password is never returned"
    );
    assert_eq!(e.audits("staff.create", id).await, 1);
    let detail: Value = kit_db::sqlx::query_scalar(
        "SELECT detail FROM auth.admin_audit WHERE action = 'staff.create'",
    )
    .fetch_one(e.pool())
    .await
    .expect("detail");
    assert_eq!(
        detail,
        json!({"roles": ["support"]}),
        "no e-mail or name in the audit"
    );

    // The new member signs in with password + TOTP and gets the role's permissions.
    let token = e
        .login("new.person@example.com", PASSWORD, &uri)
        .await
        .expect("sign-in works");
    let (st, me, _) = e.call("GET", "/api/v1/me", None, Some(&token)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["roles"], json!(["support"]));
    assert!(
        me["permissions"]
            .as_array()
            .expect("perms")
            .contains(&json!("tickets.view"))
    );

    // Listing: no secrets, last sign-in and roles shown.
    let (st, list, _) = e.call("GET", "/api/v1/admin/staff", None, Some(&bt)).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    assert_no_secrets(&list);
    assert_eq!(list["count"], 2);
    let row = list["results"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["id"] == id.to_string())
        .expect("row");
    assert_eq!(row["email"], "new.person@example.com");
    assert_eq!(row["display_name"], "New Person");
    assert_eq!(row["roles"], json!(["support"]));
    assert_eq!(
        (row["totp_enabled"].clone(), row["status"].clone()),
        (json!(true), json!("active"))
    );
    assert!(row["last_login_at"].is_string());

    // Refusals.
    let ok_body = |email: &str| json!({"email": email, "password": PASSWORD, "roles": []});
    for (body, field, want) in [
        (
            json!({"email": "x@example.com", "password": "short", "roles": []}),
            "password",
            "password_too_short",
        ),
        (
            json!({"email": "not-an-email", "password": PASSWORD, "roles": []}),
            "email",
            "email_invalid",
        ),
        (
            json!({"email": "x@example.com", "password": PASSWORD, "roles": ["nope"]}),
            "roles",
            "role_unknown",
        ),
        (
            json!({"email": "x@example.com", "password": PASSWORD, "roles": ["customer"]}),
            "roles",
            "role_unknown",
        ),
    ] {
        let (st, v, _) = create(body).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert_eq!(
            v["error"]["fields"][field].as_array().map(Vec::len),
            Some(1),
            "{want}: {v}"
        );
    }
    let (st, v, _) = create(ok_body("NEW.person@example.com")).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "email_taken"));
    let c = e.customer("+989121234567", None).await;
    kit_db::sqlx::query("INSERT INTO auth.identities (id, user_id, kind, value) VALUES ($1, $2, 'email', 'cust@example.com')")
        .bind(kit_db::new_id()).bind(c).execute(e.pool()).await.expect("email");
    let (st, v, _) = create(ok_body("cust@example.com")).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "email_taken"));

    // Disable: sessions end, sign-in is refused; enable restores it.
    let disable = format!("/api/v1/admin/staff/{id}/disable");
    assert_eq!(
        e.call("POST", &disable, None, Some(&bt)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call("GET", "/api/v1/me", None, Some(&token)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        e.login("new.person@example.com", PASSWORD, &uri)
            .await
            .is_none()
    );
    let (_, list, _) = e.call("GET", "/api/v1/admin/staff", None, Some(&bt)).await;
    assert!(
        list["results"]
            .as_array()
            .expect("rows")
            .iter()
            .any(|r| r["id"] == id.to_string() && r["status"] == "blocked")
    );
    assert_eq!(e.audits("staff.disable", id).await, 1);
    let enable = format!("/api/v1/admin/staff/{id}/enable");
    assert_eq!(
        e.call("POST", &enable, None, Some(&bt)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(e.audits("staff.enable", id).await, 1);
    assert!(
        e.login("new.person@example.com", PASSWORD, &uri)
            .await
            .is_some()
    );

    // Re-enrolment: the old authenticator and every session stop working.
    let live = e
        .login("new.person@example.com", PASSWORD, &uri)
        .await
        .expect("live");
    let reset = format!("/api/v1/admin/staff/{id}/totp/reset");
    let (st, v, h) = e.call("POST", &reset, None, Some(&bt)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let new_uri = v["otpauth_uri"].as_str().expect("uri").to_owned();
    assert_ne!(new_uri, uri);
    assert_eq!(
        e.call("GET", "/api/v1/me", None, Some(&live)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        e.login("new.person@example.com", PASSWORD, &uri)
            .await
            .is_none()
    );
    assert!(
        e.login("new.person@example.com", PASSWORD, &new_uri)
            .await
            .is_some()
    );
    assert_eq!(e.audits("staff.totp_reset", id).await, 1);
    let told = "SELECT count(*) FROM kit_jobs.jobs
                 WHERE kind = 'auth.staff_totp_reset' AND payload->>'user_id' = $1::text";
    assert_eq!(e.count(told, id).await, 1);

    // Disabling the account ends an open password reset for good, also when it is enabled again.
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET reset_hash = 'x', reset_expires_at = now() + interval '1 hour',
                reset_requested_at = now()
          WHERE user_id = $1",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("reset");
    for p in ["disable", "enable"] {
        let path = format!("/api/v1/admin/staff/{id}/{p}");
        let (st, _, _) = e.call("POST", &path, None, Some(&bt)).await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{p}");
    }
    let open = "SELECT count(*) FROM auth.staff_credentials
                 WHERE user_id = $1 AND reset_hash IS NOT NULL";
    assert_eq!(e.count(open, id).await, 0);

    // Self-actions and non-staff targets.
    for p in ["disable", "totp/reset"] {
        let (st, v, _) = e
            .call(
                "POST",
                &format!("/api/v1/admin/staff/{boss}/{p}"),
                None,
                Some(&bt),
            )
            .await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, "self_action_denied"),
            "{p}"
        );
        let (st, _, _) = e
            .call(
                "POST",
                &format!("/api/v1/admin/staff/{c}/{p}"),
                None,
                Some(&bt),
            )
            .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{p}");
    }
}

#[tokio::test]
async fn staff_managers_cannot_create_or_touch_accounts_above_them() {
    let e = &env().await;
    e.role("staff_admin", &["staff.manage", "admin.access"])
        .await;
    e.role("mini", &["admin.access"]).await;
    let (_, st_token) = e.staff_session("sm@example.com", &["staff_admin"]).await;
    let (boss, _) = owner(e, "boss@example.com").await;
    let support = e.staff("support@example.com", &["support"]).await;
    let mini = e.staff("mini@example.com", &["mini"]).await;
    let create = |roles: Value, email: &str| {
        let t = st_token.clone();
        let body = json!({"email": email, "password": PASSWORD, "roles": roles});
        async move {
            e.call("POST", "/api/v1/admin/staff", Some(body), Some(&t))
                .await
        }
    };

    // Roles beyond the creator's own permissions are refused, and nothing is created.
    for r in ["owner", "support"] {
        let (st, v, _) = create(json!([r]), "x@example.com").await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, "escalation_denied"),
            "{r}"
        );
    }
    assert_eq!(
        e.total("SELECT count(*) FROM auth.identities WHERE value = 'x@example.com'")
            .await,
        0
    );
    let (st, _, _) = create(json!(["mini"]), "x@example.com").await;
    assert_eq!(st, StatusCode::CREATED);

    // Accounts with more power than the caller cannot be disabled or re-enrolled by them.
    for (target, want) in [
        (boss, StatusCode::FORBIDDEN),
        (support, StatusCode::FORBIDDEN),
        (mini, StatusCode::NO_CONTENT),
    ] {
        let (st, v, _) = e
            .call(
                "POST",
                &format!("/api/v1/admin/staff/{target}/disable"),
                None,
                Some(&st_token),
            )
            .await;
        assert_eq!(st, want, "{v}");
        if want == StatusCode::FORBIDDEN {
            assert_eq!(code(&v), "escalation_denied");
        }
    }
    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/staff/{boss}/totp/reset"),
            None,
            Some(&st_token),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
}

#[tokio::test]
async fn the_last_all_permissions_holder_cannot_be_removed_blocked_or_disabled() {
    let e = &env().await;
    e.role("everything", KNOWN).await;
    // `c` holds every permission through a custom role, so it may act on the owner at all.
    let (_, ct) = e.staff_session("c@example.com", &["everything"]).await;
    let a = e.staff("a@example.com", &["owner"]).await;
    let steps = [
        ("POST", format!("/api/v1/admin/staff/{a}/disable")),
        ("POST", format!("/api/v1/admin/users/{a}/block")),
        ("DELETE", format!("/api/v1/admin/users/{a}/roles/owner")),
    ];
    for (m, p) in &steps {
        let (st, v, _) = e.call(m, p, None, Some(&ct)).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::CONFLICT, "last_all_permissions_holder"),
            "{m} {p}"
        );
    }
    assert_eq!(e.total("SELECT count(*) FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id WHERE r.all_perms").await, 1);

    // With a second active owner the first can go; then the second is the last.
    let b = e.staff("b@example.com", &["owner"]).await;
    let (st, _, _) = e
        .call(
            "DELETE",
            &format!("/api/v1/admin/users/{a}/roles/owner"),
            None,
            Some(&ct),
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    for (m, p) in [
        ("POST", format!("/api/v1/admin/staff/{b}/disable")),
        ("POST", format!("/api/v1/admin/users/{b}/block")),
        ("DELETE", format!("/api/v1/admin/users/{b}/roles/owner")),
    ] {
        let (st, v, _) = e.call(m, &p, None, Some(&ct)).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::CONFLICT, "last_all_permissions_holder"),
            "{m} {p}"
        );
    }
    // A blocked owner does not count as a holder.
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(b)
        .execute(e.pool())
        .await
        .expect("block");
    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/users/{a}/block"),
            None,
            Some(&ct),
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "a is no owner any more: {v}");
}

// ---- roles -------------------------------------------------------------------------------

#[tokio::test]
async fn roles_catalogue_create_update_delete_and_built_in_rules() {
    let e = &env().await;
    e.role(
        "roles_admin",
        &[
            "roles.manage",
            "orders.view",
            "tickets.view",
            "admin.access",
        ],
    )
    .await;
    let (_, rt) = e.staff_session("r@example.com", &["roles_admin"]).await;
    let (_, ot) = owner(e, "o@example.com").await;

    // Catalogue.
    let (st, p, _) = e
        .call("GET", "/api/v1/admin/permissions", None, Some(&rt))
        .await;
    assert_eq!(st, StatusCode::OK, "{p}");
    assert_eq!(p["count"], KNOWN.len());
    let uv = p["results"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["name"] == "users.view")
        .expect("users.view");
    assert_eq!(
        (uv["module"].clone(), uv["description"].is_string()),
        (json!("users"), true)
    );
    let (st, l, _) = e.call("GET", "/api/v1/admin/roles", None, Some(&rt)).await;
    assert_eq!(st, StatusCode::OK, "{l}");
    assert_no_secrets(&l);
    let role = |l: &Value, n: &str| {
        l["results"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|r| r["name"] == n)
            .expect("role")
            .clone()
    };
    let owner_role = role(&l, "owner");
    assert_eq!(
        (
            owner_role["all_permissions"].clone(),
            owner_role["built_in"].clone(),
            owner_role["member_count"].clone()
        ),
        (json!(true), json!(true), json!(1))
    );
    assert_eq!(
        owner_role["permissions"].as_array().map(Vec::len),
        Some(KNOWN.len())
    );
    assert_eq!(role(&l, "support")["built_in"], true);
    assert_eq!(role(&l, "roles_admin")["built_in"], false);
    assert_eq!(role(&l, "roles_admin")["member_count"], 1);

    // Create: a subset of the caller's permissions.
    let (st, c, h) = e.call("POST", "/api/v1/admin/roles", Some(json!({
        "name": "orders_reader", "description": "Reads orders", "permissions": ["orders.view", "orders.view"]})), Some(&rt)).await;
    assert_eq!(st, StatusCode::CREATED, "{c}");
    let rid = c["id"].as_str().expect("id").to_owned();
    assert_eq!(
        (
            c["staff"].clone(),
            c["built_in"].clone(),
            c["permissions"].clone()
        ),
        (json!(true), json!(false), json!(["orders.view"]))
    );
    assert_eq!(
        h.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/api/v1/admin/roles/{rid}").as_str())
    );
    let (st, one, _) = e
        .call(
            "GET",
            &format!("/api/v1/admin/roles/{rid}"),
            None,
            Some(&rt),
        )
        .await;
    assert_eq!(
        (st, one["name"].clone()),
        (StatusCode::OK, json!("orders_reader"))
    );

    for (body, want_st, want_code) in [
        (
            json!({"name": "orders_reader", "permissions": []}),
            StatusCode::CONFLICT,
            "role_exists",
        ),
        (
            json!({"name": "Bad Name", "permissions": []}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            json!({"name": "x", "permissions": []}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            json!({"name": "ok_name", "permissions": ["nope.read"]}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        // Held by nobody here: the caller may not hand it out.
        (
            json!({"name": "ok_name", "permissions": ["tickets.reply"]}),
            StatusCode::FORBIDDEN,
            "escalation_denied",
        ),
        (
            json!({"name": "ok_name", "permissions": ["users.manage"]}),
            StatusCode::FORBIDDEN,
            "escalation_denied",
        ),
    ] {
        let (st, v, _) = e
            .call("POST", "/api/v1/admin/roles", Some(body.clone()), Some(&rt))
            .await;
        assert_eq!((st, code(&v)), (want_st, want_code), "{body}");
        if v["error"]["fields"].get("permissions").is_some() {
            assert_eq!(
                v["error"]["fields"]["permissions"].as_array().map(Vec::len),
                Some(1)
            );
        }
    }

    // Update: rename, describe, change permissions inside the caller's own.
    let path = format!("/api/v1/admin/roles/{rid}");
    let (st, u, _) = e.call("PATCH", &path, Some(json!({"name": "orders_tickets", "description": null, "permissions": ["orders.view", "tickets.view"]})), Some(&rt)).await;
    assert_eq!(st, StatusCode::OK, "{u}");
    assert_eq!(
        (
            u["name"].clone(),
            u["description"].clone(),
            u["permissions"].clone()
        ),
        (
            json!("orders_tickets"),
            Value::Null,
            json!(["orders.view", "tickets.view"])
        )
    );
    let (st, v, _) = e
        .call(
            "PATCH",
            &path,
            Some(json!({"permissions": ["orders.view", "users.manage"]})),
            Some(&rt),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e
        .call(
            "PATCH",
            &path,
            Some(json!({"permissions": ["bogus"]})),
            Some(&rt),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    assert_eq!(
        v["error"]["fields"]["permissions"].as_array().map(Vec::len),
        Some(1)
    );
    // An unchanged patch writes no audit row.
    let before = e
        .total("SELECT count(*) FROM auth.admin_audit WHERE action = 'role.update'")
        .await;
    let (st, _, _) = e
        .call(
            "PATCH",
            &path,
            Some(json!({"name": "orders_tickets"})),
            Some(&rt),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        e.total("SELECT count(*) FROM auth.admin_audit WHERE action = 'role.update'")
            .await,
        before
    );

    // A role stronger than the caller is not theirs to edit or delete.
    e.role("big", &["orders.view", "users.manage"]).await;
    let big: Uuid = kit_db::sqlx::query_scalar("SELECT id FROM auth.roles WHERE name = 'big'")
        .fetch_one(e.pool())
        .await
        .expect("big");
    let (st, v, _) = e
        .call(
            "PATCH",
            &format!("/api/v1/admin/roles/{big}"),
            Some(json!({"permissions": []})),
            Some(&rt),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e
        .call(
            "DELETE",
            &format!("/api/v1/admin/roles/{big}"),
            None,
            Some(&rt),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));

    // Built-in roles: owner and customer are fixed; support needs a holder of every permission.
    let id_of = |n: &'static str| async move {
        kit_db::sqlx::query_scalar::<_, Uuid>(kit_db::sqlx::AssertSqlSafe(format!(
            "SELECT id FROM auth.roles WHERE name = '{n}'"
        )))
        .fetch_one(e.pool())
        .await
        .expect("id")
    };
    for n in ["owner", "customer", "reseller"] {
        let p = format!("/api/v1/admin/roles/{}", id_of(n).await);
        for who in [&rt, &ot] {
            let (st, v, _) = e
                .call("PATCH", &p, Some(json!({"description": "x"})), Some(who))
                .await;
            assert_eq!(
                (st, code(&v)),
                (StatusCode::CONFLICT, "role_immutable"),
                "{n}"
            );
        }
        let (st, v, _) = e.call("DELETE", &p, None, Some(&ot)).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::CONFLICT, "role_immutable"),
            "{n}"
        );
    }
    let support = format!("/api/v1/admin/roles/{}", id_of("support").await);
    let (st, v, _) = e
        .call(
            "PATCH",
            &support,
            Some(json!({"permissions": ["orders.view"]})),
            Some(&rt),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = e
        .call(
            "PATCH",
            &support,
            Some(json!({"name": "helpdesk"})),
            Some(&ot),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "role_immutable"));
    let (st, v, _) = e.call("DELETE", &support, None, Some(&ot)).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "role_immutable"));
    let (st, v, _) = e.call("PATCH", &support, Some(json!({"permissions": ["admin.access", "tickets.view"], "description": "Tickets only"})), Some(&ot)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["permissions"], json!(["admin.access", "tickets.view"]));

    // You cannot edit or delete a role you belong to (unless you hold every permission).
    let own = format!("/api/v1/admin/roles/{}", id_of("roles_admin").await);
    let (st, v, _) = e
        .call(
            "PATCH",
            &own,
            Some(json!({"permissions": ["roles.manage"]})),
            Some(&rt),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "self_action_denied")
    );
    let (st, v, _) = e
        .call(
            "PATCH",
            &own,
            Some(json!({"description": "mine"})),
            Some(&rt),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "self_action_denied")
    );

    // Delete: only custom roles without members.
    let (st, v, _) = e.call("DELETE", &own, None, Some(&rt)).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "self_action_denied")
    );
    let member = e.staff("m@example.com", &[]).await;
    e.give(member, "orders_tickets").await;
    let (st, v, _) = e.call("DELETE", &path, None, Some(&rt)).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "role_in_use"));
    kit_db::sqlx::query("DELETE FROM auth.user_roles WHERE user_id = $1")
        .bind(member)
        .execute(e.pool())
        .await
        .expect("unassign");
    assert_eq!(
        e.call("DELETE", &path, None, Some(&rt)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        e.call("GET", &path, None, Some(&rt)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call("DELETE", &path, None, Some(&rt)).await.0,
        StatusCode::NOT_FOUND
    );

    // Audit: names only, filterable, paged.
    let (st, a, _) = e
        .call(
            "GET",
            "/api/v1/admin/audit/auth?action=role.update",
            None,
            Some(&rt),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{a}");
    assert_eq!(a["count"], 2, "{a}");
    assert_no_secrets(&a);
    let first = &a["results"][1]["detail"];
    assert_eq!(first["name_before"], "orders_reader");
    assert_eq!(first["name_after"], "orders_tickets");
    assert_eq!(
        first["permissions_after"],
        json!(["orders.view", "tickets.view"])
    );
    let (_, all, _) = e
        .call(
            "GET",
            "/api/v1/admin/audit/auth?page_size=2",
            None,
            Some(&rt),
        )
        .await;
    assert_eq!(all["results"].as_array().map(Vec::len), Some(2));
    assert!(all["count"].as_i64().expect("count") >= 4);
    assert_eq!(
        e.call("GET", "/api/v1/admin/audit/auth?page=99", None, Some(&rt))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn granting_and_revoking_roles_follows_the_anti_escalation_rules() {
    let e = &env().await;
    e.role(
        "roles_admin",
        &[
            "roles.manage",
            "orders.view",
            "tickets.view",
            "admin.access",
        ],
    )
    .await;
    e.role("orders_role", &["orders.view"]).await;
    e.role("tickets_role", &["orders.view", "tickets.view"])
        .await;
    e.role("users_role", &["users.manage"]).await;
    let (r, rt) = e.staff_session("r@example.com", &["roles_admin"]).await;
    let (_, ot) = owner(e, "o@example.com").await;
    let (s, st_token) = e.staff_session("s@example.com", &[]).await;
    let c = e.customer("+989121234567", None).await;
    let grant = |user: Uuid, role: &str, token: &str| {
        let (p, b, t) = (
            format!("/api/v1/admin/users/{user}/roles"),
            json!({"role": role}),
            token.to_owned(),
        );
        async move { e.call("POST", &p, Some(b), Some(&t)).await }
    };

    // Roles take effect on the next request, with no new session.
    let (_, me, _) = e.call("GET", "/api/v1/me", None, Some(&st_token)).await;
    assert_eq!(me["permissions"], json!([]));
    let (st, v, _) = grant(s, "orders_role", &rt).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{v}");
    let (_, me, _) = e.call("GET", "/api/v1/me", None, Some(&st_token)).await;
    assert_eq!(me["roles"], json!(["orders_role"]));
    assert_eq!(me["permissions"], json!(["orders.view"]));
    assert_eq!(
        grant(s, "orders_role", &rt).await.0,
        StatusCode::NO_CONTENT,
        "idempotent"
    );
    assert_eq!(e.audits("user.role_grant", s).await, 1);
    let (st, v, _) = grant(s, "tickets_role", &rt).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{v}");

    // Refusals.
    for (user, role, want_st, want_code) in [
        (s, "owner", StatusCode::FORBIDDEN, "escalation_denied"),
        (s, "support", StatusCode::FORBIDDEN, "escalation_denied"),
        (s, "users_role", StatusCode::FORBIDDEN, "escalation_denied"),
        (
            r,
            "orders_role",
            StatusCode::FORBIDDEN,
            "self_action_denied",
        ),
        (c, "orders_role", StatusCode::CONFLICT, "not_staff_user"),
        (s, "customer", StatusCode::CONFLICT, "role_immutable"),
        (s, "reseller", StatusCode::CONFLICT, "role_immutable"),
        (
            s,
            "no_such_role",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            Uuid::nil(),
            "orders_role",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        let (st, v, _) = grant(user, role, &rt).await;
        assert_eq!((st, code(&v)), (want_st, want_code), "{role}");
    }
    let (st, v, _) = grant(s, "no_such_role", &rt).await;
    assert_eq!(
        v["error"]["fields"]["role"].as_array().map(Vec::len),
        Some(1),
        "{st}"
    );
    assert_eq!(
        e.count("SELECT count(*) FROM auth.user_roles WHERE user_id = $1", s)
            .await,
        2,
        "nothing extra was granted"
    );

    // Revoke: only roles the caller fully holds; never from oneself; unknown roles are 404.
    let revoke = |user: Uuid, role: &str, token: &str| {
        let (p, t) = (
            format!("/api/v1/admin/users/{user}/roles/{role}"),
            token.to_owned(),
        );
        async move { e.call("DELETE", &p, None, Some(&t)).await }
    };
    let (st, v, _) = revoke(r, "roles_admin", &rt).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "self_action_denied")
    );
    let (st, v, _) = revoke(s, "no_such_role", &rt).await;
    assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, "not_found"));
    assert_eq!(
        revoke(s, "orders_role", &rt).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        revoke(s, "orders_role", &rt).await.0,
        StatusCode::NO_CONTENT,
        "idempotent"
    );
    assert_eq!(e.audits("user.role_revoke", s).await, 1);
    let (_, me, _) = e.call("GET", "/api/v1/me", None, Some(&st_token)).await;
    assert_eq!(me["roles"], json!(["tickets_role"]));
    // `r` cannot take a role it does not fully hold away from someone else.
    e.give(s, "users_role").await;
    let (st, v, _) = revoke(s, "users_role", &rt).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    // Nor change the roles of someone stronger, even a role it holds itself (no demoting up).
    let (st, v, _) = revoke(s, "tickets_role", &rt).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (st, v, _) = grant(s, "orders_role", &rt).await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "escalation_denied"));
    let (_, me, _) = e.call("GET", "/api/v1/me", None, Some(&st_token)).await;
    assert_eq!(me["roles"], json!(["tickets_role", "users_role"]));

    // An owner may give any staff role, including owner.
    assert_eq!(grant(s, "owner", &ot).await.0, StatusCode::NO_CONTENT);
    let (_, me, _) = e.call("GET", "/api/v1/me", None, Some(&st_token)).await;
    assert_eq!(
        me["permissions"].as_array().map(Vec::len),
        Some(KNOWN.len())
    );
}

// ---- access ------------------------------------------------------------------------------

#[tokio::test]
async fn every_admin_route_refuses_anonymous_and_callers_without_the_permission() {
    let e = &env().await;
    e.role("nothing", &["admin.access"]).await;
    let (_, token) = e.staff_session("n@example.com", &["nothing"]).await;
    let c = e.customer("+989121234567", None).await;
    let customer_token = e.session(c, "customer").await;
    let nil = Uuid::nil();
    let routes = [
        ("GET", "/api/v1/admin/users".to_owned(), None),
        ("GET", format!("/api/v1/admin/users/{nil}"), None),
        ("POST", format!("/api/v1/admin/users/{nil}/block"), None),
        ("POST", format!("/api/v1/admin/users/{nil}/unblock"), None),
        (
            "POST",
            "/api/v1/admin/customers/bulk".to_owned(),
            Some(json!({"ids": [nil], "action": "block"})),
        ),
        (
            "POST",
            format!("/api/v1/admin/users/{nil}/sessions/revoke"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/admin/users/{nil}/sessions/revoke-all"),
            None,
        ),
        ("GET", format!("/api/v1/admin/users/{nil}/sessions"), None),
        (
            "POST",
            format!("/api/v1/admin/users/{nil}/contact"),
            Some(json!({"phone": "09121112233", "reason": "lost the old number"})),
        ),
        ("GET", "/api/v1/admin/staff".to_owned(), None),
        (
            "POST",
            "/api/v1/admin/staff".to_owned(),
            Some(json!({"email": "a@b.co", "password": PASSWORD, "roles": []})),
        ),
        (
            "PATCH",
            format!("/api/v1/admin/staff/{nil}"),
            Some(json!({})),
        ),
        ("POST", format!("/api/v1/admin/staff/{nil}/disable"), None),
        ("POST", format!("/api/v1/admin/staff/{nil}/enable"), None),
        (
            "POST",
            format!("/api/v1/admin/staff/{nil}/totp/reset"),
            None,
        ),
        ("GET", "/api/v1/admin/roles".to_owned(), None),
        ("GET", format!("/api/v1/admin/roles/{nil}"), None),
        ("GET", "/api/v1/admin/permissions".to_owned(), None),
        (
            "POST",
            "/api/v1/admin/roles".to_owned(),
            Some(json!({"name": "abc", "permissions": []})),
        ),
        (
            "PATCH",
            format!("/api/v1/admin/roles/{nil}"),
            Some(json!({})),
        ),
        ("DELETE", format!("/api/v1/admin/roles/{nil}"), None),
        (
            "POST",
            format!("/api/v1/admin/users/{nil}/roles"),
            Some(json!({"role": "support"})),
        ),
        (
            "DELETE",
            format!("/api/v1/admin/users/{nil}/roles/support"),
            None,
        ),
        ("GET", "/api/v1/admin/audit/auth".to_owned(), None),
        ("GET", "/api/v1/admin/deletion-requests".to_owned(), None),
        (
            "POST",
            format!("/api/v1/admin/deletion-requests/{nil}/approve"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/admin/deletion-requests/{nil}/reject"),
            Some(json!({"reason": "still in use"})),
        ),
        ("GET", format!("/api/v1/admin/users/{nil}/api-tokens"), None),
        (
            "POST",
            format!("/api/v1/admin/users/{nil}/api-tokens/{nil}/revoke"),
            None,
        ),
    ];
    // A new route cannot be forgotten here.
    let shape = |path: &str| -> String {
        path.split('/')
            .map(|s| match s {
                s if s.starts_with('{') || s == nil.to_string() || s == "support" => "*",
                s => s,
            })
            .collect::<Vec<_>>()
            .join("/")
    };
    let mut listed: Vec<String> = routes
        .iter()
        .map(|(m, p, _)| format!("{m} {}", shape(p)))
        .collect();
    let mut declared: Vec<String> = mod_auth::routes::<Auth>()
        .iter()
        .filter(|r| r.path.starts_with("/api/v1/admin/"))
        .map(|r| {
            format!("{:?} {}", r.method, shape(r.path))
                .to_uppercase()
                .replace("/API/V1/ADMIN", "")
        })
        .collect();
    for l in &mut listed {
        *l = l.to_uppercase().replace("/API/V1/ADMIN", "");
    }
    listed.sort();
    declared.sort();
    assert_eq!(listed, declared);
    for (m, p, body) in routes {
        let (st, v, _) = e.call(m, &p, body.clone(), None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "anonymous {m} {p}");
        for t in [&token, &customer_token] {
            let (st, v2, _) = e.call(m, &p, body.clone(), Some(t)).await;
            assert_eq!(
                (st, code(&v2)),
                (StatusCode::FORBIDDEN, "permission_denied"),
                "{m} {p}: {v}"
            );
        }
    }
    // Staff permissions never ride on a customer session, even for a staff account.
    let (boss, _) = owner(e, "boss@example.com").await;
    let as_customer = e.session(boss, "customer").await;
    let (st, _, _) = e
        .call("GET", "/api/v1/admin/users", None, Some(&as_customer))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // The caller is no part of a path or body: a blocked admin's session is dead at once.
    let _ = &e.auth;
}

// Owner decision 2026-12-14: the seeded support role views customers, nothing more.
#[tokio::test]
async fn seeded_support_role_views_but_does_not_manage_customers() {
    let e = env().await;
    let customer = e.customer("+989120000777", Some("Viewed")).await;
    let (_, support) = e
        .staff_session("support-view@example.com", &["support"])
        .await;
    let (st, me, _) = e.call("GET", "/api/v1/me", None, Some(&support)).await;
    assert_eq!(
        (st, me["session_kind"].as_str()),
        (StatusCode::OK, Some("staff"))
    );
    let (st, _, _) = e
        .call("GET", "/api/v1/admin/users", None, Some(&support))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = e
        .call(
            "GET",
            &format!("/api/v1/admin/users/{customer}"),
            None,
            Some(&support),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/users/{customer}/block"),
            None,
            Some(&support),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
}

// ---- staff contact change -----------------------------------------------------

struct Level(u8);

#[async_trait::async_trait]
impl ports::kyc::KycPort for Level {
    async fn level(
        &self,
        _conn: &mut kit_db::sqlx::PgConnection,
        _user: Uuid,
    ) -> Result<u8, ports::PortError> {
        Ok(self.0)
    }
}

impl Env {
    async fn add_email(&self, user: Uuid, email: &str) {
        kit_db::sqlx::query(
            "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
             VALUES ($1, $2, $3, $4, now())",
        )
        .bind(kit_db::new_id())
        .bind(user)
        .bind("email")
        .bind(email)
        .execute(self.pool())
        .await
        .expect("email");
    }

    async fn identity(&self, user: Uuid, kind: &str) -> Vec<(String, bool)> {
        kit_db::sqlx::query_as(
            "SELECT value, verified_at IS NOT NULL FROM auth.identities
              WHERE user_id = $1 AND kind = $2 ORDER BY created_at",
        )
        .bind(user)
        .bind(kind)
        .fetch_all(self.pool())
        .await
        .expect("identities")
    }

    /// A staff member allowed to change contacts: `(id, session token)`.
    async fn contact_staff(&self, email: &str) -> (Uuid, String) {
        self.role("contact_admin", &["users.view", "users.contact.manage"])
            .await;
        self.staff_session(email, &["contact_admin"]).await
    }
}

fn contact_path(user: Uuid) -> String {
    format!("/api/v1/admin/users/{user}/contact")
}

#[tokio::test]
async fn contact_change_needs_its_own_permission_and_a_reason() {
    let e = &env().await;
    let c = e.customer("+989121234567", Some("C")).await;
    let path = contact_path(c);
    let body = json!({"phone": "09129998877", "reason": "SIM lost, ID checked at the desk"});

    // users.manage and users.view (even every other users.* permission) are not enough.
    e.role("users_admin", &["users.view", "users.manage"]).await;
    let (_, other) = e.staff_session("ua@example.com", &["users_admin"]).await;
    let (st, v, _) = e
        .call("POST", &path, Some(body.clone()), Some(&other))
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    let (st, _, _) = e.call("POST", &path, Some(body.clone()), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // Not on a customer session either, even the staff member's own.
    let (staff, at) = e.contact_staff("cm@example.com").await;
    let as_customer = e.session(staff, "customer").await;
    let (st, _, _) = e
        .call("POST", &path, Some(body.clone()), Some(&as_customer))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989121234567".to_owned(), true)]
    );

    // The reason is mandatory: missing, blank and over 500 characters.
    for b in [
        json!({"phone": "09129998877"}),
        json!({"phone": "09129998877", "reason": "   "}),
        json!({"phone": "09129998877", "reason": "x".repeat(501)}),
    ] {
        let (st, v, _) = e.call("POST", &path, Some(b), Some(&at)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert_eq!(code(&v), "validation_failed");
    }
    let (st, _, _) = e
        .call(
            "POST",
            &path,
            Some(json!({"phone": "09129998877", "reason": "x".repeat(500)})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Exactly one contact: none, both and an invalid value are 422 and change nothing.
    for b in [
        json!({"reason": "r"}),
        json!({"phone": "09121112233", "email": "a@example.com", "reason": "r"}),
        json!({"phone": "12345", "reason": "r"}),
        json!({"email": "not-an-email", "reason": "r"}),
    ] {
        let (st, v, _) = e.call("POST", &path, Some(b), Some(&at)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    }
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989129998877".to_owned(), true)]
    );
}

#[tokio::test]
async fn contact_change_replaces_the_value_masks_the_audit_and_ends_sessions() {
    let e = &env().await;
    let (staff, at) = e.contact_staff("cm@example.com").await;
    let c = e.customer("+989121234567", Some("C")).await;
    e.add_email(c, "old.person@example.com").await;
    let bystander = e.customer("+989127776655", None).await;
    let (t1, t2) = (
        e.session(c, "customer").await,
        e.session(c, "customer").await,
    );
    let other = e.session(bystander, "customer").await;
    let me = |t: String| async move { e.call("GET", "/api/v1/me", None, Some(&t)).await.0 };
    assert_eq!(me(t1.clone()).await, StatusCode::OK);

    // E-mail: replaced, verified, the old one gone; every session of the customer ends.
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"email": " New.Person@Example.com ", "reason": "lost access to the old mailbox"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["kind"], "email");
    assert_eq!(v["previous_masked"], "o***@example.com");
    assert_eq!(v["current_masked"], "n***@example.com");
    assert_eq!(v["sessions_revoked"], 2);
    assert!(!v.to_string().contains("new.person"));
    assert_eq!(
        e.identity(c, "email").await,
        vec![("new.person@example.com".to_owned(), true)]
    );
    assert_eq!(me(t1).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me(t2).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        me(other).await,
        StatusCode::OK,
        "other customers keep theirs"
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
            c
        )
        .await,
        0
    );
    // The phone was not touched.
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989121234567".to_owned(), true)]
    );

    // Audit: who, what kind, the reason and masked values only, never a full value.
    let (actor, detail): (Uuid, Value) = kit_db::sqlx::query_as(
        "SELECT actor_id, detail FROM auth.admin_audit
          WHERE action = 'user.contact_change' AND target_id = $1",
    )
    .bind(c)
    .fetch_one(e.pool())
    .await
    .expect("audit row");
    assert_eq!(actor, staff);
    assert_eq!(detail["kind"], "email");
    assert_eq!(detail["from"], "o***@example.com");
    assert_eq!(detail["to"], "n***@example.com");
    assert_eq!(detail["reason"], "lost access to the old mailbox");
    assert_eq!(detail["sessions_revoked"], 2);
    let text = detail.to_string();
    assert!(
        !text.contains("old.person") && !text.contains("new.person"),
        "{text}"
    );
    // It shows in the audit list too.
    e.role("auditor", &["staff.manage"]).await;
    let (_, auditor) = e.staff_session("aud@example.com", &["auditor"]).await;
    let (st, v, _) = e
        .call(
            "GET",
            "/api/v1/admin/audit/auth?action=user.contact_change",
            None,
            Some(&auditor),
        )
        .await;
    assert_eq!((st, v["count"].as_i64()), (StatusCode::OK, Some(1)));
    assert!(!v.to_string().contains("person@example.com"));
    // The trail of the whole panel names who and what, and neither the reason nor the addresses.
    let mut conn = e.pool().acquire().await.expect("connection");
    let filter = AuditFilter {
        action_prefix: Some("auth.user.contact_change".into()),
        ..Default::default()
    };
    let entries = mod_auth::AuditService
        .entries(&mut conn, &filter, None, 10)
        .await
        .expect("entries");
    drop(conn);
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.action, "auth.user.contact_change");
    assert_eq!((entry.actor_id, entry.object_id), (Some(staff), Some(c)));
    assert_eq!((entry.source, entry.object_kind.as_str()), ("auth", "user"));
    let summary = &entry.summary;
    assert!(summary.contains("sessions_revoked"), "{summary}");
    assert!(
        !summary.contains("example.com") && !summary.contains("mailbox"),
        "{summary}"
    );

    // Phone: masked the same way.
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"phone": "۰۹۱۲۳۴۵۶۷۸۹", "reason": "new SIM"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["previous_masked"], "0912***4567");
    assert_eq!(v["current_masked"], "0912***6789");
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989123456789".to_owned(), true)]
    );
    assert_eq!(e.audits("user.contact_change", c).await, 2);

    // A customer without a value of that kind just gets one (no previous value).
    let bare = e.customer("+989125551111", None).await;
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(bare),
            Some(json!({"email": "fresh@example.com", "reason": "added by request"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["previous_masked"].is_null());
    assert_eq!(
        e.identity(bare, "email").await,
        vec![("fresh@example.com".to_owned(), true)]
    );
}

#[tokio::test]
async fn the_new_contact_must_be_unique_and_only_customers_are_changed() {
    let e = &env().await;
    let (staff, at) = e.contact_staff("cm@example.com").await;
    let c = e.customer("+989121234567", None).await;
    let d = e.customer("+989127654321", None).await;
    e.add_email(d, "taken@example.com").await;
    let sessions = e.session(c, "customer").await;
    let path = contact_path(c);

    for body in [
        json!({"phone": "09127654321", "reason": "r"}),
        json!({"email": "TAKEN@example.com", "reason": "r"}),
    ] {
        let (st, v, _) = e.call("POST", &path, Some(body), Some(&at)).await;
        assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "identifier_in_use"));
    }
    // The customer's own value again: nothing to do.
    let (st, v, _) = e
        .call(
            "POST",
            &path,
            Some(json!({"phone": "+98 912 123 4567", "reason": "r"})),
            Some(&at),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "contact_unchanged"));
    // Nothing changed, nothing audited, nobody signed out, nothing queued.
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989121234567".to_owned(), true)]
    );
    assert_eq!(e.audits("user.contact_change", c).await, 0);
    assert_eq!(
        e.call("GET", "/api/v1/me", None, Some(&sessions)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        e.total("SELECT count(*) FROM auth.contact_notices").await,
        0
    );
    assert_eq!(e.total("SELECT count(*) FROM kit_jobs.jobs").await, 0);

    // Staff accounts, the caller themselves, unknown and deleted accounts.
    let other_staff = e.staff("colleague@example.com", &["contact_admin"]).await;
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(other_staff),
            Some(json!({"phone": "09120001122", "reason": "r"})),
            Some(&at),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "not_customer_user"));
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(staff),
            Some(json!({"phone": "09120001122", "reason": "r"})),
            Some(&at),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, "self_action_denied")
    );
    let (st, _, _) = e
        .call(
            "POST",
            &contact_path(Uuid::nil()),
            Some(json!({"phone": "09120001122", "reason": "r"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/admin/users/not-a-uuid/contact",
            Some(json!({"phone": "09120001122", "reason": "r"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    kit_db::sqlx::query("UPDATE auth.users SET status = 'deleted' WHERE id = $1")
        .bind(d)
        .execute(e.pool())
        .await
        .expect("delete");
    // (A second staff member: the first one has used up the hourly budget above.)
    let (_, second) = e.staff_session("cm2@example.com", &["contact_admin"]).await;
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(d),
            Some(json!({"phone": "09120001122", "reason": "r"})),
            Some(&second),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "invalid_state"));
    assert_eq!(e.total("SELECT count(*) FROM auth.admin_audit").await, 0);
}

#[tokio::test]
async fn a_level_2_customer_cannot_self_change_but_staff_can() {
    let e = &env_with(Some(Arc::new(Level(2)))).await;
    let (_, at) = e.contact_staff("cm@example.com").await;
    let c = e.customer("+989121234567", None).await;
    let token = e.session(c, "customer").await;
    // The customer's own route is locked ...
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/contact/otp",
            Some(json!({"phone": "09129998877"})),
            Some(&token),
        )
        .await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "kyc_locked"));
    // ... the staff action is not, and records the level.
    let (st, v, _) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"phone": "09129998877", "reason": "SIM swap, ID re-checked"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989129998877".to_owned(), true)]
    );
    let level: Option<i64> = kit_db::sqlx::query_scalar(
        "SELECT (detail->>'kyc_level')::bigint FROM auth.admin_audit WHERE action = 'user.contact_change'",
    )
    .fetch_one(e.pool())
    .await
    .expect("audit");
    assert_eq!(level, Some(2));
}

#[tokio::test]
async fn the_old_contact_is_told_through_the_outbox_without_any_value_in_the_queue() {
    use ports::users::ContactNoticePort;
    let e = &env().await;
    let (_, at) = e.contact_staff("cm@example.com").await;
    let c = e.customer("+989121234567", None).await;
    e.add_email(c, "old.person@example.com").await;

    // E-mail change: the notice goes to the OLD address.
    let (st, _, _) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"email": "new.person@example.com", "reason": "lost mailbox"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // Phone change: the old phone cannot be texted yet, so the e-mail on file is told.
    let (st, _, _) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"phone": "09129998877", "reason": "new SIM"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let jobs: Vec<(Value,)> = kit_db::sqlx::query_as(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = $1 ORDER BY created_at",
    )
    .bind(mod_auth::CONTACT_CHANGED_BY_STAFF)
    .fetch_all(e.pool())
    .await
    .expect("jobs");
    assert_eq!(jobs.len(), 2);
    for (payload,) in &jobs {
        let keys: Vec<&str> = payload
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 3, "{payload}");
        for k in ["notice_id", "user_id", "kind"] {
            assert!(keys.contains(&k), "{payload}");
        }
        let text = payload.to_string();
        assert!(
            !text.contains("person@example.com") && !text.contains("9129998877"),
            "{text}"
        );
    }
    assert_eq!(jobs[0].0["kind"], "email");
    assert_eq!(jobs[1].0["kind"], "phone");

    let notices: Vec<(Uuid, String, Option<String>)> = kit_db::sqlx::query_as(
        "SELECT id, kind, email FROM auth.contact_notices ORDER BY created_at",
    )
    .fetch_all(e.pool())
    .await
    .expect("notices");
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].2.as_deref(), Some("old.person@example.com"));
    assert_eq!(notices[1].2.as_deref(), Some("new.person@example.com"));

    // The port: only the right user's pending notice, then the address is erased.
    let port = mod_auth::ContactNotices;
    let mut conn = e.pool().acquire().await.expect("conn");
    let n = port
        .pending(&mut conn, notices[0].0, c)
        .await
        .expect("pending")
        .expect("notice");
    assert_eq!(
        (n.user_id, n.kind.as_str(), n.email.as_deref()),
        (c, "email", Some("old.person@example.com"))
    );
    assert!(
        port.pending(&mut conn, notices[0].0, Uuid::from_u128(5))
            .await
            .expect("pending")
            .is_none(),
        "another user's notice id reveals nothing"
    );
    port.complete(&mut conn, notices[0].0).await.expect("done");
    port.complete(&mut conn, notices[0].0)
        .await
        .expect("idempotent");
    assert!(
        port.pending(&mut conn, notices[0].0, c)
            .await
            .expect("pending")
            .is_none()
    );
    let left: Option<String> =
        kit_db::sqlx::query_scalar("SELECT email FROM auth.contact_notices WHERE id = $1")
            .bind(notices[0].0)
            .fetch_one(e.pool())
            .await
            .expect("row");
    assert!(left.is_none(), "the address is wiped");

    // A customer with no e-mail at all: an in-app item only (no address to mail).
    let bare = e.customer("+989125551111", None).await;
    let (st, _, _) = e
        .call(
            "POST",
            &contact_path(bare),
            Some(json!({"phone": "09125552222", "reason": "new SIM"})),
            Some(&at),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let none: Option<String> =
        kit_db::sqlx::query_scalar("SELECT email FROM auth.contact_notices WHERE user_id = $1")
            .bind(bare)
            .fetch_one(e.pool())
            .await
            .expect("row");
    assert!(none.is_none());
    assert_eq!(
        e.total("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'auth.contact_changed_by_staff'")
            .await,
        3
    );
}

#[tokio::test]
async fn contact_changes_are_rate_limited_per_staff_member() {
    let e = &env().await;
    let (_, at) = e.contact_staff("cm@example.com").await;
    let (_, second) = e.staff_session("cm2@example.com", &["contact_admin"]).await;
    let c = e.customer("+989121234567", None).await;
    // Refused attempts count too (so the uniqueness answer cannot be used as an oracle).
    for _ in 0..5 {
        let (st, v, _) = e
            .call(
                "POST",
                &contact_path(c),
                Some(json!({"phone": "09121234567", "reason": "r"})),
                Some(&at),
            )
            .await;
        assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "contact_unchanged"));
    }
    let (st, v, h) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"phone": "09129998877", "reason": "r"})),
            Some(&at),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    let wait: u64 = h["retry-after"]
        .to_str()
        .expect("header")
        .parse()
        .expect("secs");
    assert!((1..=3600).contains(&wait));
    assert_eq!(
        e.identity(c, "phone").await,
        vec![("+989121234567".to_owned(), true)]
    );
    // Another staff member has their own budget.
    let (st, _, _) = e
        .call(
            "POST",
            &contact_path(c),
            Some(json!({"phone": "09129998877", "reason": "r"})),
            Some(&second),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // Invalid bodies use no slot.
    for _ in 0..8 {
        let (st, _, _) = e
            .call(
                "POST",
                &contact_path(c),
                Some(json!({"phone": "bad", "reason": "r"})),
                Some(&second),
            )
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

// ---- emergency CLI functions ------------------------------------------

/// Audit rows of `action` for `target`: `(actor_id, detail)`.
async fn cli_audits(e: &Env, action: &str, target: Uuid) -> Vec<(Uuid, Value)> {
    kit_db::sqlx::query_as(
        "SELECT actor_id, detail FROM auth.admin_audit WHERE action = $1 AND target_id = $2",
    )
    .bind(action)
    .bind(target)
    .fetch_all(e.pool())
    .await
    .expect("audits")
}

/// A real staff account made the way `staff-create` does it: `(id, otpauth uri)`.
async fn cli_staff(e: &Env, email: &str, roles: &[&str]) -> (Uuid, String) {
    let c = mod_auth::create_staff(&e.auth, email, PASSWORD, roles)
        .await
        .expect("create_staff");
    (c.user_id, c.otpauth_uri)
}

fn assert_cli_audit(rows: &[(Uuid, Value)], n: usize) {
    assert_eq!(rows.len(), n, "{rows:?}");
    for (actor, detail) in rows {
        assert_eq!(*actor, mod_auth::CLI_ACTOR);
        assert_eq!(detail["via"], "cli");
        let text = detail.to_string();
        assert!(!text.contains('@') && !text.contains("otpauth") && !text.contains("argon2"));
    }
}

#[tokio::test]
async fn cli_create_staff_is_audited_with_actor_cli() {
    let e = &env().await;
    let (id, _) = cli_staff(e, "first@example.com", &["owner"]).await;
    let rows = cli_audits(e, "staff.create", id).await;
    assert_cli_audit(&rows, 1);
    assert_eq!(rows[0].1["roles"], json!(["owner"]));
}

#[tokio::test]
async fn cli_totp_reset_replaces_the_secret_ends_sessions_and_audits() {
    let e = &env().await;
    let (id, old_uri) = cli_staff(e, "owner@example.com", &["owner"]).await;
    let (other, _) = cli_staff(e, "other@example.com", &["support"]).await;
    let session = e.login("owner@example.com", PASSWORD, &old_uri).await;
    assert!(session.is_some(), "signs in before the reset");
    e.session(other, "staff").await;

    // Unknown and malformed e-mails fail and write nothing.
    assert!(
        mod_auth::reset_staff_totp(&e.auth, "nobody@example.com")
            .await
            .is_err()
    );
    assert!(
        mod_auth::reset_staff_totp(&e.auth, "not-an-email")
            .await
            .is_err()
    );

    // The password limit of this network is used up as well.
    for _ in 0..10 {
        let body = json!({"email": "owner@example.com", "password": "wrong password!"});
        e.call("POST", "/api/v1/auth/staff/login", Some(body), None)
            .await;
    }
    let r = mod_auth::reset_staff_totp(&e.auth, " Owner@Example.com ")
        .await
        .expect("reset");
    assert!(r.otpauth_uri.starts_with("otpauth://totp/"));
    assert_ne!(r.otpauth_uri, old_uri);
    assert_eq!(r.sessions_revoked, 1);
    let live = "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL";
    assert_eq!(e.count(live, id).await, 0, "the session ended");
    assert_eq!(
        e.count(live, other).await,
        1,
        "other accounts are untouched"
    );

    assert!(
        e.login("owner@example.com", PASSWORD, &old_uri)
            .await
            .is_none(),
        "the old authenticator stops working"
    );
    assert!(
        e.login("owner@example.com", PASSWORD, &r.otpauth_uri)
            .await
            .is_some(),
        "the new one works"
    );
    let rows = cli_audits(e, "staff.totp_reset", id).await;
    assert_cli_audit(&rows, 1);
    assert_eq!(rows[0].1["sessions_revoked"], 1);
}

#[tokio::test]
async fn cli_unlock_clears_lock_and_throttle_and_can_re_enable() {
    let e = &env().await;
    let (id, uri) = cli_staff(e, "locked@example.com", &["owner"]).await;
    // Ten wrong passwords fill the bucket of this address and network. The timed lock is only left
    // over from before; it is set here by hand.
    for _ in 0..10 {
        let (st, _, _) = e
            .call(
                "POST",
                "/api/v1/auth/staff/login",
                Some(json!({"email": "locked@example.com", "password": "wrong password!"})),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "locked@example.com", "password": PASSWORD})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "throttled");
    let (failed, locked): (i32, bool) = kit_db::sqlx::query_as(
        "SELECT failed_count, locked_until IS NOT NULL FROM auth.staff_credentials WHERE user_id = $1",
    )
    .bind(id)
    .fetch_one(e.pool())
    .await
    .expect("credentials");
    assert_eq!((failed, locked), (10, false), "anyone could lock it out");
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET locked_until = now() + interval '15 minutes'
          WHERE user_id = $1",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("lock");

    assert!(
        mod_auth::unlock_staff(&e.auth, "nobody@example.com", false)
            .await
            .is_err()
    );
    let r = mod_auth::unlock_staff(&e.auth, "Locked@example.com", false)
        .await
        .expect("unlock");
    assert!(r.lock_cleared && r.throttle_cleared && !r.reactivated && !r.still_disabled);
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "locked@example.com", "password": PASSWORD})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "sign-in works again");
    let rows = cli_audits(e, "staff.unlock", id).await;
    assert_cli_audit(&rows, 1);
    assert_eq!(rows[0].1["lock_cleared"], true);

    // Nothing left to clear: no new audit row.
    kit_db::sqlx::query("DELETE FROM auth.rate_limits")
        .execute(e.pool())
        .await
        .expect("limits");
    let r = mod_auth::unlock_staff(&e.auth, "locked@example.com", false)
        .await
        .expect("unlock");
    assert!(!r.lock_cleared && !r.throttle_cleared);
    assert_eq!(cli_audits(e, "staff.unlock", id).await.len(), 1);

    // A disabled account stays disabled unless asked.
    kit_db::sqlx::query("UPDATE auth.users SET status = 'blocked' WHERE id = $1")
        .bind(id)
        .execute(e.pool())
        .await
        .expect("block");
    let r = mod_auth::unlock_staff(&e.auth, "locked@example.com", false)
        .await
        .expect("unlock");
    assert!(r.still_disabled && !r.reactivated);
    assert!(
        e.login("locked@example.com", PASSWORD, &uri)
            .await
            .is_none()
    );
    let r = mod_auth::unlock_staff(&e.auth, "locked@example.com", true)
        .await
        .expect("unlock");
    assert!(r.reactivated && !r.still_disabled);
    assert_cli_audit(&cli_audits(e, "staff.enable", id).await, 1);
    assert!(
        e.login("locked@example.com", PASSWORD, &uri)
            .await
            .is_some()
    );

    // A deleted account is refused.
    kit_db::sqlx::query("UPDATE auth.users SET status = 'deleted' WHERE id = $1")
        .bind(id)
        .execute(e.pool())
        .await
        .expect("delete");
    assert!(
        mod_auth::unlock_staff(&e.auth, "locked@example.com", true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cli_grant_role_is_idempotent_and_staff_only() {
    let e = &env().await;
    let (id, _) = cli_staff(e, "member@example.com", &[]).await;
    let customer = e.customer("09121112233", None).await;

    assert!(
        mod_auth::grant_staff_role(&e.auth, "member@example.com", "no_such_role")
            .await
            .is_err()
    );
    // Non-staff role: refused. Unknown account and a customer without staff credentials too.
    assert!(
        mod_auth::grant_staff_role(&e.auth, "member@example.com", "customer")
            .await
            .is_err()
    );
    assert!(
        mod_auth::grant_staff_role(&e.auth, "nobody@example.com", "support")
            .await
            .is_err()
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.user_roles WHERE user_id = $1",
            id
        )
        .await,
        0
    );

    assert!(
        mod_auth::grant_staff_role(&e.auth, "member@example.com", "support")
            .await
            .expect("grant")
    );
    assert!(
        !mod_auth::grant_staff_role(&e.auth, "member@example.com", "support")
            .await
            .expect("again"),
        "second run changes nothing"
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.user_roles WHERE user_id = $1",
            id
        )
        .await,
        1
    );
    let rows = cli_audits(e, "user.role_grant", id).await;
    assert_cli_audit(&rows, 1);
    assert_eq!(rows[0].1["role"], "support");
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.user_roles WHERE user_id = $1",
            customer
        )
        .await,
        1,
        "customers are untouched"
    );
}

#[tokio::test]
async fn cli_revoke_sessions_ends_sessions_tokens_and_pending_sign_ins() {
    let e = &env().await;
    let (id, _) = cli_staff(e, "gone@example.com", &["owner"]).await;
    let (other, _) = e.staff_session("keep@example.com", &["support"]).await;
    let first = e.session(id, "staff").await;
    e.session(id, "staff").await;
    kit_db::sqlx::query(
        "INSERT INTO auth.staff_challenges (token_hash, user_id, expires_at)
         VALUES ('\\x01', $1, now() + interval '5 minutes')",
    )
    .bind(id)
    .execute(e.pool())
    .await
    .expect("challenge");

    assert!(
        mod_auth::revoke_staff_sessions(&e.auth, "nobody@example.com")
            .await
            .is_err()
    );
    let n = mod_auth::revoke_staff_sessions(&e.auth, "gone@example.com")
        .await
        .expect("revoke");
    assert_eq!(n, 2);
    let (st, _, _) = e.call("GET", "/api/v1/me", None, Some(&first)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "the session is dead");
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.staff_challenges WHERE user_id = $1",
            id
        )
        .await,
        0
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
            other
        )
        .await,
        1
    );
    let rows = cli_audits(e, "user.sessions_revoke", id).await;
    assert_cli_audit(&rows, 1);
    assert_eq!(rows[0].1["sessions_revoked"], 2);
}

#[tokio::test]
async fn cli_set_password_changes_it_keeps_totp_and_ends_sessions() {
    let e = &env().await;
    let (id, uri) = cli_staff(e, "pw@example.com", &["owner"]).await;
    e.session(id, "staff").await;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET failed_count = 10, locked_until = now() + interval '15 minutes'",
    )
    .execute(e.pool())
    .await
    .expect("lock");
    let before: String = kit_db::sqlx::query_scalar(
        "SELECT password_hash FROM auth.staff_credentials WHERE user_id = $1",
    )
    .bind(id)
    .fetch_one(e.pool())
    .await
    .expect("hash");

    // Too short and unknown account: refused, nothing changes.
    assert!(
        mod_auth::set_staff_password(&e.auth, "pw@example.com", "short")
            .await
            .is_err()
    );
    assert!(
        mod_auth::set_staff_password(&e.auth, "nobody@example.com", "a long enough password")
            .await
            .is_err()
    );
    assert!(
        e.login("pw@example.com", PASSWORD, &uri).await.is_none(),
        "still locked"
    );

    let new = "a different long password";
    let n = mod_auth::set_staff_password(&e.auth, "PW@example.com", new)
        .await
        .expect("set");
    assert_eq!(n, 1);
    assert!(
        e.login("pw@example.com", PASSWORD, &uri).await.is_none(),
        "old password"
    );
    assert!(
        e.login("pw@example.com", new, &uri).await.is_some(),
        "new password and the unchanged authenticator"
    );
    let after: String = kit_db::sqlx::query_scalar(
        "SELECT password_hash FROM auth.staff_credentials WHERE user_id = $1",
    )
    .bind(id)
    .fetch_one(e.pool())
    .await
    .expect("hash");
    assert_ne!(before, after);
    assert!(after.starts_with("$argon2id$"));
    let rows = cli_audits(e, "staff.password_set", id).await;
    assert_cli_audit(&rows, 1);
    assert_eq!(rows[0].1["sessions_revoked"], 1);
    assert!(!rows[0].1.to_string().contains(new));
}

// ---- races, retired permissions and odd input --------------------------------------------------

#[tokio::test]
async fn two_owners_disabled_at_the_same_time_leave_one() {
    let e = &env().await;
    e.role("everything", KNOWN).await;
    let (_, ct) = e.staff_session("c@example.com", &["everything"]).await;
    let a = e.staff("a@example.com", &["owner"]).await;
    let b = e.staff("b@example.com", &["owner"]).await;
    let (pa, pb) = (
        format!("/api/v1/admin/staff/{a}/disable"),
        format!("/api/v1/admin/users/{b}/roles/owner"),
    );
    let (x, y) = tokio::join!(
        e.call("POST", &pa, None, Some(&ct)),
        e.call("DELETE", &pb, None, Some(&ct)),
    );
    let mut got = [x.0, y.0];
    got.sort();
    assert_eq!(got, [StatusCode::NO_CONTENT, StatusCode::CONFLICT]);
    let left = "SELECT count(*) FROM auth.users u JOIN auth.user_roles ur ON ur.user_id = u.id
                  JOIN auth.roles r ON r.id = ur.role_id WHERE r.all_perms AND u.status = 'active'";
    assert_eq!(e.total(left).await, 1);
}

#[tokio::test]
async fn a_role_given_away_while_it_is_deleted_stays() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let role = e.role("late", &["orders.view"]).await;
    let user = e.staff("s@example.com", &[]).await;
    let mut grant = e.pool().begin().await.expect("tx");
    kit_db::sqlx::query("INSERT INTO auth.user_roles (user_id, role_id) VALUES ($1, $2)")
        .bind(user)
        .bind(role)
        .execute(&mut *grant)
        .await
        .expect("grant");
    let path = format!("/api/v1/admin/roles/{role}");
    let ((st, v, _), ()) = tokio::join!(e.call("DELETE", &path, None, Some(&t)), async {
        e.db.wait_for_locks(1).await;
        grant.commit().await.expect("commit");
    });
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "role_in_use"));
}

#[tokio::test]
async fn a_permission_the_app_no_longer_declares_locks_nobody_out() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let role = e.role("old", &["orders.view", "retired.area"]).await;
    let user = e.staff("s@example.com", &["old"]).await;
    let (st, v, _) = e
        .call(
            "GET",
            &format!("/api/v1/admin/roles/{role}"),
            None,
            Some(&t),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["permissions"], json!(["orders.view"]));
    for (method, path) in [
        ("POST", format!("/api/v1/admin/staff/{user}/disable")),
        ("DELETE", format!("/api/v1/admin/users/{user}/roles/old")),
        ("DELETE", format!("/api/v1/admin/roles/{role}")),
    ] {
        let (st, v, _) = e.call(method, &path, None, Some(&t)).await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{method} {path}: {v}");
    }
}

#[tokio::test]
async fn a_nul_character_is_refused_not_a_server_error() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let user = e.customer("+989121234567", None).await;
    let staff = e.staff("s@example.com", &[]).await;
    let nul = "a\0b";
    let cases = [
        ("GET", "/api/v1/admin/users?search=a%00b".to_owned(), None),
        (
            "GET",
            "/api/v1/admin/audit/auth?action=a%00b".to_owned(),
            None,
        ),
        (
            "POST",
            format!("/api/v1/admin/users/{user}/block"),
            Some(json!({"reason": nul})),
        ),
        (
            "POST",
            format!("/api/v1/admin/users/{user}/contact"),
            Some(json!({"reason": nul, "phone": "09351112233"})),
        ),
        (
            "POST",
            format!("/api/v1/admin/users/{staff}/roles"),
            Some(json!({"role": nul})),
        ),
    ];
    for (method, path, body) in cases {
        let (st, v, _) = e.call(method, &path, body, Some(&t)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{method} {path}: {v}");
    }
    let (st, _, _) = e
        .call(
            "DELETE",
            &format!("/api/v1/admin/users/{staff}/roles/a%00b"),
            None,
            Some(&t),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_audit_log_cannot_be_changed_or_emptied() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let user = e.customer("+989121234567", None).await;
    let path = format!("/api/v1/admin/users/{user}/block");
    assert_eq!(
        e.call("POST", &path, None, Some(&t)).await.0,
        StatusCode::NO_CONTENT
    );
    for sql in [
        "UPDATE auth.admin_audit SET action = 'x'",
        "DELETE FROM auth.admin_audit",
        "TRUNCATE auth.admin_audit",
    ] {
        let err = kit_db::sqlx::query(sql)
            .execute(e.pool())
            .await
            .expect_err(sql);
        assert!(err.to_string().contains("append-only"), "{sql}: {err}");
    }
    assert_eq!(e.audits("user.block", user).await, 1);
}

/// What the caller may do is looked at again once the write has its locks: a session layer that ran
/// before the change does not help.
#[tokio::test]
async fn a_caller_disabled_or_demoted_while_the_request_waits_changes_nothing() {
    let e = &env().await;
    let roles = json!({"name": "late", "permissions": ["orders.view"]});
    for (n, change, want) in [
        (
            "disabled",
            "UPDATE auth.users SET status = 'blocked' WHERE id = $1",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "signed-out",
            "UPDATE auth.sessions SET revoked_at = now() WHERE user_id = $1",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "demoted",
            "DELETE FROM auth.user_roles WHERE user_id = $1",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let (id, token) = e
            .staff_session(&format!("{n}@example.com"), &["owner"])
            .await;
        let victim = e.staff(&format!("victim-{n}@example.com"), &[]).await;
        let disable = format!("/api/v1/admin/staff/{victim}/disable");
        let mut other = e.pool().begin().await.expect("tx");
        kit_db::sqlx::query("SELECT 1 FROM auth.roles WHERE all_perms FOR UPDATE")
            .execute(&mut *other)
            .await
            .expect("lock");
        kit_db::sqlx::query(change)
            .bind(id)
            .execute(&mut *other)
            .await
            .expect("change");
        let ((a, _, _), (b, _, _), ()) = tokio::join!(
            e.call(
                "POST",
                "/api/v1/admin/roles",
                Some(roles.clone()),
                Some(&token)
            ),
            e.call("POST", &disable, None, Some(&token)),
            async {
                e.db.wait_for_locks(2).await;
                other.commit().await.expect("commit");
            }
        );
        assert_eq!((a, b), (want, want), "{n}");
        let active = "SELECT count(*) FROM auth.users WHERE id = $1 AND status = 'active'";
        assert_eq!(e.count(active, victim).await, 1, "{n}");
    }
    let made = "SELECT count(*) FROM auth.roles WHERE name = 'late'";
    assert_eq!(e.total(made).await, 0);
}

#[tokio::test]
async fn without_a_mailer_a_forgotten_password_is_off() {
    let e = &env().await;
    for (path, body) in [
        ("forgot", json!({"email": "boss@example.com"})),
        ("reset", json!({"token": "x", "new_password": PASSWORD})),
    ] {
        let path = format!("/api/v1/auth/staff/password/{path}");
        let (st, v, _) = e.call("POST", &path, Some(body), None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"]["code"], "password_reset_unavailable");
    }
}

#[tokio::test]
async fn without_a_mailer_codes_for_staff_are_off() {
    let e = &env().await;
    for (path, body) in [
        ("request", json!({"email": "boss@example.com"})),
        (
            "verify",
            json!({"email": "boss@example.com", "code": "123456"}),
        ),
    ] {
        let path = format!("/api/v1/auth/staff/code/{path}");
        let (st, v, _) = e.call("POST", &path, Some(body), None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"]["code"], "staff_code_unavailable");
    }
}

#[tokio::test]
async fn the_staff_list_shows_a_refused_sign_in_and_enable_lifts_it() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let (id, uri) = cli_staff(e, "s@example.com", &["support"]).await;
    let locked = async || {
        let (_, v, _) = e.call("GET", "/api/v1/admin/staff", None, Some(&t)).await;
        let rows = v["results"].as_array().expect("rows").clone();
        let row = rows.iter().find(|r| r["id"] == id.to_string());
        row.expect("listed")["locked"].as_bool().expect("bool")
    };
    let sign_in = async || {
        e.call(
            "POST",
            "/api/v1/auth/staff/login",
            Some(json!({"email": "s@example.com", "password": PASSWORD})),
            None,
        )
        .await
    };
    // Password and a wrong code: 422 when neither step is limited.
    let try_in = async || {
        let (st, v, _) = sign_in().await;
        if st != StatusCode::OK {
            return st;
        }
        let body = json!({"challenge": v["challenge"], "code": "000000"});
        let path = "/api/v1/auth/staff/totp";
        e.call("POST", path, Some(body), None).await.0
    };
    let enable = format!("/api/v1/admin/staff/{id}/enable");
    assert!(!locked().await);
    // Both kinds of limit that hold on every network.
    for spend in ["wrong passwords", "wrong codes"] {
        if spend == "wrong codes" {
            kit_db::sqlx::query(
                "INSERT INTO auth.rate_limits (key, window_start, count)
                 VALUES ('staff-2fa:' || $1::text, now(), 20)
                 ON CONFLICT (key) DO UPDATE SET count = 20",
            )
            .bind(id)
            .execute(e.pool())
            .await
            .expect("limit");
        } else {
            let body = json!({"email": "s@example.com", "password": "wrong password!"});
            let path = "/api/v1/auth/staff/login";
            e.call("POST", path, Some(body), None).await;
            // As if many networks had filled it.
            kit_db::sqlx::query(
                "UPDATE auth.rate_limits SET count = 100 WHERE key LIKE 'staff-email:%'",
            )
            .execute(e.pool())
            .await
            .expect("limits");
        }
        assert_eq!(try_in().await, StatusCode::TOO_MANY_REQUESTS, "{spend}");
        assert!(locked().await, "{spend}");
        let before = e.audits("staff.unlock", id).await;
        for _ in 0..2 {
            let (st, _, _) = e.call("POST", &enable, None, Some(&t)).await;
            assert_eq!(st, StatusCode::NO_CONTENT);
        }
        assert!(!locked().await, "{spend}");
        assert_eq!(e.audits("staff.unlock", id).await, before + 1, "{spend}");
        assert_eq!(try_in().await, StatusCode::UNPROCESSABLE_ENTITY, "{spend}");
    }
    assert!(e.login("s@example.com", PASSWORD, &uri).await.is_some());

    // The limit on sign-ins that the host opens shows too.
    let open = async || {
        let mut conn = e.pool().acquire().await.expect("conn");
        let opened = mod_auth::open_staff_sign_in(&e.auth, &mut conn, id, "telegram").await;
        opened.map(|_| ()).map_err(|err| err.status)
    };
    let mut opened = 0;
    while open().await.is_ok() {
        opened += 1;
        assert!(opened <= 30);
    }
    assert_eq!(open().await, Err(StatusCode::TOO_MANY_REQUESTS));
    assert!(locked().await);
    let (st, _, _) = e.call("POST", &enable, None, Some(&t)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(!locked().await);
    assert_eq!(open().await, Ok(()));
}

#[tokio::test]
async fn sessions_past_their_end_or_their_longest_life_are_neither_shown_nor_counted() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let user = e.customer("+989120000001", None).await;
    e.session(user, "customer").await;
    let expired = e.session(user, "customer").await;
    let old = e.session(user, "customer").await;
    for (token, set) in [
        (&expired, "expires_at = now() - interval '1 minute'"),
        (&old, "created_at = now() - interval '4000 days'"),
    ] {
        kit_db::sqlx::query(kit_db::sqlx::AssertSqlSafe(format!(
            "UPDATE auth.sessions SET {set} WHERE token_hash = $1"
        )))
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .execute(e.pool())
        .await
        .expect("age");
        let me = e.call("GET", "/api/v1/me", None, Some(token)).await;
        assert_eq!(me.0, StatusCode::UNAUTHORIZED, "{set}");
    }
    let path = format!("/api/v1/admin/users/{user}/sessions");
    let (_, v, _) = e.call("GET", &path, None, Some(&t)).await;
    assert_eq!(v["count"], 1, "{v}");
    let revoke = format!("/api/v1/admin/users/{user}/sessions/revoke-all");
    let (st, v, _) = e.call("POST", &revoke, None, Some(&t)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // As many as the list showed; the other two are ended for good all the same.
    assert_eq!(v["revoked"], 1, "{v}");
    let open: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user)
    .fetch_one(e.pool())
    .await
    .expect("sessions");
    assert_eq!(open, 0);
}

#[tokio::test]
async fn a_block_body_that_is_too_large_answers_413() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let user = e.customer("+989120000001", None).await;
    let path = format!("/api/v1/admin/users/{user}/block");
    let body = json!({"reason": "x".repeat(3 * 1024 * 1024)});
    let (st, v, _) = e.call("POST", &path, Some(body), Some(&t)).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
    );
}

#[test]
fn agents_must_confirm_shutting_somebody_out() {
    let tools = Api::<Auth>::new().module(mod_auth::routes()).mcp_tools();
    for name in ["adminBlockUser", "adminDisableStaff"] {
        let tool = tools.iter().find(|t| t.name == name).expect(name);
        assert!(tool.dangerous, "{name}");
    }
}

#[tokio::test]
async fn taking_permissions_out_of_a_role_needs_those_of_its_members() {
    let e = &env().await;
    let junior = ["roles.manage", "orders.view", "tickets.view"];
    e.role("junior", &junior).await;
    let role = e.role("shared", &["orders.view", "tickets.view"]).await;
    e.role("users_role", &["users.manage"]).await;
    let (_, jt) = e.staff_session("j@example.com", &["junior"]).await;
    let (_, ot) = owner(e, "o@example.com").await;
    let senior = e.staff("t@example.com", &["shared"]).await;
    let path = format!("/api/v1/admin/roles/{role}");
    let edit = async |permissions: Value, token: &str| {
        let body = json!({"permissions": permissions});
        let (st, v, _) = e.call("PATCH", &path, Some(body), Some(token)).await;
        (st, code(&v).to_owned())
    };
    // Members no stronger than the caller.
    let (st, _) = edit(json!(["orders.view"]), &jt).await;
    assert_eq!(st, StatusCode::OK);
    e.give(senior, "users_role").await;
    let (st, why) = edit(json!([]), &jt).await;
    assert_eq!(
        (st, why.as_str()),
        (StatusCode::FORBIDDEN, "escalation_denied")
    );
    // Adding takes nothing from anybody, and an owner may do both.
    let (st, _) = edit(json!(["orders.view", "tickets.view"]), &jt).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(edit(json!([]), &ot).await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_cli_and_the_panel_creating_one_account_do_not_deadlock() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    for n in 0..5 {
        let email = format!("new{n}@example.com");
        let body = json!({"email": email, "password": PASSWORD, "roles": ["owner"]});
        let (panel, cli) = tokio::join!(
            e.call("POST", "/api/v1/admin/staff", Some(body), Some(&t)),
            mod_auth::create_staff(&e.auth, &email, PASSWORD, &["owner"]),
        );
        match cli {
            Ok(_) => assert_eq!(
                (panel.0, code(&panel.1)),
                (StatusCode::CONFLICT, "email_taken")
            ),
            Err(why) => {
                assert_eq!(panel.0, StatusCode::CREATED, "{why}");
                assert!(!why.contains("deadlock"), "{why}");
            }
        }
    }
}

fn staff_path(id: Uuid) -> String {
    format!("/api/v1/admin/staff/{id}")
}

/// Addresses that wait for a notice, with the account they belong to.
async fn notices(e: &Env) -> Vec<(Uuid, String, Option<String>)> {
    kit_db::sqlx::query_as(
        "SELECT n.user_id, n.kind, n.email FROM auth.contact_notices n
           JOIN kit_jobs.jobs j ON j.payload->>'notice_id' = n.id::text
          WHERE j.kind = 'auth.contact_changed_by_staff'",
    )
    .fetch_all(e.pool())
    .await
    .expect("notices")
}

#[tokio::test]
async fn a_new_staff_email_moves_the_sign_in_and_ends_everything_open() {
    let e = &env().await;
    let (_, bt) = owner(e, "boss@example.com").await;
    let (id, uri) = cli_staff(e, "old@example.com", &["support"]).await;
    let live = e
        .login("old@example.com", PASSWORD, &uri)
        .await
        .expect("sign-in");
    let login = json!({"email": "old@example.com", "password": PASSWORD});
    let (_, open, _) = e
        .call("POST", "/api/v1/auth/staff/login", Some(login), None)
        .await;
    assert!(open["challenge"].is_string(), "{open}");
    // Failed second factors belong to the account, not to the address.
    kit_db::sqlx::query(
        "INSERT INTO auth.rate_limits (key, window_start, count) VALUES ($1, now(), 3)",
    )
    .bind(format!("staff-2fa:{id}"))
    .execute(e.pool())
    .await
    .expect("count");

    let body = json!({"email": " New@Example.com ", "display_name": " Sara\u{200C}m "});
    let (st, v, _) = e
        .call("PATCH", &staff_path(id), Some(body), Some(&bt))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_no_secrets(&v);
    assert_eq!(v["id"], id.to_string());
    assert_eq!(v["email"], "new@example.com");
    assert_eq!(v["display_name"], "Sara\u{200C}m");
    assert_eq!(v["roles"], json!(["support"]));

    let (st, _, _) = e.call("GET", "/api/v1/me", None, Some(&live)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "the session ended");
    let challenges = "SELECT count(*) FROM auth.staff_challenges WHERE user_id = $1";
    assert_eq!(e.count(challenges, id).await, 0, "the open sign-in ended");
    let email_limits = "SELECT count(*) FROM auth.rate_limits WHERE key LIKE 'staff-email:%' AND key NOT LIKE '%:unknown'";
    assert_eq!(e.total(email_limits).await, 0, "the old address is free");
    let factor = format!("SELECT count FROM auth.rate_limits WHERE key = 'staff-2fa:{id}'");
    let failed: i32 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(factor))
        .fetch_one(e.pool())
        .await
        .expect("factor");
    assert_eq!(failed, 3);

    assert!(e.login("old@example.com", PASSWORD, &uri).await.is_none());
    let token = e
        .login("new@example.com", PASSWORD, &uri)
        .await
        .expect("the new address signs in with the same password and authenticator");
    let (_, me, _) = e.call("GET", "/api/v1/me", None, Some(&token)).await;
    assert_eq!(me["user"]["email"], "new@example.com", "{me}");

    assert_eq!(
        notices(e).await,
        [(id, "email".into(), Some("old@example.com".into()))]
    );
    let rows = cli_audits(e, "staff.update", id).await;
    assert_eq!(rows.len(), 1);
    let detail = rows[0].1.to_string();
    assert!(
        !detail.contains("old@") && !detail.contains("new@") && !detail.contains("Sara"),
        "{detail}"
    );
    assert_eq!(rows[0].1["sessions_revoked"], 1);
    assert_eq!(rows[0].1["display_name_changed"], true);
}

#[tokio::test]
async fn a_staff_edit_that_changes_only_the_name_or_nothing_leaves_the_sessions() {
    let e = &env().await;
    let (_, bt) = owner(e, "boss@example.com").await;
    let (id, live) = e.staff_session("old@example.com", &["support"]).await;
    let edit = |body: Value| {
        let bt = bt.clone();
        async move {
            e.call("PATCH", &staff_path(id), Some(body), Some(&bt))
                .await
        }
    };
    for body in [
        json!({}),
        json!({"email": null}),
        json!({"email": "OLD@example.com", "display_name": "old"}),
    ] {
        let (st, v, _) = edit(body).await;
        assert_eq!((st, &v["display_name"]), (StatusCode::OK, &json!("old")));
    }
    assert_eq!(e.audits("staff.update", id).await, 0);

    for (name, want) in [
        (json!("Sara"), json!("Sara")),
        (json!("  "), Value::Null),
        (json!("Sara"), json!("Sara")),
        (Value::Null, Value::Null),
    ] {
        let (st, v, _) = edit(json!({"display_name": name})).await;
        assert_eq!((st, &v["display_name"]), (StatusCode::OK, &want));
    }
    assert_eq!(e.audits("staff.update", id).await, 4);
    assert!(notices(e).await.is_empty());
    let (st, _, _) = e.call("GET", "/api/v1/me", None, Some(&live)).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn a_staff_edit_is_refused_without_changing_anything() {
    let e = &env().await;
    e.role("staff_admin", &["staff.manage", "admin.access"])
        .await;
    let (boss, bt) = owner(e, "boss@example.com").await;
    let (_, admin) = e.staff_session("sm@example.com", &["staff_admin"]).await;
    let id = e.staff("old@example.com", &["support"]).await;
    let c = e.customer("+989121234567", None).await;
    // An address somebody typed but never proved is taken as well.
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value) VALUES ($1, $2, 'email', 'cust@example.com')",
    )
    .bind(kit_db::new_id())
    .bind(c)
    .execute(e.pool())
    .await
    .expect("email");

    let new = json!({"email": "new@example.com"});
    for (target, token, body, status, want) in [
        (boss, &bt, new.clone(), 403, "self_action_denied"),
        (boss, &admin, new.clone(), 403, "escalation_denied"),
        (id, &admin, new.clone(), 403, "escalation_denied"),
        (c, &bt, new.clone(), 404, "not_found"),
        (Uuid::nil(), &bt, new.clone(), 404, "not_found"),
        (
            id,
            &bt,
            json!({"email": "boss@example.com", "display_name": "X"}),
            409,
            "email_taken",
        ),
        (
            id,
            &bt,
            json!({"email": "cust@example.com"}),
            409,
            "email_taken",
        ),
        (id, &bt, json!({"email": "no"}), 422, "validation_failed"),
        (
            id,
            &bt,
            json!({"display_name": "a\u{202E}b"}),
            422,
            "validation_failed",
        ),
        (
            id,
            &bt,
            json!({"display_name": "x".repeat(101)}),
            422,
            "validation_failed",
        ),
    ] {
        let (st, v, _) = e
            .call("PATCH", &staff_path(target), Some(body), Some(token))
            .await;
        assert_eq!((st.as_u16(), code(&v)), (status, want), "{v}");
    }
    let (st, _, _) = e
        .call(
            "PATCH",
            &staff_path(id),
            Some(json!({"roles": ["owner"]})),
            Some(&bt),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "unknown field");

    let row: (String, String, Option<String>) = kit_db::sqlx::query_as(
        "SELECT c.email, i.value, u.display_name FROM auth.users u
           JOIN auth.staff_credentials c ON c.user_id = u.id
           JOIN auth.identities i ON i.user_id = u.id WHERE u.id = $1",
    )
    .bind(id)
    .fetch_one(e.pool())
    .await
    .expect("row");
    assert_eq!(
        row,
        (
            "old@example.com".into(),
            "old@example.com".into(),
            Some("old".into())
        )
    );
    assert_eq!(e.audits("staff.update", id).await, 0);
    assert!(notices(e).await.is_empty());

    kit_db::sqlx::query("UPDATE auth.users SET status = 'deleted' WHERE id = $1")
        .bind(id)
        .execute(e.pool())
        .await
        .expect("delete");
    let (st, v, _) = e.call("PATCH", &staff_path(id), Some(new), Some(&bt)).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "invalid_state"));
}

#[tokio::test]
async fn cli_changes_the_email_of_an_only_owner() {
    let e = &env().await;
    let (id, uri) = cli_staff(e, "owner@example.com", &["owner"]).await;
    cli_staff(e, "other@example.com", &["support"]).await;
    e.session(id, "staff").await;
    let change =
        |from: &'static str, to: &'static str| mod_auth::change_staff_email(&e.auth, from, to);
    for (from, to) in [
        ("nobody@example.com", "new@example.com"),
        ("owner@example.com", "not-an-email"),
        ("owner@example.com", "OWNER@example.com"),
        ("owner@example.com", "other@example.com"),
    ] {
        assert!(change(from, to).await.is_err(), "{from} to {to}");
    }
    assert_eq!(e.audits("staff.update", id).await, 0);

    assert_eq!(change(" Owner@example.com", "New@example.com").await, Ok(1));
    assert!(e.login("new@example.com", PASSWORD, &uri).await.is_some());
    assert!(e.login("owner@example.com", PASSWORD, &uri).await.is_none());
    assert_eq!(notices(e).await.len(), 1);
    let rows = cli_audits(e, "staff.update", id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, mod_auth::CLI_ACTOR);
    assert_eq!(rows[0].1["via"], "cli");
    let text = rows[0].1.to_string();
    assert!(!text.contains("owner@") && !text.contains("new@"), "{text}");
}

#[tokio::test]
async fn the_cli_and_the_panel_swapping_two_addresses_do_not_deadlock() {
    let e = &env().await;
    let (_, t) = owner(e, "boss@example.com").await;
    let a = e.staff("a@example.com", &["support"]).await;
    let b = e.staff("b@example.com", &["support"]).await;
    for _ in 0..5 {
        let to_b = json!({"email": "b@example.com"});
        let path = staff_path(a);
        let (panel, cli) = tokio::join!(
            e.call("PATCH", &path, Some(to_b), Some(&t)),
            mod_auth::change_staff_email(&e.auth, "b@example.com", "a@example.com"),
        );
        assert_eq!(
            (panel.0, code(&panel.1)),
            (StatusCode::CONFLICT, "email_taken")
        );
        let why = cli.expect_err("the address is taken");
        assert!(!why.contains("deadlock"), "{why}");
    }
    assert_eq!(e.audits("staff.update", a).await, 0);
    assert_eq!(e.audits("staff.update", b).await, 0);
}

#[tokio::test]
async fn staff_emails_share_the_hourly_limit_of_customers_contacts() {
    let e = &env().await;
    let (boss, t) = owner(e, "boss@example.com").await;
    let id = e.staff("n0@example.com", &["support"]).await;
    let edit = async |body: Value| {
        let (st, _, _) = e.call("PATCH", &staff_path(id), Some(body), Some(&t)).await;
        st
    };
    for n in 1..=5 {
        let body = json!({"email": format!("n{n}@example.com")});
        assert_eq!(edit(body).await, StatusCode::OK);
    }
    let body = json!({"email": "n6@example.com", "display_name": "Sara"});
    assert_eq!(edit(body).await, StatusCode::TOO_MANY_REQUESTS);
    // The name has no limit, also next to the e-mail as it is.
    let body = json!({"email": "n5@example.com", "display_name": "Sara"});
    assert_eq!(edit(body).await, StatusCode::OK);
    let counted = "SELECT count(*) FROM auth.rate_limits
                    WHERE key = 'staff-contact:' || $1::text AND count = 5";
    assert_eq!(e.count(counted, boss).await, 1);
}
