#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Managed marketing e-mail campaigns: consent filtering, the count
//! preview, the test mail, send and cancel, the one-click unsubscribe and permissions.

#[path = "support/campaigns.rs"]
mod support;

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::Utc;
use kit_db::Uuid;
use mod_notify::{CampaignDeps, Notify, NotifyError, UnsubscribeSigner};
use serde_json::{Value, json};
use support::{
    BASE, BrokenDir, Dir, Env, LABELS, STAFF, call, call_form, create, draft, get, send, uid,
};

#[tokio::test]
async fn audience_count_uses_consent_and_filters() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let count = |audience: Value| {
        let app = app.clone();
        async move {
            let r = call(
                &app,
                "POST",
                "/api/v1/admin/campaigns/audience-count",
                &[],
                Some(audience),
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.text);
            let v = r.json();
            // Counts only: nothing that looks like a person or an address.
            assert_eq!(v.as_object().unwrap().len(), 2, "{v}");
            assert!(!r.text.contains('@'), "{}", r.text);
            (
                v["consented"].as_i64().unwrap(),
                v["recipients"].as_i64().unwrap(),
            )
        }
    };
    // 8 opted in; of them 9 (no address) and 10 (blocked) are not reachable; 7 opted out and 8 never
    // chose, so neither counts.
    assert_eq!(count(json!({})).await, (8, 6));
    assert_eq!(count(json!({"locale": "en"})).await, (8, 3));
    assert_eq!(count(json!({"locale": "fa"})).await, (8, 3));
    // Paid recently: users 1 and 2 (8 paid too but never opted in).
    assert_eq!(count(json!({"paid_within_days": 30})).await, (8, 2));
    let since = env.paid.since.lock().unwrap().unwrap();
    let age = Utc::now() - since;
    assert!(
        (29..=30).contains(&age.num_days()),
        "since is about 30 days ago: {age}"
    );
    assert_eq!(
        count(json!({"locale": "en", "paid_within_days": 30})).await,
        (8, 1)
    );
    // The saved filter gives the same answer.
    let (id, _) = create(&app, json!({"locale": "fa"})).await;
    let r = call(
        &app,
        "GET",
        &format!("/api/v1/admin/campaigns/{id}/audience-count"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.json(), json!({"consented": 8, "recipients": 3}));
    // Bad filters are field errors.
    for bad in [
        json!({"locale": "de"}),
        json!({"paid_within_days": 0}),
        json!({"paid_within_days": 731}),
    ] {
        let r = call(
            &app,
            "POST",
            "/api/v1/admin/campaigns/audience-count",
            &[],
            Some(bad),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    }
}

#[tokio::test]
async fn marketing_consent_is_off_by_default_and_opt_in() {
    let env = Env::new().await;
    // Nobody opted in: nobody is reachable, and nothing is ever sent.
    let app = env.full();
    let r = call(
        &app,
        "POST",
        "/api/v1/admin/campaigns/audience-count",
        &[],
        Some(json!({})),
    )
    .await;
    assert_eq!(r.json(), json!({"consented": 0, "recipients": 0}));
    assert!(
        !mod_notify::is_enabled(
            env.t.db().pool(),
            &support::shop::CATALOG,
            uid(1),
            mod_notify::CAT_MARKETING,
            mod_notify::DeliveryChannel::Email
        )
        .await
        .unwrap()
    );
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k-none", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    env.run().await;
    assert_eq!(env.sent_count(), 0);
    let c = get(&app, id).await;
    assert_eq!(c["status"], "sent");
    assert_eq!(c["stats"]["total"], 0);
}

#[tokio::test]
async fn send_reaches_only_consenting_customers_with_unsubscribe_links() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;

    // The send needs an idempotency key and the reviewed version.
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/send"),
        &[("if-match", &etag)],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/send"),
        &[("idempotency-key", "k1")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED, "{}", r.text);
    let r = send(&app, id, "\"99\"", "k1", None).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    assert_eq!(env.sent_count(), 0);

    let r = send(&app, id, &etag, "k1", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["status"], "scheduled");
    // The same key again changes nothing; another key on a sent draft is a conflict.
    let again = send(&app, id, &etag, "k1", None).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.text);
    assert_eq!(again.json()["version"], r.json()["version"]);
    let other = send(&app, id, &r.etag(), "k2", None).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.text);
    assert_eq!(
        other.json()["error"]["code"],
        "campaign_not_draft",
        "{}",
        other.text
    );

    let report = env.run().await;
    assert_eq!((report.started, report.sent, report.finished), (1, 6, 1));
    let expect: BTreeSet<String> = (1..=6).map(|n| format!("u{n}@example.test")).collect();
    assert_eq!(
        env.sent_to(),
        expect,
        "only opted-in, active, addressed customers"
    );

    // Every message carries its own signed link, and the text and HTML show it.
    let sent = env.sink.sent.lock().unwrap().clone();
    let urls: HashSet<_> = sent.iter().map(|(_, _, u)| u.clone()).collect();
    assert_eq!(urls.len(), 6);
    for (_, mail, url) in &sent {
        assert!(
            url.starts_with(&format!("{BASE}/api/v1/public/unsubscribe/u1.")),
            "{url}"
        );
        assert!(mail.text.contains(url) && mail.html.contains(url));
        assert!(mail.html.contains("<strong>20%</strong>"), "{}", mail.html);
    }
    let c = get(&app, id).await;
    assert_eq!(c["status"], "sent");
    assert_eq!(
        c["stats"],
        json!({"total": 6, "pending": 0, "sent": 6, "failed": 0, "skipped": 0, "unsubscribed": 0})
    );
    // A finished run does not send again.
    env.run().await;
    assert_eq!(env.sent_count(), 6);
}

