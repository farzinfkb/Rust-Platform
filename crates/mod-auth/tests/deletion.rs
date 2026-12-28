//! Account deletion request, staff decision and data export.
//!
//! The other modules are stood in by a fake `AccountDataPort` the test can set (a blocker, a
//! failure, rows per user); the real ports against real tables are checked in app-server
//! (`account_deletion_tests.rs`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::type_complexity,
    reason = "a failed test should panic"
)]

#[path = "support/source_roles.rs"]
mod source_roles;

use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};

use async_trait::async_trait;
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
use ports::{
    PgConnection, PortError,
    account::{AccountDataPort, DeletionBlocker, ExportSection},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CSRF: &str = "csrf-test-token";
const CODE: &str = "123456";
const PERM: &str = "users.delete.manage";

/// Stands in for orders, wallet and the rest.
#[derive(Default)]
struct FakePort {
    blocker: Mutex<Option<DeletionBlocker>>,
    broken: AtomicBool,
    broken_anonymise: AtomicBool,
    anonymised: Mutex<Vec<Uuid>>,
    /// What each user's export section says (`orders` key).
    rows: Mutex<HashMap<Uuid, Value>>,
}

#[async_trait]
impl AccountDataPort for FakePort {
    async fn deletion_blocker(
        &self,
        _: &mut PgConnection,
        _: Uuid,
    ) -> Result<Option<DeletionBlocker>, PortError> {
        if self.broken.load(SeqCst) {
            return Err(PortError("broken".into()));
        }
        Ok(*self.blocker.lock().unwrap())
    }

    async fn anonymise(&self, _: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        if self.broken_anonymise.load(SeqCst) {
            return Err(PortError("broken".into()));
        }
        self.anonymised.lock().unwrap().push(user);
        Ok(())
    }

    async fn export(
        &self,
        _: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let data = self
            .rows
            .lock()
            .unwrap()
            .get(&user)
            .cloned()
            .unwrap_or(json!({"rows": [], "truncated": false}));
        Ok(vec![ExportSection {
            key: "orders",
            data,
        }])
    }
}

struct Env {
    db: TestDb,
    app: Router,
    port: Arc<FakePort>,
}

async fn env() -> Env {
    let db = source_roles::test_db().await;
    kit_jobs::migrate(db.db().pool()).await.expect("kit_jobs");
    let cfg = AuthConfig {
        server_key: [7u8; 32],
        production: false,
        secure_cookies: false,
        session_days: 30,
        otp: OtpPolicy {
            fixed_code: Some(CODE.into()),
            ..OtpPolicy::default()
        },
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
        known_permissions: vec!["admin.access".into(), PERM.into(), "users.view".into()],
        client_ip_header: "x-real-ip".into(),
        telegram: None,
    };
    let port = Arc::new(FakePort::default());
    let auth = Auth::new(db.db().clone(), cfg, Arc::new(MemorySender::default()))
        .expect("auth")
        .with_account_data(port.clone());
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
    Env { db, app, port }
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

    /// Cooldowns and hourly caps are not what a test is about.
    async fn clear_limits(&self) {
        kit_db::sqlx::query("DELETE FROM auth.rate_limits")
            .execute(self.pool())
            .await
            .expect("limits");
    }

    async fn customer(&self, phone: &str, name: &str) -> Uuid {
        let id = kit_db::new_id();
        kit_db::sqlx::query(
            "INSERT INTO auth.users (id, display_name, locale) VALUES ($1, $2, 'fa')",
        )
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
        kit_db::sqlx::query(
            "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = 'customer'",
        )
        .bind(id)
        .execute(self.pool())
        .await
        .expect("role");
        id
    }

    async fn session(&self, user: Uuid, kind: &str) -> String {
        let token = format!("tok-{}", kit_db::new_id().simple());
        kit_db::sqlx::query(
            "INSERT INTO auth.sessions (id, token_hash, user_id, kind, user_agent, expires_at)
             VALUES ($1, $2, $3, $4, 'Test Browser', now() + interval '1 day')",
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

    /// A staff member holding the deletion permission, with a staff session.
    async fn staff(&self, email: &str, perms: &[&str]) -> (Uuid, String) {
        let id = kit_db::new_id();
        kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, 'Staff')")
            .bind(id)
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
        let role = format!("role-{}", kit_db::new_id().simple());
        let perms: Vec<String> = perms.iter().map(|p| (*p).to_owned()).collect();
        kit_db::sqlx::query(
            "INSERT INTO auth.roles (id, name, staff, perms) VALUES ($1, $2, true, $3)",
        )
        .bind(kit_db::new_id())
        .bind(&role)
        .bind(perms)
        .execute(self.pool())
        .await
        .expect("role");
        kit_db::sqlx::query(
            "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = $2",
        )
        .bind(id)
        .bind(&role)
        .execute(self.pool())
        .await
        .expect("grant");
        let token = self.session(id, "staff").await;
        (id, token)
    }

    /// Asks for the code and files the request; the status and body of the last step.
    async fn file(&self, token: &str) -> (StatusCode, Value) {
        self.clear_limits().await;
        let (st, v, _) = self
            .call("POST", "/api/v1/me/deletion-request/otp", None, Some(token))
            .await;
        if st != StatusCode::OK {
            return (st, v);
        }
        let (st, v, _) = self
            .call(
                "POST",
                "/api/v1/me/deletion-request",
                Some(json!({"code": CODE})),
                Some(token),
            )
            .await;
        (st, v)
    }

    async fn count(&self, sql: &str, id: Uuid) -> i64 {
        kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(id)
            .fetch_one(self.pool())
            .await
            .expect("count")
    }

    async fn pending_request(&self, user: Uuid) -> Uuid {
        kit_db::sqlx::query_scalar(
            "SELECT id FROM auth.deletion_requests WHERE user_id = $1 AND status = 'pending'",
        )
        .bind(user)
        .fetch_one(self.pool())
        .await
        .expect("pending request")
    }
}

fn code(v: &Value) -> Option<&str> {
    v["error"]["code"].as_str()
}

#[tokio::test]
async fn a_fresh_code_is_required_and_only_a_deletion_code_counts() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;

    // Nobody signed in, a staff session, and no body: each refused for its own reason.
    let (st, v, _) = e
        .call("POST", "/api/v1/me/deletion-request/otp", None, None)
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNAUTHORIZED, Some("not_authenticated"))
    );
    let (staff, staff_token) = e.staff("boss@example.com", &[PERM]).await;
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": CODE})),
            Some(&staff_token),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, Some("customer_session_required"))
    );
    let _ = staff;
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({})),
            Some(&token),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed"))
    );

    // No code was asked for yet.
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": CODE})),
            Some(&token),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );

    // A sign-in code for the same phone does not complete a deletion request.
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "09121234567"})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": CODE})),
            Some(&token),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.deletion_requests WHERE user_id = $1",
            user
        )
        .await,
        0
    );

    // A wrong code, then the right one.
    e.clear_limits().await;
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request/otp",
            None,
            Some(&token),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["channel"], "sms");
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": "000000"})),
            Some(&token),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_invalid"))
    );
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": CODE})),
            Some(&token),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["status"], "pending");

    // The code is single use: it cannot file a second request.
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": CODE})),
            Some(&token),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("otp_expired"))
    );
}

