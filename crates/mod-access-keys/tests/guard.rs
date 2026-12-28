#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! The guard: who gets through, what programs are told, and what the log says about it.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum::http::{StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use axum::{Json, Router};
use common::{Answer, Seen, World, ask, format, new_key, steady_minute};
use kit_api::Principal;
use kit_http::ApiError;
use kit_kv::{KeyValue, MemoryKeyValue, PgKeyValue};
use kit_tenant::TableRegistry;
use kit_tenant::audit::SqlAudit;
use mod_access_keys::{
    CallNote, CreatedKey, KeyCaller, KeyGuard, KeyLimits, NewKey, Outcome, Surface, key_layer,
    refuse_keys,
};
use mod_tenancy::ScopeId;
use ports::account::AccountDataPort as _;
use serde_json::json;

const IP: &str = "x-real-ip";
const WIDE: KeyLimits = KeyLimits {
    per_key: 1000,
    per_workspace: 1000,
    unknown_per_client: 1000,
};

/// The routes of a surface behind the guard.
fn app(w: &World, limits: KeyLimits, surface: Surface, counters: &Arc<dyn KeyValue>) -> Router {
    let db = w.test.db().clone();
    let guard = KeyGuard::new(w.keys.clone(), db, counters.clone(), surface, limits, IP);
    let whoami = async |Extension(who): Extension<Principal>,
                        Extension(key): Extension<KeyCaller>| {
        assert_eq!(key.grant().scope(), key.workspace);
        Json(json!({
            "user": who.user_id, "permissions": who.permissions, "token": who.via_token,
            "key": key.key, "name": key.name,
        }))
    };
    let noted = async |Extension(note): Extension<CallNote>| {
        note.set(|note| {
            note.action = Some("tools/call contacts_edit".to_owned());
            note.args = Some(json!({"name": "Sara", "password": "x"}));
            note.before = Some(json!({"name": "Sarah"}));
            note.target_id = Some("c1".to_owned());
            note.outcome = Some(Outcome::Preview);
        });
        "done"
    };
    let refused = async || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_denied",
            "Missing permission: x",
        )
    };
    let refused_tool = async |Extension(note): Extension<CallNote>| {
        note.set(|note| {
            note.action = Some("tools/call contacts_delete".to_owned());
            note.target_id = Some("c1".to_owned());
        });
        ApiError::new(StatusCode::FORBIDDEN, "permission_denied", "x")
    };
    let nameless = async |Extension(note): Extension<CallNote>| {
        note.set(|note| note.action = Some("\0".to_owned()));
    };
    let panics = async || -> StatusCode { panic!("a handler that panics") };
    let broken = async || ApiError::new(StatusCode::CONFLICT, "taken", "Taken");
    let slow = async |Extension(note): Extension<CallNote>| {
        note.set(|note| note.target_id = Some("half".to_owned()));
        std::future::pending::<()>().await;
    };
    Router::new()
        .route("/whoami", get(whoami))
        .route("/contacts/{id}", get(async || "a contact"))
        .route("/noted", get(noted))
        .route("/refused", get(refused))
        .route("/refused/tool", get(refused_tool))
        .route("/nameless", get(nameless))
        .route("/panics", get(panics))
        .route("/broken", get(broken))
        .route("/slow", get(slow))
        .layer(from_fn_with_state(guard, key_layer))
}

struct Shop {
    w: World,
    app: Router,
    counters: Arc<dyn KeyValue>,
    ann: kit_db::Uuid,
    shop: ScopeId,
    made: CreatedKey,
    bearer: String,
}

impl Shop {
    async fn new(limits: KeyLimits) -> Self {
        let w = World::new().await;
        let (ann, shop) = w.workspace().await;
        let made = w.create(shop, ann, new_key(&["read", "write"])).await;
        let made = made.unwrap();
        let counters: Arc<dyn KeyValue> = Arc::new(MemoryKeyValue::new());
        let app = app(&w, limits, Surface::Api, &counters);
        let bearer = format!("Bearer {}", made.token.expose());
        steady_minute().await;
        Self {
            w,
            app,
            counters,
            ann,
            shop,
            made,
            bearer,
        }
    }

