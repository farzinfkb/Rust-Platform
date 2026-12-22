#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Account erasure and data export.

#[path = "support/campaigns.rs"]
mod support;

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use mod_notify::AccountDataService;
use ports::account::AccountDataPort;
use serde_json::{Value, json};
use support::{BASE, Env, call, get, uid};

async fn erase(env: &Env, user: u128) {
    let mut tx = env.t.db().pool().begin().await.unwrap();
    // Twice: the port asks for an idempotent one.
    for _ in 0..2 {
        AccountDataService
            .anonymise(&mut tx, uid(user))
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

async fn export(env: &Env, user: u128) -> Vec<(&'static str, Value)> {
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    let sections = AccountDataService
        .export(&mut conn, uid(user))
        .await
        .unwrap();
    sections.into_iter().map(|s| (s.key, s.data)).collect()
}

async fn rows_of(env: &Env, user: u128) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM notify.notification_preferences WHERE user_id = $1)
              + (SELECT count(*) FROM notify.campaign_recipients WHERE user_id = $1)",
    )
    .bind(uid(user))
    .fetch_one(env.t.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn an_erased_account_leaves_only_the_totals() {
    let env = Env::new().await;
    let (app, id) = env.sending().await;
    env.run().await;
    let before = get(&app, id).await["stats"].clone();
    let link = {
        let sent = env.sink.sent.lock().unwrap();
        let mail = sent.iter().find(|m| m.0 == "u2@example.test").unwrap();
        mail.2.strip_prefix(BASE).unwrap().to_owned()
    };

    let sections = export(&env, 2).await;
    assert_eq!(sections[0].0, "notification_preferences");
    let choice = &sections[0].1["rows"][0];
    assert_eq!(
        (&choice["category"], &choice["enabled"]),
        (&json!("marketing"), &json!(true))
    );
    assert_eq!(sections[1].0, "campaigns");
    assert_eq!(sections[1].1["rows"][0]["campaign_id"], json!(id));
    assert_eq!(sections[1].1["rows"].as_array().unwrap().len(), 1);
    assert_eq!(sections[1].1["truncated"], false);

    let others = rows_of(&env, 1).await;
    erase(&env, 2).await;
    assert_eq!(rows_of(&env, 2).await, 0);
    assert_eq!(rows_of(&env, 1).await, others);
    assert_eq!(get(&app, id).await["stats"], before);
    // The link in an old mail still answers, and writes nothing about the account.
    let r = call(&app, "POST", &link, &[], None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(rows_of(&env, 2).await, 0);
    for (key, data) in export(&env, 2).await {
        assert_eq!(data, json!({"rows": [], "truncated": false}), "{key}");
    }
}

#[tokio::test]
async fn a_mail_that_waits_is_not_sent_to_an_erased_account() {
    let env = Env::new().await;
    let (app, id) = env.sending().await;
    // The audience is frozen, nobody was mailed yet; one recipient is claimed by a run.
    sqlx::query(
        "INSERT INTO notify.campaign_recipients (campaign_id, user_id, status, claimed_at, claim_run)
         VALUES ($1, $2, 'claimed', now(), gen_random_uuid()), ($1, $3, 'pending', NULL, NULL)",
    )
    .bind(id)
    .bind(uid(2))
    .bind(uid(3))
    .execute(env.t.db().pool())
    .await
    .unwrap();
    erase(&env, 2).await;
    erase(&env, 3).await;
    env.run().await;
    let sent = env.sent_to();
    assert!(!sent.contains("u2@example.test") && !sent.contains("u3@example.test"));
    assert_eq!(get(&app, id).await["stats"]["skipped"], 2);
}

#[tokio::test]
async fn an_erasure_in_the_middle_of_a_batch_does_not_hold_up_the_others() {
    let env = Env::new().await;
    let _ = env.sending().await;
    *env.sink.delay.lock().unwrap() = std::time::Duration::from_millis(500);
    let n = env.notify();
    let erased = async {
        while env.sink.active.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Claimed by the run, not handed over yet.
        let next: kit_db::Uuid = sqlx::query_scalar(
            "SELECT user_id FROM notify.campaign_recipients
              WHERE status = 'claimed' AND handed_at IS NULL ORDER BY user_id LIMIT 1",
        )
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
        erase(&env, next.as_u128()).await;
    };
    let (report, ()) = tokio::join!(n.run_campaigns(), erased);
    let audience: i64 = sqlx::query_scalar("SELECT count(*) FROM notify.campaign_recipients")
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(i64::from(report.unwrap().sent), audience - 1);
}

#[tokio::test]
async fn an_audience_frozen_during_the_erasure_leaves_the_account_out() {
    let env = Env::new().await;
    let (_, _) = env.sending().await;
    let mut tx = env.t.db().pool().begin().await.unwrap();
    AccountDataService.anonymise(&mut tx, uid(2)).await.unwrap();
    // The run starts while the erasure is not committed yet.
    let commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        tx.commit().await.unwrap();
    };
    tokio::join!(env.run(), commit);
    assert_eq!(rows_of(&env, 2).await, 0);
    let sent = env.sent_to();
    assert!(sent.contains("u1@example.test") && !sent.contains("u2@example.test"));
}