#[tokio::test]
async fn every_blocker_refuses_with_its_own_code_and_leaves_the_code_usable() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    let cases = [
        (DeletionBlocker::OpenOrders, "deletion_open_orders"),
        (DeletionBlocker::UnpaidInvoices, "deletion_unpaid_invoices"),
        (DeletionBlocker::WalletBalance, "deletion_wallet_balance"),
        (DeletionBlocker::ResellerDebt, "deletion_reseller_debt"),
        (DeletionBlocker::OwnsWorkspace, "deletion_owns_workspace"),
    ];
    for (blocker, expected) in cases {
        // Refused before a code is even sent.
        *e.port.blocker.lock().unwrap() = Some(blocker);
        e.clear_limits().await;
        let (st, v, _) = e
            .call(
                "POST",
                "/api/v1/me/deletion-request/otp",
                None,
                Some(&token),
            )
            .await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::CONFLICT, Some(expected)),
            "{blocker:?}"
        );
    }

    // A blocker that appears between the code and the confirmation refuses the request too, and
    // the code is not used up.
    *e.port.blocker.lock().unwrap() = None;
    e.clear_limits().await;
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request/otp",
            None,
            Some(&token),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    for (blocker, expected) in cases {
        *e.port.blocker.lock().unwrap() = Some(blocker);
        let (st, v, _) = e
            .call(
                "POST",
                "/api/v1/me/deletion-request",
                Some(json!({"code": CODE})),
                Some(&token),
            )
            .await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::CONFLICT, Some(expected)),
            "{blocker:?}"
        );
        assert_eq!(
            e.count(
                "SELECT count(*) FROM auth.deletion_requests WHERE user_id = $1",
                user
            )
            .await,
            0
        );
    }
    *e.port.blocker.lock().unwrap() = None;
    let (st, v, _) = e
        .call(
            "POST",
            "/api/v1/me/deletion-request",
            Some(json!({"code": CODE})),
            Some(&token),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");

    // A module that cannot answer refuses (503), never guesses.
    let other = e.customer("+989351112233", "Ali").await;
    let other_token = e.session(other, "customer").await;
    e.port.broken.store(true, SeqCst);
    let (st, v) = e.file(&other_token).await;
    assert_eq!(
        (st, code(&v)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("deletion_unavailable")
        )
    );
}