    async fn get(&self, path: &str) -> Answer {
        let headers = [("authorization", self.bearer.as_str()), (IP, "192.0.2.7")];
        ask(&self.app, path, &headers).await
    }

    /// The one line of the key, which is written after the call is gone.
    async fn late_line(&self) -> mod_access_keys::Call {
        for _ in 0..100 {
            let mut calls = self.w.calls(self.shop, self.made.key.id).await;
            if let Some(only) = calls.pop() {
                assert!(calls.is_empty(), "{calls:?}");
                return only;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no line")
    }

    /// Outcome, status and error code of the lines, the newest first.
    async fn log(&self) -> Vec<(Outcome, Option<i16>, String)> {
        let calls = self.w.calls(self.shop, self.made.key.id).await;
        let of = |call: mod_access_keys::Call| {
            (
                call.outcome,
                call.status,
                call.error_code.unwrap_or_default(),
            )
        };
        calls.into_iter().map(of).collect()
    }
}

#[tokio::test]
async fn a_key_calls_in_the_name_of_its_creator() {
    let s = Shop::new(WIDE).await;
    let answer = s.get("/whoami").await;
    let body: serde_json::Value = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(
        body,
        json!({
            "user": s.ann, "permissions": ["read", "write"], "token": true,
            "key": s.made.key.id, "name": "Till",
        })
    );
    assert_eq!(answer.header("ratelimit-limit"), "1000");
    assert_eq!(answer.header("ratelimit-remaining"), "999");
    assert!(answer.header("ratelimit-reset").parse::<u8>().unwrap() <= 60);

    // The line is there when the answer is, names the route and not the address, and the use is noted.
    s.get("/contacts/sara@example.test?q=secret").await;
    let calls = s.w.calls(s.shop, s.made.key.id).await;
    let actions: Vec<_> = calls.iter().map(|call| call.action.as_str()).collect();
    assert_eq!(actions, ["GET /contacts/{id}", "GET /whoami"]);
    let last = &calls[0];
    assert_eq!((last.outcome, last.status), (Outcome::Ok, Some(200)));
    assert_eq!((last.actor, last.surface), (s.ann, Surface::Api));
    assert_eq!(last.ip.as_deref(), Some("192.0.2.7"));
    let list = s.w.keys.list(&mut *s.w.conn().await, s.shop, None, 1).await;
    let key = &list.unwrap()[0].0;
    assert!(key.last_used_at.is_some());
    assert_eq!(key.last_used_ip.as_deref(), Some("192.0.2.7"));
}

#[tokio::test]
async fn a_key_loses_what_its_creator_loses() {
    let s = Shop::new(WIDE).await;
    let lead = s.w.member(s.shop, &["read", "write", "keys"]).await;
    let made = s.w.create(s.shop, lead, new_key(&["read", "write"])).await;
    let bearer = format!("Bearer {}", made.unwrap().token.expose());
    let whoami = async || ask(&s.app, "/whoami", &[("authorization", &bearer)]).await;
    let set = async |list: &str| {
        let sql =
            format!("UPDATE tenancy.members SET permissions = '{list}' WHERE user_id = '{lead}'");
        s.w.exec(&sql).await;
    };
    set("{read,keys}").await;
    let less = whoami().await;
    assert!(less.body.contains(r#""permissions":["read"]"#), "{less:?}");
    set("{read,write}").await;
    assert!(whoami().await.is(401, "api_key_orphaned"));
    set("{read,write,keys}").await;
    assert_eq!(whoami().await.status, StatusCode::OK);
    s.w.exec(&format!(
        "UPDATE people SET status = 'blocked' WHERE id = '{lead}'"
    ))
    .await;
    assert!(whoami().await.is(401, "api_key_orphaned"));
}

#[tokio::test]
async fn an_ended_key_says_why_and_a_suspended_workspace_too() {
    let s = Shop::new(WIDE).await;
    s.w.suspend(s.shop).await;
    assert!(s.get("/whoami").await.is(403, "workspace_suspended"));
    s.w.exec("UPDATE access_keys.keys SET expires_at = now()")
        .await;
    let expired = s.get("/whoami").await;
    assert!(expired.is(401, "api_key_expired"), "{expired:?}");
    let wanted = r#"Bearer realm="api", error="invalid_token""#;
    assert_eq!(expired.header("www-authenticate"), wanted);
    s.w.exec("UPDATE access_keys.keys SET revoked_at = now()")
        .await;
    assert!(s.get("/whoami").await.is(401, "api_key_revoked"));
    // One line for each kind, however often it is tried.
    s.get("/whoami").await;
    let failed = |status, code: &str| (Outcome::AuthFailed, Some(status), code.to_owned());
    let want = [
        failed(401, "api_key_revoked"),
        failed(401, "api_key_expired"),
        failed(403, "workspace_suspended"),
    ];
    assert_eq!(s.log().await, want);
}

#[tokio::test]
async fn tokens_that_name_no_key_count_against_their_network_only() {
    let s = Shop::new(KeyLimits {
        unknown_per_client: 2,
        ..WIDE
    })
    .await;
    let unknown = format!("Bearer acme_00000000_{}", "A".repeat(43));
    let cut = &s.bearer[..s.bearer.len() - 1];
    let from = async |ip: &str, token: &str| {
        ask(&s.app, "/whoami", &[("authorization", token), (IP, ip)]).await
    };
    assert!(
        from("2001:db8::1", &unknown)
            .await
            .is(401, "invalid_api_key")
    );
    assert!(from("2001:db8::2", cut).await.is(401, "invalid_api_key"));
    let limited = from("2001:db8::3", "Basic eA==").await;
    assert!(limited.is(429, "rate_limited"), "{limited:?}");
    assert!(limited.header("retry-after").parse::<u8>().unwrap() <= 60);
    assert!(
        from("2001:db8:0:1::1", &unknown)
            .await
            .is(401, "invalid_api_key")
    );
    // A key that works gets through beside them.
    assert_eq!(from("2001:db8::1", &s.bearer).await.status, StatusCode::OK);

    // Two tokens are none, and so is no token at all.
    let two = [("authorization", s.bearer.as_str()); 2];
    assert!(
        ask(&s.app, "/whoami", &two)
            .await
            .is(401, "invalid_api_key")
    );
    assert!(ask(&s.app, "/whoami", &[]).await.is(401, "invalid_api_key"));
    assert_eq!(s.log().await.len(), 1);
}

#[tokio::test]
async fn a_key_and_a_workspace_have_limits() {
    let s = Shop::new(KeyLimits {
        per_key: 2,
        per_workspace: 3,
        ..WIDE
    })
    .await;
    for left in ["1", "0"] {
        assert_eq!(s.get("/whoami").await.header("ratelimit-remaining"), left);
    }
    for _ in 0..3 {
        let over = s.get("/whoami").await;
        assert!(over.is(429, "rate_limited"));
        assert_eq!(over.header("ratelimit-limit"), "2");
        assert_eq!(over.header("retry-after"), over.header("ratelimit-reset"));
    }
    let limited = (Outcome::RateLimited, Some(429), "rate_limited".to_owned());
    let log = s.log().await;
    assert_eq!((log.len(), &log[0]), (3, &limited));

    // What the first key was refused did not count for the workspace: one call is left for the second.
    let made = s.w.create(s.shop, s.ann, new_key(&["read"])).await.unwrap();
    let bearer = format!("Bearer {}", made.token.expose());
    let second = async || ask(&s.app, "/whoami", &[("authorization", &bearer)]).await;
    assert_eq!(second().await.status, StatusCode::OK);
    let over = second().await;
    assert!(over.is(429, "rate_limited"));
    assert_eq!(over.header("ratelimit-limit"), "3");

    // Another workspace has its own.
    let (bob, other) = s.w.workspace().await;
    let made = s.w.create(other, bob, new_key(&["read"])).await.unwrap();
    let bearer = format!("Bearer {}", made.token.expose());
    let other = ask(&s.app, "/whoami", &[("authorization", &bearer)]).await;
    assert_eq!(other.status, StatusCode::OK);
}

#[tokio::test]
async fn a_key_works_on_its_surface() {
    let s = Shop::new(WIDE).await;
    let tools = app(&s.w, WIDE, Surface::Mcp, &s.counters);
    let headers = [("authorization", s.bearer.as_str())];
    let refused = ask(&tools, "/whoami", &headers).await;
    assert!(refused.is(403, "key_surface_not_allowed"), "{refused:?}");
    assert_eq!(refused.header("ratelimit-remaining"), "999");
    let calls = s.w.calls(s.shop, s.made.key.id).await;
    assert_eq!((calls.len(), calls[0].surface), (1, Surface::Mcp));
    assert_eq!(calls[0].outcome, Outcome::Denied);

    let both = NewKey {
        surfaces: vec![Surface::Api, Surface::Mcp],
        ..new_key(&["read"])
    };
    let made = s.w.create(s.shop, s.ann, both).await.unwrap();
    let bearer = format!("Bearer {}", made.token.expose());
    for app in [&tools, &s.app] {
        let answer = ask(app, "/whoami", &[("authorization", &bearer)]).await;
        assert_eq!(answer.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_missing_permission_is_told_in_words_for_programs() {
    let s = Shop::new(WIDE).await;
    for _ in 0..2 {
        let refused = s.get("/refused").await;
        assert!(refused.is(403, "insufficient_scope"), "{refused:?}");
        assert!(!refused.body.contains("Missing"), "{refused:?}");
        assert_eq!(refused.header("ratelimit-limit"), "1000");
    }
    // Another thing that was tried has a line of its own, which says what it was.
    for _ in 0..2 {
        assert!(s.get("/refused/tool").await.is(403, "insufficient_scope"));
    }
    let denied = (Outcome::Denied, Some(403), "insufficient_scope".to_owned());
    assert_eq!(s.log().await, [denied.clone(), denied]);
    let calls = s.w.calls(s.shop, s.made.key.id).await;
    assert_eq!(calls[0].action, "tools/call contacts_delete");
    assert_eq!(calls[0].target_id.as_deref(), Some("c1"));
    assert_eq!(calls[1].action, "GET /refused");
}

/// What a call pays before its handler, beside the two counts: the key, the member, their account, and once a minute
/// the note of the use.
#[tokio::test]
async fn a_call_asks_the_database_three_times_before_its_handler() {
    let s = Shop::new(WIDE).await;
    let audit = SqlAudit::new(TableRegistry::default());
    for statements in [4, 7] {
        assert_eq!(audit.watch(s.get("/whoami")).await.status, StatusCode::OK);
        let seen = audit.statements();
        assert_eq!(seen.len(), statements, "{seen:#?}");
    }
}

#[tokio::test]
async fn a_key_has_only_what_it_was_made_for() {
    let s = Shop::new(WIDE).await;
    let made = s.w.create(s.shop, s.ann, new_key(&["read"])).await.unwrap();
    let bearer = format!("Bearer {}", made.token.expose());
    let answer = ask(&s.app, "/whoami", &[("authorization", &bearer)]).await;
    assert!(
        answer.body.contains(r#""permissions":["read"]"#),
        "{answer:?}"
    );
}

#[tokio::test]
async fn keys_that_do_not_work_use_up_nothing_of_the_workspace() {
    let s = Shop::new(KeyLimits {
        per_key: 3,
        per_workspace: 1,
        ..WIDE
    })
    .await;
    let lead = s.w.member(s.shop, &["read", "keys"]).await;
    let made = s.w.create(s.shop, lead, new_key(&["read"])).await.unwrap();
    s.w.exec(&format!(
        "UPDATE tenancy.members SET permissions = '{{read}}' WHERE user_id = '{lead}'"
    ))
    .await;
    let bearer = format!("Bearer {}", made.token.expose());
    let orphan = async || ask(&s.app, "/whoami", &[("authorization", &bearer)]).await;
    let tools = app(&s.w, WIDE, Surface::Mcp, &s.counters);
    for _ in 0..2 {
        assert!(orphan().await.is(401, "api_key_orphaned"));
        let wrong = ask(&tools, "/whoami", &[("authorization", &s.bearer)]).await;
        assert!(wrong.is(403, "key_surface_not_allowed"), "{wrong:?}");
    }
    assert_eq!(s.get("/whoami").await.status, StatusCode::OK);

    // An ended key is slowed down like any other.
    s.w.exec("UPDATE access_keys.keys SET revoked_at = now()")
        .await;
    assert!(orphan().await.is(401, "api_key_revoked"));
    assert!(orphan().await.is(429, "rate_limited"));
}

#[tokio::test]
async fn without_counters_no_call_gets_through() {
    let s = Shop::new(WIDE).await;
    let db = s.w.test.db().clone();
    // Its table was never made.
    let counters: Arc<dyn KeyValue> = Arc::new(PgKeyValue::new(db));
    let app = app(&s.w, WIDE, Surface::Api, &counters);
    let answer = ask(&app, "/whoami", &[("authorization", &s.bearer)]).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_line_is_written_although_the_caller_hangs_up_meanwhile() {
    let s = Shop::new(WIDE).await;
    let mut tx = s.w.begin().await;
    kit_db::sqlx::query("LOCK TABLE access_keys.calls IN EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    tokio::select! {
        answer = s.get("/noted") => panic!("{answer:?}"),
        () = s.w.test.wait_for_locks(1) => {}
    }
    tx.commit().await.unwrap();
    let line = s.late_line().await;
    assert_eq!((line.outcome, line.status), (Outcome::Preview, Some(200)));
}

#[tokio::test]
async fn a_handler_that_panics_leaves_a_line() {
    let s = Shop::new(WIDE).await;
    let (app, bearer) = (s.app.clone(), s.bearer.clone());
    let call = tokio::spawn(async move {
        ask(&app, "/panics", &[("authorization", &bearer)]).await;
    });
    assert!(call.await.unwrap_err().is_panic());
    let line = s.late_line().await;
    assert_eq!((line.outcome, line.status), (Outcome::Error, None));
    assert_eq!(line.action, "GET /panics");
}

#[tokio::test]
async fn no_address_is_kept_once_the_account_is_gone() {
    let s = Shop::new(WIDE).await;
    let mut tx = s.w.begin().await;
    s.w.keys.anonymise(&mut tx, s.ann).await.unwrap();
    // This call began before the account was gone, and waits to write what it knows.
    let call = s.get("/whoami");
    tokio::pin!(call);
    tokio::select! {
        answer = &mut call => panic!("{answer:?}"),
        () = s.w.test.wait_for_locks(1) => {}
    }
    tx.commit().await.unwrap();
    assert_eq!(call.await.status, StatusCode::OK);
    assert!(s.get("/whoami").await.is(401, "api_key_revoked"));
    let calls = s.w.calls(s.shop, s.made.key.id).await;
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.ip.is_none()));
    let kept = "SELECT count(*) FROM access_keys.keys WHERE last_used_ip IS NOT NULL";
    assert_eq!(s.w.count(kept).await, 0);
}

#[tokio::test]
async fn a_handler_says_what_it_did() {
    let s = Shop::new(WIDE).await;
    s.get("/noted").await;
    assert!(s.get("/broken").await.is(409, "taken"));
    s.get("/nowhere").await;
    s.get("/nameless").await;
    let calls = s.w.calls(s.shop, s.made.key.id).await;
    let [nameless, nowhere, broken, noted] = &calls[..] else {
        panic!("{calls:?}")
    };
    assert_eq!(noted.action, "tools/call contacts_edit");
    let kept = json!({"name": "Sara", "password": "[redacted]"});
    assert_eq!(noted.args, Some(kept));
    assert_eq!(noted.before, Some(json!({"name": "Sarah"})));
    assert_eq!(noted.target_id.as_deref(), Some("c1"));
    assert_eq!((noted.outcome, noted.status), (Outcome::Preview, Some(200)));
    assert!(!format!("{noted:?}").contains("Sara"));
    assert_eq!((broken.outcome, broken.status), (Outcome::Error, Some(409)));
    assert_eq!(broken.error_code.as_deref(), Some("taken"));
    assert_eq!(
        (nowhere.action.as_str(), nowhere.status),
        ("GET (no route)", Some(404))
    );

    assert_eq!(nameless.action, "GET /nameless");

    let mut conn = s.w.conn().await;
    let page =
        s.w.keys
            .calls(&mut conn, s.shop, s.made.key.id, Some(broken.id), 5);
    let page = page.await.unwrap();
    assert_eq!((page.len(), page[0].id), (1, noted.id));
    let (_, other) = s.w.workspace().await;
    assert!(s.w.calls(other, s.made.key.id).await.is_empty());
}

#[tokio::test]
async fn a_caller_who_hangs_up_leaves_a_line() {
    let s = Shop::new(WIDE).await;
    let call = tokio::time::timeout(Duration::from_millis(500), s.get("/slow"));
    assert!(call.await.is_err());
    let only = s.late_line().await;
    assert_eq!((only.outcome, only.status), (Outcome::Error, None));
    assert_eq!(only.target_id.as_deref(), Some("half"));
    assert_eq!(only.error_code.as_deref(), Some("no_answer"));
}

#[tokio::test]
async fn a_line_the_database_refuses_is_written_without_details() {
    let s = Shop::new(WIDE).await;
    s.w.exec("ALTER TABLE access_keys.calls ADD CHECK (args IS NULL OR NOT args ? 'name')")
        .await;
    s.get("/noted").await;
    let calls = s.w.calls(s.shop, s.made.key.id).await;
    assert_eq!(calls[0].args, Some(json!({"unloggable": true})));
    assert_eq!(
        (&calls[0].before, calls[0].outcome),
        (&None, Outcome::Preview)
    );
}

#[tokio::test]
async fn keys_are_turned_away_everywhere_else() {
    let seen: Seen<bool> = Seen::default();
    let kept = seen.clone();
    let handler = move || async move {
        *kept.lock().unwrap() = Some(true);
    };
    let app: Router = Router::new()
        .route("/", get(handler))
        .layer(from_fn_with_state(format(), refuse_keys));
    let with = async |token: &str| ask(&app, "/", &[(header::AUTHORIZATION.as_str(), token)]).await;
    for token in ["Bearer acme_x", "bearer acme_", "BEARER  acme_00000000_x"] {
        assert!(with(token).await.is(403, "token_not_allowed"), "{token}");
    }
    let hidden = [
        ("authorization", "Basic eA=="),
        ("authorization", "Bearer acme_x"),
    ];
    assert!(ask(&app, "/", &hidden).await.is(403, "token_not_allowed"));
    assert_eq!(seen.lock().unwrap().take(), None);
    for token in ["Bearer pat_x", "Basic acme_x", "acme_x"] {
        assert_eq!(with(token).await.status, StatusCode::OK, "{token}");
    }
}