#[tokio::test]
async fn consent_withdrawn_after_the_audience_froze_is_respected() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::OK);
    // Start only (freeze the audience), then user 3 withdraws before the batches go out.
    sqlx::query("UPDATE notify.campaigns SET status = 'sending', started_at = now()")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    for u in 1..=6u128 {
        sqlx::query(
            "INSERT INTO notify.campaign_recipients (campaign_id, user_id) VALUES ($1, $2)",
        )
        .bind(id)
        .bind(uid(u))
        .execute(env.t.db().pool())
        .await
        .unwrap();
    }
    env.set_consent(3, false).await;
    let report = env.run().await;
    assert_eq!((report.sent, report.skipped), (5, 1));
    assert!(!env.sent_to().contains("u3@example.test"));
    let c = get(&app, id).await;
    assert_eq!(c["stats"]["skipped"], 1);
}

#[tokio::test]
async fn schedule_waits_for_its_time() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({"locale": "en"})).await;
    let when = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
    let r = send(&app, id, &etag, "k", Some(json!({"scheduled_at": when}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["status"], "scheduled");
    assert_eq!(env.run().await.started, 0);
    assert_eq!(env.sent_count(), 0);
    sqlx::query("UPDATE notify.campaigns SET scheduled_at = now() - interval '1 second'")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(env.run().await.sent, 3);
    // The same request again, long after its time: the same answer. (The body is not compared.)
    let past = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let r = send(&app, id, &etag, "k", Some(json!({"scheduled_at": past}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // A time in the past or too far ahead is refused.
    let (id2, etag2) = create(&app, json!({})).await;
    for t in [
        (Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        (Utc::now() + chrono::Duration::days(91)).to_rfc3339(),
    ] {
        let r = send(&app, id2, &etag2, "k9", Some(json!({"scheduled_at": t}))).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    }
}

#[tokio::test]
async fn send_now_is_due_on_the_database_clock() {
    // "Now" (or within a second of it) is stamped with the database clock, so a run right after
    // the send starts it even when the app server's clock is ahead of the database's.
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let ahead = (Utc::now() + chrono::Duration::milliseconds(900)).to_rfc3339();
    let r = send(&app, id, &etag, "k", Some(json!({"scheduled_at": ahead}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(env.run().await.started, 1);
}

#[tokio::test]
async fn cancel_before_start_sends_nothing() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let when = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    send(&app, id, &etag, "k", Some(json!({"scheduled_at": when}))).await;
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["status"], "canceled");
    // Cancelling again answers the same.
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    sqlx::query("UPDATE notify.campaigns SET scheduled_at = now() - interval '1 minute'")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    let report = env.run().await;
    assert_eq!((report.started, report.sent), (0, 0));
    assert_eq!(env.sent_count(), 0);
}

#[tokio::test]
async fn cancel_while_sending_stops_the_unsent_batches() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    send(&app, id, &etag, "k", None).await;
    // The campaign is cancelled right after the first message of the first batch (batch size 2).
    *env.sink.cancel_after.lock().unwrap() = Some(1);
    let report = env.run().await;
    assert_eq!(report.sent, 1, "{report:?}");
    assert_eq!(env.sent_count(), 1);
    // Later runs send nothing either.
    env.run().await;
    assert_eq!(env.sent_count(), 1);
    let c = get(&app, id).await;
    assert_eq!(c["status"], "canceled");
    assert_eq!(c["stats"]["sent"], 1);
    assert_eq!(c["stats"]["pending"], 5);
    // A finished campaign cannot be cancelled.
    sqlx::query("UPDATE notify.campaigns SET status = 'sent'")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
}

#[tokio::test]
async fn unsubscribe_is_signed_idempotent_and_flips_consent() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    send(&app, id, &etag, "k", None).await;
    env.run().await;
    let url = env
        .sink
        .sent
        .lock()
        .unwrap()
        .iter()
        .find(|(to, _, _)| to == "u2@example.test")
        .unwrap()
        .2
        .clone();
    let path = url.strip_prefix(BASE).unwrap().to_owned();
    // The public app needs no permission at all.
    let public = env.app(&[]);

    // A tampered token (and a token with another user's id) is refused and changes nothing.
    let mut tampered = path.clone().into_bytes();
    let last = tampered.len() - 2;
    tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
    let r = call(
        &public,
        "POST",
        std::str::from_utf8(&tampered).unwrap(),
        &[("content-type", "application/x-www-form-urlencoded")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(
        r.json()["error"]["code"],
        "invalid_unsubscribe_link",
        "{}",
        r.text
    );
    let r = call(
        &public,
        "POST",
        "/api/v1/public/unsubscribe/u1.x.y",
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(env.consent(2).await, Some(true));

    // The GET page (what a mail scanner opens) changes nothing.
    let r = call(&public, "GET", &path, &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.text.contains("<form"), "{}", r.text);
    assert_eq!(env.consent(2).await, Some(true));
    let r = call(&public, "GET", "/api/v1/public/unsubscribe/nope", &[], None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // The one-click POST of a mail client.
    let r = call(
        &public,
        "POST",
        &path,
        &[("content-type", "application/x-www-form-urlencoded")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json(), json!({"unsubscribed": true}));
    assert_eq!(env.consent(2).await, Some(false));
    // Only that customer; the others still have consent.
    assert_eq!(env.consent(1).await, Some(true));
    // Repeating is the same answer.
    let r = call(&public, "POST", &path, &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json(), json!({"unsubscribed": true}));
    assert_eq!(env.consent(2).await, Some(false));
    let c = get(&app, id).await;
    assert_eq!(c["stats"]["unsubscribed"], 1);

    // The page's own button works too and answers a page, for a bad link as well.
    env.set_consent(2, true).await;
    let page = call(&public, "GET", &path, &[], None).await;
    assert!(
        page.text.contains(r#"name="confirm" value="1""#),
        "{}",
        page.text
    );
    let r = call_form(&public, &path, "confirm=1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.headers["content-type"], "text/html; charset=utf-8");
    assert!(r.text.contains("<h1") && r.text.contains("Unsubscribed"));
    assert!(!r.text.contains("<form"), "{}", r.text);
    assert_eq!(env.consent(2).await, Some(false));
    let r = call_form(&public, "/api/v1/public/unsubscribe/nope", "confirm=1").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text.contains("Link not valid"), "{}", r.text);

    // The count no longer includes the customer.
    let r = call(
        &app,
        "POST",
        "/api/v1/admin/campaigns/audience-count",
        &[],
        Some(json!({})),
    )
    .await;
    assert_eq!(r.json(), json!({"consented": 7, "recipients": 5}));
}

#[tokio::test]
async fn test_mail_goes_to_the_caller_only_and_is_marked() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, _) = create(&app, json!({})).await;
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/test"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json(), json!({"sent": true}));
    let sent = env.sink.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "u100@example.test");
    assert!(sent[0].1.subject.starts_with("[TEST] "));
    assert!(sent[0].2.contains("/api/v1/public/unsubscribe/u1."));
    // A test never changes the campaign.
    assert_eq!(get(&app, id).await["status"], "draft");
    // The hourly limit.
    for _ in 0..9 {
        let r = call(
            &app,
            "POST",
            &format!("/api/v1/admin/campaigns/{id}/test"),
            &[],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/test"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
}

#[tokio::test]
async fn draft_edit_uses_if_match_and_only_drafts_are_editable() {
    let env = Env::new().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let uri = format!("/api/v1/admin/campaigns/{id}");
    let mut edited = draft(json!({"locale": "ar"}));
    edited["subject"] = json!("New subject");
    let r = call(&app, "PUT", &uri, &[], Some(edited.clone())).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED, "{}", r.text);
    let r = call(
        &app,
        "PUT",
        &uri,
        &[("if-match", "\"7\"")],
        Some(edited.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    let r = call(
        &app,
        "PUT",
        &uri,
        &[("if-match", &etag)],
        Some(edited.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["subject"], "New subject");
    assert_eq!(r.json()["audience"]["locale"], "ar");
    assert_ne!(r.etag(), etag);
    // Invalid content is a field error.
    let mut bad = edited.clone();
    bad["subject"] = json!("   ");
    bad["format"] = json!("markdown");
    let r = call(&app, "PUT", &uri, &[("if-match", &r.etag())], Some(bad)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    // Once sent it is no longer editable.
    let cur = call(&app, "GET", &uri, &[], None).await;
    send(&app, id, &cur.etag(), "k", None).await;
    let cur = call(&app, "GET", &uri, &[], None).await;
    let r = call(
        &app,
        "PUT",
        &uri,
        &[("if-match", &cur.etag())],
        Some(edited),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    // List shows it with counts and filters by status.
    let r = call(
        &app,
        "GET",
        "/api/v1/admin/campaigns?status=scheduled",
        &[],
        None,
    )
    .await;
    assert_eq!(r.json()["count"], 1, "{}", r.text);
    let r = call(
        &app,
        "GET",
        "/api/v1/admin/campaigns?status=draft",
        &[],
        None,
    )
    .await;
    assert_eq!(r.json()["count"], 0, "{}", r.text);
}

#[tokio::test]
async fn permissions_split_manage_from_send() {
    let env = Env::new().await;
    env.seed_consent().await;
    let manage = env.app(&["campaigns.manage"]);
    let sender = env.app(&["campaigns.send"]);
    let nobody = env.app(&[]);
    let id = Uuid::from_u128(1);
    let create_body = Some(draft(json!({})));
    for app in [&nobody, &sender] {
        let r = call(
            app,
            "POST",
            "/api/v1/admin/campaigns",
            &[],
            create_body.clone(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
        let r = call(app, "GET", "/api/v1/admin/campaigns", &[], None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = call(
            app,
            "POST",
            "/api/v1/admin/campaigns/audience-count",
            &[],
            Some(json!({})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = call(
            app,
            "POST",
            &format!("/api/v1/admin/campaigns/{id}/test"),
            &[],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let (cid, etag) = create(&manage, json!({})).await;
    // Managing is not sending.
    for app in [&nobody, &manage] {
        let r = send(app, cid, &etag, "k", None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
        let r = call(
            app,
            "POST",
            &format!("/api/v1/admin/campaigns/{cid}/cancel"),
            &[],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    }
    assert_eq!(env.sent_count(), 0);
    assert_eq!(get(&manage, cid).await["status"], "draft");
    // The sender can send and cancel.
    let r = send(&sender, cid, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = call(
        &sender,
        "POST",
        &format!("/api/v1/admin/campaigns/{cid}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // The permissions exist and are not given to any role by this crate.
    assert!(mod_notify::PERMISSIONS.contains(&"campaigns.manage"));
    assert!(mod_notify::PERMISSIONS.contains(&"campaigns.send"));
}

#[tokio::test]
async fn audit_records_actions_without_addresses_or_texts() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({"locale": "en"})).await;
    call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/test"),
        &[],
        None,
    )
    .await;
    send(&app, id, &etag, "k", None).await;
    env.run().await;
    let rows: Vec<(String, Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT action, actor_id, meta FROM notify.campaign_audit WHERE campaign_id = $1
          ORDER BY at, id",
    )
    .bind(id)
    .fetch_all(env.t.db().pool())
    .await
    .unwrap();
    let actions: Vec<_> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(actions, ["create", "test_sent", "send", "start", "finish"]);
    // Staff actions carry the actor; the job's carry none.
    assert_eq!(rows[0].1, Some(uid(STAFF)));
    assert_eq!(rows[3].1, None);
    for (_, _, meta) in &rows {
        let text = meta.to_string();
        assert!(!text.contains('@') && !text.contains("Winter"), "{text}");
    }
}

#[tokio::test]
async fn a_provider_that_is_down_costs_nobody_the_mail_until_the_campaign_is_given_up() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // More runs than all recipients have attempts together, for a refused login and a dead server.
    for error in [NotifyError::Provider(535), NotifyError::Unreachable] {
        *env.sink.error.lock().unwrap() = Some(error);
        for _ in 0..20 {
            assert_eq!(env.run().await.failed, 0);
        }
    }
    assert_eq!(env.statuses().await, [("pending".to_owned(), 6)]);
    let set = async |trouble: &str| {
        let sql = format!("UPDATE notify.campaigns SET {trouble}");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(env.t.db().pool())
            .await
            .unwrap();
    };
    // Days in which the job did not run are not the provider's: they count for an hour.
    let days_ago = "trouble_at = now() - interval '9 days'";
    set(&format!(
        "started_at = now() - interval '9 days', {days_ago}"
    ))
    .await;
    assert_eq!(env.run().await.failed, 0);
    set(&format!("trouble_for = interval '70 hours', {days_ago}")).await;
    assert_eq!(env.run().await.failed, 0);
    // One accepted message, and the count starts again.
    env.sink.errors.lock().unwrap().clear();
    *env.sink.error.lock().unwrap() = None;
    assert_eq!(env.run().await.sent, 6);
    let clean = "SELECT trouble_at IS NULL AND trouble_for = '0' FROM notify.campaigns";
    assert!(
        sqlx::query_scalar::<_, bool>(clean)
            .fetch_one(env.t.db().pool())
            .await
            .unwrap()
    );

    env.sink.sent.lock().unwrap().clear();
    *env.sink.error.lock().unwrap() = Some(NotifyError::Unreachable);
    sqlx::query("UPDATE notify.campaign_recipients SET status = 'pending', attempts = 0")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    set(&format!(
        "status = 'sending', total_count = NULL, trouble_for = interval '71 hours', {days_ago}"
    ))
    .await;
    assert_eq!(env.run().await.failed, 6);
    let c = get(&app, id).await;
    assert_eq!(
        (&c["status"], &c["stats"]["failed"]),
        (&json!("sent"), &json!(6)),
        "{c}"
    );
    assert_eq!(env.sent_count(), 0);
}

#[tokio::test]
async fn a_refused_login_stops_the_batch_and_a_refused_address_does_not() {
    let failed = "SELECT count(*) FROM notify.campaign_recipients WHERE status = 'failed'";
    for (error, expected) in [
        (NotifyError::Provider(535), 0),
        (NotifyError::BadResponse, 0),
        // Only so many in a row: it may be the sender the provider refuses.
        // They wait like after any other trouble.
        (NotifyError::Provider(550), 0),
        (NotifyError::BadRecipient, 0),
        (NotifyError::Uncertain, 1),
    ] {
        let env = Env::new().await;
        env.seed_consent().await;
        let app = env.full();
        let (id, etag) = create(&app, json!({})).await;
        send(&app, id, &etag, "k", None).await;
        *env.sink.error.lock().unwrap() = Some(error.clone());
        env.run().await;
        let n: i64 = sqlx::query_scalar(failed)
            .fetch_one(env.t.db().pool())
            .await
            .unwrap();
        assert_eq!(n, expected, "{error:?}");
        // Once the setting is fixed, everyone still waiting gets the mail.
        *env.sink.error.lock().unwrap() = None;
        for _ in 0..5 {
            env.run().await;
        }
        assert_eq!(env.sent_count() as i64, 6 - expected, "{error:?}");
    }
}

#[tokio::test]
async fn one_greylisted_address_does_not_hold_up_the_others() {
    let env = Env::new().await;
    let (app, id) = env.sending().await;
    env.run().await;
    let first = env.sink.sent.lock().unwrap()[0].0.clone();
    env.sink.sent.lock().unwrap().clear();
    sqlx::query("UPDATE notify.campaign_recipients SET status = 'pending', handed_at = NULL")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    sqlx::query("UPDATE notify.campaigns SET status = 'sending', total_count = NULL")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    *env.sink.errors.lock().unwrap() = vec![(first, NotifyError::Unreachable)];
    let report = env.run().await;
    assert_eq!((report.sent, report.failed), (5, 1), "{report:?}");
    assert_eq!(get(&app, id).await["status"], "sent");
}

#[tokio::test]
async fn a_failed_lookup_after_the_claim_loses_nobody() {
    let env = Env::new().await;
    let _ = env.sending().await;
    env.notify()
        .run_campaigns()
        .await
        .expect("starts and sends");
    sqlx::query(
        "UPDATE notify.campaign_recipients SET status = 'pending', handed_at = NULL, attempts = 0",
    )
    .execute(env.t.db().pool())
    .await
    .unwrap();
    sqlx::query("UPDATE notify.campaigns SET status = 'sending', total_count = NULL")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    let broken = env.notify().with_user_directory(Arc::new(BrokenDir));
    broken.run_campaigns().await.expect_err("lookup fails");
    assert_eq!(env.statuses().await, [("pending".to_owned(), 6)]);
    let tried: i16 = sqlx::query_scalar("SELECT max(attempts) FROM notify.campaign_recipients")
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(tried, 0, "no attempt was made");
}

#[tokio::test]
async fn after_a_crash_only_the_message_under_way_is_given_up() {
    let env = Env::new().await;
    let _ = env.sending().await;
    env.sink
        .down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    env.run().await;
    // A run that died two hours ago with everyone claimed and one message handed over. User 2 was
    // claimed by the version before `claim_run`, which never recorded the handing over.
    sqlx::query(
        "UPDATE notify.campaign_recipients
            SET status = 'claimed', attempts = 0, claimed_at = now() - interval '2 hours',
                handed_at = CASE WHEN user_id = $1 THEN now() - interval '2 hours' END,
                claim_run = CASE WHEN user_id <> $2 THEN gen_random_uuid() END",
    )
    .bind(uid(1))
    .bind(uid(2))
    .execute(env.t.db().pool())
    .await
    .unwrap();
    env.sink
        .down
        .store(false, std::sync::atomic::Ordering::Relaxed);
    env.run().await;
    assert_eq!(
        env.statuses().await,
        [("failed".to_owned(), 2), ("sent".to_owned(), 4)]
    );
}

#[tokio::test]
async fn a_closed_campaign_keeps_its_counts_and_later_unsubscribes_show() {
    let env = Env::new().await;
    let (app, id) = env.sending().await;
    env.run().await;
    let before = get(&app, id).await["stats"].clone();
    assert_eq!((&before["total"], &before["sent"]), (&json!(6), &json!(6)));
    let stored: Option<i64> = sqlx::query_scalar("SELECT total_count FROM notify.campaigns")
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(stored, Some(6));
    let url = env.sink.sent.lock().unwrap()[0].2.clone();
    let path = url.strip_prefix(BASE).expect("own link").to_owned();
    assert_eq!(
        call(&app, "POST", &path, &[], None).await.status,
        StatusCode::OK
    );
    let list = call(&app, "GET", "/api/v1/admin/campaigns", &[], None).await;
    let list: Value = serde_json::from_str(&list.text).unwrap();
    let mut expected = before;
    expected["unsubscribed"] = json!(1);
    assert_eq!(list["results"][0]["stats"], expected);
}

#[tokio::test]
async fn an_unavailable_audience_does_not_hold_back_later_campaigns() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (first, etag) = create(&app, json!({"paid_within_days": 30})).await;
    send(&app, first, &etag, "a", None).await;
    let (second, etag) = create(&app, json!({})).await;
    send(&app, second, &etag, "b", None).await;
    // The same database, but nothing that answers "paid an invoice".
    let n = Notify::new(env.t.db().clone(), &support::shop::CATALOG)
        .with_user_directory(Arc::new(Dir))
        .with_campaigns(
            CampaignDeps::new(
                UnsubscribeSigner::derive(b"test key 0123456789abcdef", LABELS),
                BASE,
            )
            .with_sink(env.sink.clone()),
        );
    n.run_campaigns().await.expect_err("the first is reported");
    assert_eq!(get(&app, first).await["status"], "scheduled");
    assert_ne!(get(&app, second).await["status"], "scheduled");
}

#[tokio::test]
async fn old_delivery_claims_are_pruned() {
    let env = Env::new().await;
    sqlx::query(
        "INSERT INTO notify.deliveries (dedupe_key, channel, created_at)
         SELECT 'old ' || n, 'email', now() - interval '181 days' FROM generate_series(1, 2500) n
         UNION ALL SELECT 'new', 'email', now()",
    )
    .execute(env.t.db().pool())
    .await
    .unwrap();
    env.run().await;
    let left: Vec<String> = sqlx::query_scalar("SELECT dedupe_key FROM notify.deliveries")
        .fetch_all(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(left, ["new"]);
}

#[tokio::test]
async fn failed_and_parallel_test_mails_count_towards_the_limit() {
    let env = Env::new().await;
    let app = env.full();
    let (id, _) = create(&app, json!({})).await;
    let path = format!("/api/v1/admin/campaigns/{id}/test");
    env.sink
        .down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let all =
        futures_util::future::join_all((0..14).map(|_| call(&app, "POST", &path, &[], None))).await;
    let count = |s: StatusCode| all.iter().filter(|r| r.status == s).count();
    assert_eq!(count(StatusCode::SERVICE_UNAVAILABLE), 10);
    assert_eq!(count(StatusCode::TOO_MANY_REQUESTS), 4);
}

#[tokio::test]
async fn starting_a_campaign_needs_no_second_connection() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    assert_eq!(
        send(&app, id, &etag, "k", None).await.status,
        StatusCode::OK
    );
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .connect_with(env.t.connect_options())
        .await
        .unwrap();
    let report = env
        .notify_on(kit_db::Db::from_pool(pool))
        .run_campaigns()
        .await
        .expect("one connection is enough");
    assert_eq!(report.started, 1);
}

#[tokio::test]
async fn a_send_body_over_the_limit_is_413_in_the_usual_shape() {
    let env = Env::new().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let body = json!({"scheduled_at": "x".repeat(3 * 1024 * 1024)});
    let r = send(&app, id, &etag, "k", Some(body)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.json()["error"]["code"], "payload_too_large");
}