#[tokio::test]
async fn staff_accounts_and_second_requests_are_refused() {
    let e = env().await;
    // A staff member in a customer session (same e-mail identity) is not deletable here.
    let (staff, _) = e.staff("support@example.com", &[]).await;
    let customer_session_of_staff = e.session(staff, "customer").await;
    let (st, v) = e.file(&customer_session_of_staff).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, Some("deletion_staff_account"))
    );

    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let (st, v) = e.file(&token).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, Some("deletion_already_requested"))
    );
}

#[tokio::test]
async fn the_customer_sees_cancels_and_refiles_the_request() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;

    let (st, v, _) = e
        .call("GET", "/api/v1/me/deletion-request", None, Some(&token))
        .await;
    assert_eq!((st, v["status"].as_str()), (StatusCode::OK, Some("none")));
    let (st, v, _) = e
        .call("DELETE", "/api/v1/me/deletion-request", None, Some(&token))
        .await;
    assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, Some("not_found")));

    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let (_, v, _) = e
        .call("GET", "/api/v1/me/deletion-request", None, Some(&token))
        .await;
    assert_eq!(v["status"], "pending");
    assert!(v["id"].is_string() && v["requested_at"].is_string());

    let (st, _, _) = e
        .call("DELETE", "/api/v1/me/deletion-request", None, Some(&token))
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (_, v, _) = e
        .call("GET", "/api/v1/me/deletion-request", None, Some(&token))
        .await;
    assert_eq!(v["status"], "none");
    // Cancelling changed nothing about the account.
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.identities WHERE user_id = $1",
            user
        )
        .await,
        1
    );
    // And a new request can be filed.
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn the_queue_needs_the_permission_and_decisions_need_a_reason() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let request = e.pending_request(user).await;

    // A customer session and a staff member without the permission are refused.
    let (st, v, _) = e
        .call("GET", "/api/v1/admin/deletion-requests", None, Some(&token))
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, Some("permission_denied"))
    );
    let (_, weak) = e.staff("viewer@example.com", &["users.view"]).await;
    for (method, path, body) in [
        ("GET", "/api/v1/admin/deletion-requests".to_owned(), None),
        (
            "POST",
            format!("/api/v1/admin/deletion-requests/{request}/approve"),
            Some(json!({"reason": "verified by phone"})),
        ),
        (
            "POST",
            format!("/api/v1/admin/deletion-requests/{request}/reject"),
            Some(json!({"reason": "not yours"})),
        ),
    ] {
        let (st, v, _) = e.call(method, &path, body, Some(&weak)).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::FORBIDDEN, Some("permission_denied")),
            "{path}"
        );
    }

    let (staff, boss) = e.staff("boss@example.com", &[PERM]).await;
    let (st, v, _) = e
        .call("GET", "/api/v1/admin/deletion-requests", None, Some(&boss))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["count"], 1);
    let row = &v["results"][0];
    assert_eq!(row["id"], request.to_string());
    assert_eq!(row["user_id"], user.to_string());
    assert_eq!(row["status"], "pending");
    assert_eq!(row["customer_name"], "Sara");
    assert_eq!(row["customer_contact"], "0912***4567");
    // The raw JSON never holds the full number.
    let raw = v.to_string();
    assert!(
        !raw.contains("09121234567") && !raw.contains("989121234567"),
        "{raw}"
    );

    let (st, v, _) = e
        .call(
            "GET",
            "/api/v1/admin/deletion-requests?status=nope",
            None,
            Some(&boss),
        )
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed"))
    );
    let (_, v, _) = e
        .call(
            "GET",
            "/api/v1/admin/deletion-requests?status=approved",
            None,
            Some(&boss),
        )
        .await;
    assert_eq!(v["count"], 0);

    for verb in ["approve", "reject"] {
        for reason in ["", "   ", "ab"] {
            let (st, v, _) = e
                .call(
                    "POST",
                    &format!("/api/v1/admin/deletion-requests/{request}/{verb}"),
                    Some(json!({"reason": reason})),
                    Some(&boss),
                )
                .await;
            assert_eq!(
                (st, code(&v)),
                (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed")),
                "{verb} {reason:?}"
            );
        }
        let (st, v, _) = e
            .call(
                "POST",
                &format!(
                    "/api/v1/admin/deletion-requests/{}/{verb}",
                    kit_db::new_id()
                ),
                Some(json!({"reason": "no such request"})),
                Some(&boss),
            )
            .await;
        assert_eq!((st, code(&v)), (StatusCode::NOT_FOUND, Some("not_found")));
    }
    // Nothing was decided.
    assert_eq!(e.pending_request(user).await, request);
    let _ = staff;
}

#[tokio::test]
async fn approval_anonymises_the_user_and_the_account_cannot_sign_in_again() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    let other_device = e.session(user, "customer").await;
    // Leftovers that must go with the account.
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, 'telegram', '555001', now())",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .execute(e.pool())
    .await
    .unwrap();
    // A sign-in code of the phone, a code sent to a contact that belongs to nobody, and Telegram
    // sign-ins; one of each is somebody else's and stays.
    kit_db::sqlx::query(
        "INSERT INTO auth.otp_challenges (id, kind, value, code_hash, expires_at, user_id) VALUES
           (gen_random_uuid(), 'phone', '+989121234567', '\\x00', now(), NULL),
           (gen_random_uuid(), 'email', 'next@example.com', '\\x00', now(), $1),
           (gen_random_uuid(), 'email', 'stranger@example.com', '\\x00', now(), NULL)",
    )
    .bind(user)
    .execute(e.pool())
    .await
    .unwrap();
    kit_db::sqlx::query(
        "INSERT INTO auth.telegram_logins (id, token_hash, browser_hash, telegram_id, display_name, expires_at)
         VALUES (gen_random_uuid(), 'a', 'a', 555001, 'Sara', now()),
                (gen_random_uuid(), 'b', 'b', 555002, 'Other', now())",
    )
    .execute(e.pool())
    .await
    .unwrap();
    let stranger = e.customer("+989120000001", "Stranger").await;
    kit_db::sqlx::query(
        "INSERT INTO auth.google_logins
                (id, state_hash, browser_hash, nonce_hash, verifier_sealed, purpose, user_id, expires_at)
         SELECT gen_random_uuid(), u::text::bytea, 'b', 'n', 'v', 'link', u, now() + interval '1 hour'
           FROM unnest(ARRAY[$1, $2]) u",
    )
    .bind(user)
    .bind(stranger)
    .execute(e.pool())
    .await
    .unwrap();
    // A passkey from the time the user was staff, and one of somebody else.
    kit_db::sqlx::query(
        "INSERT INTO auth.webauthn_credentials
                (id, user_id, credential_id, nickname, passkey, backup_eligible, backup_state)
         SELECT gen_random_uuid(), u, u::text::bytea, 'Key', '{}', false, false
           FROM unnest(ARRAY[$1, $2]) u",
    )
    .bind(user)
    .bind(stranger)
    .execute(e.pool())
    .await
    .unwrap();
    // Everything of a sign-in with a password, of both.
    for sql in [
        "INSERT INTO auth.member_passwords (user_id, password_hash, imported)
         SELECT u, 'hash', false FROM unnest(ARRAY[$1, $2]) u",
        "INSERT INTO auth.member_password_resets (user_id, requested_at, expires_at)
         SELECT u, now(), now() + interval '1 hour' FROM unnest(ARRAY[$1, $2]) u",
        "INSERT INTO auth.member_totp (user_id, secret_sealed)
         SELECT u, 'sealed' FROM unnest(ARRAY[$1, $2]) u",
        "INSERT INTO auth.member_backup_codes (user_id, code_hash)
         SELECT u, 'code' FROM unnest(ARRAY[$1, $2]) u",
        "INSERT INTO auth.member_devices (token_hash, user_id, expires_at)
         SELECT u::text::bytea, u, now() + interval '1 hour' FROM unnest(ARRAY[$1, $2]) u",
        "INSERT INTO auth.member_challenges (token_hash, user_id, expires_at, throttle_keys)
         SELECT u::text::bytea, u, now() + interval '1 hour', '{}' FROM unnest(ARRAY[$1, $2]) u",
    ] {
        kit_db::sqlx::query(sql)
            .bind(user)
            .bind(stranger)
            .execute(e.pool())
            .await
            .expect(sql);
    }
    let notice = kit_db::new_id();
    kit_db::sqlx::query(
        "INSERT INTO auth.contact_notices (id, user_id, kind, email) VALUES ($1, $2, 'phone', 'sara@example.com')",
    )
    .bind(notice)
    .bind(user)
    .execute(e.pool())
    .await
    .unwrap();
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let request = e.pending_request(user).await;
    let (boss_id, boss) = e.staff("boss@example.com", &[PERM]).await;

    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/deletion-requests/{request}/approve"),
            Some(json!({"reason": "identity confirmed by phone call"})),
            Some(&boss),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "approved");
    assert_eq!(v["decided_by"], boss_id.to_string());
    // The Telegram link going away is announced once, with the user id only.
    let unlinked: Vec<kit_db::sqlx::types::JsonValue> = kit_db::sqlx::query_scalar(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = 'auth.telegram_unlinked'",
    )
    .fetch_all(e.pool())
    .await
    .unwrap();
    assert_eq!(unlinked.len(), 1);
    assert_eq!(unlinked[0], json!({"user_id": user}));
    // The queue answer no longer carries who the customer was.
    let obj = v.as_object().expect("object");
    assert!(!obj.contains_key("customer_name") && !obj.contains_key("customer_contact"));
    let raw = v.to_string();
    assert!(
        !raw.contains("Sara") && !raw.contains("9121234567"),
        "{raw}"
    );

    // The user row is a tombstone; every personal row of the module is gone.
    let (name, locale, status, deleted_at): (
        Option<String>,
        Option<String>,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = kit_db::sqlx::query_as(
        "SELECT display_name, locale, status, deleted_at FROM auth.users WHERE id = $1",
    )
    .bind(user)
    .fetch_one(e.pool())
    .await
    .unwrap();
    assert_eq!((name, locale, status.as_str()), (None, None, "deleted"));
    assert!(deleted_at.is_some());
    for sql in [
        "SELECT count(*) FROM auth.identities WHERE user_id = $1",
        "SELECT count(*) FROM auth.sessions WHERE user_id = $1",
        "SELECT count(*) FROM auth.user_roles WHERE user_id = $1",
        "SELECT count(*) FROM auth.api_tokens WHERE user_id = $1",
    ] {
        assert_eq!(e.count(sql, user).await, 0, "{sql}");
    }
    let codes: Vec<String> = kit_db::sqlx::query_scalar("SELECT value FROM auth.otp_challenges")
        .fetch_all(e.pool())
        .await
        .unwrap();
    assert_eq!(codes, ["stranger@example.com"]);
    let telegram: Vec<i64> =
        kit_db::sqlx::query_scalar("SELECT telegram_id FROM auth.telegram_logins")
            .fetch_all(e.pool())
            .await
            .unwrap();
    assert_eq!(telegram, [555_002]);
    let google: Vec<Uuid> = kit_db::sqlx::query_scalar("SELECT user_id FROM auth.google_logins")
        .fetch_all(e.pool())
        .await
        .unwrap();
    assert_eq!(google, [stranger]);
    let passkeys: Vec<Uuid> =
        kit_db::sqlx::query_scalar("SELECT user_id FROM auth.webauthn_credentials")
            .fetch_all(e.pool())
            .await
            .unwrap();
    assert_eq!(passkeys, [stranger]);
    for sql in [
        "SELECT user_id FROM auth.member_passwords",
        "SELECT user_id FROM auth.member_password_resets",
        "SELECT user_id FROM auth.member_totp",
        "SELECT user_id FROM auth.member_backup_codes",
        "SELECT user_id FROM auth.member_devices",
        "SELECT user_id FROM auth.member_challenges",
    ] {
        let left: Vec<Uuid> = kit_db::sqlx::query_scalar(sql)
            .fetch_all(e.pool())
            .await
            .expect(sql);
        assert_eq!(left, [stranger], "{sql}");
    }
    let leftover: Option<String> =
        kit_db::sqlx::query_scalar("SELECT email FROM auth.contact_notices WHERE id = $1")
            .bind(notice)
            .fetch_one(e.pool())
            .await
            .unwrap();
    assert!(leftover.is_none());
    // Every module was asked to anonymise exactly this user, and the decision is audited.
    assert_eq!(*e.port.anonymised.lock().unwrap(), vec![user]);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.admin_audit WHERE action = 'user.deletion_approved' AND target_id = $1",
            user
        )
        .await,
        1
    );
    let reason: String = kit_db::sqlx::query_scalar(
        "SELECT detail->>'reason' FROM auth.admin_audit WHERE target_id = $1",
    )
    .bind(user)
    .fetch_one(e.pool())
    .await
    .unwrap();
    assert_eq!(reason, "identity confirmed by phone call");

    // Both sessions are dead.
    for t in [&token, &other_device] {
        let (st, _, _) = e.call("GET", "/api/v1/me", None, Some(t)).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    // Signing in with the old phone does not bring the account back: it is a new, empty account.
    e.clear_limits().await;
    let (st, _, _) = e
        .call(
            "POST",
            "/api/v1/auth/otp/request",
            Some(json!({"phone": "09121234567"})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, me, _) = e
        .call(
            "POST",
            "/api/v1/auth/otp/verify",
            Some(json!({"phone": "09121234567", "code": CODE})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_ne!(me["user"]["id"], user.to_string());
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.identities WHERE user_id = $1",
            user
        )
        .await,
        0
    );

    // The same request cannot be decided twice.
    for verb in ["approve", "reject"] {
        let (st, v, _) = e
            .call(
                "POST",
                &format!("/api/v1/admin/deletion-requests/{request}/{verb}"),
                Some(json!({"reason": "second decision"})),
                Some(&boss),
            )
            .await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::CONFLICT, Some("invalid_state"))
        );
    }
}

#[tokio::test]
async fn a_contact_change_racing_the_approval_leaves_no_contact_on_the_erased_account() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let request = e.pending_request(user).await;
    let (_, boss) = e.staff("boss@example.com", &[PERM]).await;
    e.clear_limits().await;
    let phone = json!({"phone": "09351112233"});
    let (st, v, _) = e
        .call("POST", "/api/v1/me/contact/otp", Some(phone), Some(&token))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");

    // The approval has started and waits for the identity; the change arrives meanwhile.
    let mut hold = e.pool().begin().await.unwrap();
    kit_db::sqlx::query("SELECT 1 FROM auth.identities WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *hold)
        .await
        .unwrap();
    let path = format!("/api/v1/admin/deletion-requests/{request}/approve");
    let (approved, changed, ()) = tokio::join!(
        e.call(
            "POST",
            &path,
            Some(json!({"reason": "confirmed by phone"})),
            Some(&boss)
        ),
        async {
            e.db.wait_for_locks(1).await;
            e.call(
                "POST",
                "/api/v1/me/contact/verify",
                Some(json!({"phone": "09351112233", "code": CODE})),
                Some(&token),
            )
            .await
        },
        async {
            e.db.wait_for_locks(2).await;
            hold.commit().await.unwrap();
        }
    );
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    assert_eq!(changed.0, StatusCode::UNAUTHORIZED, "{}", changed.1);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.identities WHERE user_id = $1",
            user
        )
        .await,
        0
    );
}

#[tokio::test]
async fn a_profile_change_racing_the_approval_writes_nothing_on_the_erased_account() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let request = e.pending_request(user).await;
    let (_, boss) = e.staff("boss@example.com", &[PERM]).await;
    e.clear_limits().await;

    // The approval has started and waits for the identity; the new name arrives meanwhile.
    let mut hold = e.pool().begin().await.unwrap();
    kit_db::sqlx::query("SELECT 1 FROM auth.identities WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *hold)
        .await
        .unwrap();
    let path = format!("/api/v1/admin/deletion-requests/{request}/approve");
    let (approved, changed, ()) = tokio::join!(
        e.call(
            "POST",
            &path,
            Some(json!({"reason": "confirmed by phone"})),
            Some(&boss)
        ),
        async {
            e.db.wait_for_locks(1).await;
            e.call(
                "PATCH",
                "/api/v1/me",
                Some(json!({"display_name": "Sara Again"})),
                Some(&token),
            )
            .await
        },
        async {
            e.db.wait_for_locks(2).await;
            hold.commit().await.unwrap();
        }
    );
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    assert_eq!(changed.0, StatusCode::UNAUTHORIZED, "{}", changed.1);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.users WHERE id = $1 AND display_name LIKE 'Sara%'",
            user
        )
        .await,
        0
    );
}

#[tokio::test]
async fn approval_rechecks_blockers_and_is_all_or_nothing() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let request = e.pending_request(user).await;
    let (_, boss) = e.staff("boss@example.com", &[PERM]).await;
    let approve = format!("/api/v1/admin/deletion-requests/{request}/approve");
    let body = json!({"reason": "customer asked twice"});

    // A debt that appeared after the request stops the approval.
    *e.port.blocker.lock().unwrap() = Some(DeletionBlocker::ResellerDebt);
    let (st, v, _) = e
        .call("POST", &approve, Some(body.clone()), Some(&boss))
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, Some("deletion_reseller_debt"))
    );
    *e.port.blocker.lock().unwrap() = None;

    // A module that fails while anonymising rolls everything back, the auth part included.
    e.port.broken_anonymise.store(true, SeqCst);
    let (st, v, _) = e
        .call("POST", &approve, Some(body.clone()), Some(&boss))
        .await;
    assert_eq!(
        (st, code(&v)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("deletion_unavailable")
        )
    );
    e.port.broken_anonymise.store(false, SeqCst);

    let status: String = kit_db::sqlx::query_scalar("SELECT status FROM auth.users WHERE id = $1")
        .bind(user)
        .fetch_one(e.pool())
        .await
        .unwrap();
    assert_eq!(status, "active");
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.identities WHERE user_id = $1",
            user
        )
        .await,
        1
    );
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.sessions WHERE user_id = $1",
            user
        )
        .await,
        1
    );
    assert_eq!(e.pending_request(user).await, request);
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.admin_audit WHERE target_id = $1",
            user
        )
        .await,
        0
    );

    // With the module healthy again the same request goes through.
    let (st, v, _) = e.call("POST", &approve, Some(body), Some(&boss)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn rejection_leaves_the_account_unchanged() {
    let e = env().await;
    let user = e.customer("+989121234567", "Sara").await;
    let token = e.session(user, "customer").await;
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
    let request = e.pending_request(user).await;
    let (boss_id, boss) = e.staff("boss@example.com", &[PERM]).await;

    let snapshot = || async {
        let row: (Option<String>, Option<String>, String) = kit_db::sqlx::query_as(
            "SELECT display_name, locale, status FROM auth.users WHERE id = $1",
        )
        .bind(user)
        .fetch_one(e.pool())
        .await
        .unwrap();
        let identities: Vec<(String, String)> = kit_db::sqlx::query_as(
            "SELECT kind, value FROM auth.identities WHERE user_id = $1 ORDER BY kind",
        )
        .bind(user)
        .fetch_all(e.pool())
        .await
        .unwrap();
        let sessions = e
            .count(
                "SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL",
                user,
            )
            .await;
        let roles = e
            .count(
                "SELECT count(*) FROM auth.user_roles WHERE user_id = $1",
                user,
            )
            .await;
        (row, identities, sessions, roles)
    };
    let before = snapshot().await;

    let (st, v, _) = e
        .call(
            "POST",
            &format!("/api/v1/admin/deletion-requests/{request}/reject"),
            Some(json!({"reason": "an order is still being fulfilled"})),
            Some(&boss),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "rejected");
    assert_eq!(v["decided_by"], boss_id.to_string());

    assert_eq!(snapshot().await, before);
    assert!(e.port.anonymised.lock().unwrap().is_empty());
    assert_eq!(
        e.count(
            "SELECT count(*) FROM auth.admin_audit WHERE action = 'user.deletion_rejected' AND target_id = $1",
            user
        )
        .await,
        1
    );
    // The session still works; the customer reads the staff reason and may ask again.
    let (st, v, _) = e
        .call("GET", "/api/v1/me/deletion-request", None, Some(&token))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["status"], "rejected");
    assert_eq!(v["reason"], "an order is still being fulfilled");
    assert_eq!(e.file(&token).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn the_export_holds_only_the_callers_data_and_is_limited_to_once_an_hour() {
    let e = env().await;
    let sara = e.customer("+989121234567", "Sara").await;
    let ali = e.customer("+989351112233", "Ali").await;
    e.port.rows.lock().unwrap().insert(
        sara,
        json!({"rows": [{"number": "SARA-1"}], "truncated": false}),
    );
    e.port.rows.lock().unwrap().insert(
        ali,
        json!({"rows": [{"number": "ALI-1"}], "truncated": false}),
    );
    let sara_token = e.session(sara, "customer").await;
    let ali_token = e.session(ali, "customer").await;

    let (st, v, h) = e
        .call("GET", "/api/v1/me/export", None, Some(&sara_token))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        h[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert_eq!(v["version"], 1);
    assert_eq!(v["user_id"], sara.to_string());
    assert_eq!(v["profile"]["display_name"], "Sara");
    assert_eq!(v["profile"]["identities"][0]["value"], "+989121234567");
    assert_eq!(v["orders"]["rows"][0]["number"], "SARA-1");
    let text = v.to_string();
    assert!(!text.contains("ALI-1") && !text.contains("Ali") && !text.contains("+989351112233"));

    // The second download within the hour is refused with Retry-After.
    let (st, v, h) = e
        .call("GET", "/api/v1/me/export", None, Some(&sara_token))
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
    );
    let wait: u64 = h[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=3600).contains(&wait), "{wait}");

    // The limit is per customer: Ali is not held back by Sara's download, and gets his own data.
    let (st, v, _) = e
        .call("GET", "/api/v1/me/export", None, Some(&ali_token))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["orders"]["rows"][0]["number"], "ALI-1");
    assert!(!v.to_string().contains("SARA-1"));

    // After the window the download works again.
    kit_db::sqlx::query(
        "UPDATE auth.rate_limits SET window_start = now() - interval '61 minutes' WHERE key = $1",
    )
    .bind(format!("me-export:{sara}"))
    .execute(e.pool())
    .await
    .unwrap();
    let (st, _, _) = e
        .call("GET", "/api/v1/me/export", None, Some(&sara_token))
        .await;
    assert_eq!(st, StatusCode::OK);

    // Anonymous and staff callers get nothing.
    let (st, _, _) = e.call("GET", "/api/v1/me/export", None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (_, staff_token) = e.staff("boss@example.com", &[PERM]).await;
    let (st, v, _) = e
        .call("GET", "/api/v1/me/export", None, Some(&staff_token))
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::FORBIDDEN, Some("customer_session_required"))
    );
}

#[tokio::test]
async fn an_email_only_customer_shows_a_masked_email_never_the_full_address() {
    let e = env().await;
    let user = kit_db::new_id();
    kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, 'Aria')")
        .bind(user)
        .execute(e.pool())
        .await
        .unwrap();
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, 'email', 'alice@example.com', now())",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .execute(e.pool())
    .await
    .unwrap();
    kit_db::sqlx::query("INSERT INTO auth.deletion_requests (id, user_id) VALUES ($1, $2)")
        .bind(kit_db::new_id())
        .bind(user)
        .execute(e.pool())
        .await
        .unwrap();
    let (_, boss) = e.staff("boss@example.com", &[PERM]).await;
    let (st, v, _) = e
        .call("GET", "/api/v1/admin/deletion-requests", None, Some(&boss))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let row = &v["results"][0];
    assert_eq!(row["customer_name"], "Aria");
    assert_eq!(row["customer_contact"], "a***@example.com");
    assert!(!v.to_string().contains("alice"), "{v}");
}
