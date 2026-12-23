#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! How campaigns are sent when things overlap, stop or fail, the limits of an audience, and who may
//! call the staff routes.

#[path = "support/campaigns.rs"]
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use kit_api::{Access, Method};
use kit_db::Uuid;
use mod_notify::{MAX_AUDIENCE, Notify, NotifyError};
use ports::{
    PgConnection, PortError,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::{Value, json};
use support::{Dir, Env, call, create, get, send, uid};

async fn count(env: &Env, filter: &str) -> i64 {
    let sql = format!("SELECT count(*) FROM notify.campaign_recipients WHERE {filter}");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(env.t.db().pool())
        .await
        .unwrap()
}

async fn exec(env: &Env, sql: &'static str) {
    sqlx::query(sql).execute(env.t.db().pool()).await.unwrap();
}

#[tokio::test]
async fn two_runs_at_once_send_one_after_the_other() {
    let env = Env::new().await;
    *env.sink.delay.lock().unwrap() = Duration::from_millis(20);
    // More than once: whichever run gets the lease, the campaign must not be left to a later one.
    for round in 1..=10 {
        let (app, id) = env.sending().await;
        let (a, b) = (env.notify(), env.notify());
        let (a, b) = tokio::join!(a.run_campaigns(), b.run_campaigns());
        let (a, b) = (a.expect("first"), b.expect("second"));
        assert_eq!(a.sent + b.sent, 6, "{round}: {a:?} {b:?}");
        assert_eq!(env.sent_count(), 6 * round);
        assert_eq!(get(&app, id).await["status"], "sent");
    }
    assert_eq!(env.sink.peak.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_run_leaves_the_sending_to_the_holder_of_the_lease_until_it_runs_out() {
    let env = Env::new().await;
    let _ = env.sending().await;
    exec(
        &env,
        "INSERT INTO notify.campaign_run (holder, leased_until)
         VALUES (gen_random_uuid(), now() + interval '1 minute')",
    )
    .await;
    let report = env.run().await;
    assert_eq!((report.started, report.sent), (1, 0));
    // The other one died.
    exec(&env, "UPDATE notify.campaign_run SET leased_until = now()").await;
    assert_eq!(env.run().await.sent, 6);
}

#[tokio::test]
async fn a_run_that_lost_its_lease_sends_nothing_more() {
    let env = Env::new().await;
    let _ = env.sending().await;
    *env.sink.delay.lock().unwrap() = Duration::from_millis(500);
    let n = env.notify();
    let takeover = async {
        while env.sink.active.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        exec(
            &env,
            "UPDATE notify.campaign_run SET holder = gen_random_uuid()",
        )
        .await;
    };
    let (report, ()) = tokio::join!(n.run_campaigns(), takeover);
    assert_eq!(report.unwrap().sent, 1);
    assert_eq!(count(&env, "status = 'pending'").await, 5);
}

#[tokio::test]
async fn a_shutdown_finishes_one_message_and_gives_the_rest_back() {
    let mut env = Env::new().await;
    env.run.batch_size = 25;
    // The pause after a message must end too.
    env.run.per_second = 1;
    let _ = env.sending().await;
    let report = env
        .notify()
        .run_campaigns_until(&env.sink.shutdown)
        .await
        .expect("a shutdown is not an error");
    assert_eq!((report.started, report.sent), (1, 1));
    assert_eq!(
        env.statuses().await,
        [("pending".to_owned(), 5), ("sent".to_owned(), 1)]
    );
    // The next process goes on at once: no lease and no claim is left behind.
    env.run.per_second = 0;
    assert_eq!(env.run().await.sent, 5);
}

#[tokio::test]
async fn what_a_message_takes_is_part_of_its_interval() {
    let mut env = Env::new().await;
    env.run.per_second = 2;
    *env.sink.delay.lock().unwrap() = Duration::from_millis(450);
    let _ = env.sending().await;
    assert_eq!(env.run().await.sent, 6);
    // 500 ms from start to start; a pause of 500 ms after each message would make it 950. The shortest one
    // counts: a busy machine only makes them longer.
    let began = env.sink.began.lock().unwrap();
    let shortest = began.windows(2).map(|w| w[1] - w[0]).min().unwrap();
    assert!(shortest < Duration::from_millis(900), "{shortest:?}");
    assert!(began[5] - began[0] >= Duration::from_millis(2400));
}

#[tokio::test]
async fn claims_of_a_run_that_was_cut_off_do_not_wait_an_hour() {
    let env = Env::new().await;
    let _ = env.sending().await;
    env.sink.down.store(true, Ordering::Relaxed);
    env.run().await;
    env.sink.down.store(false, Ordering::Relaxed);
    exec(
        &env,
        "UPDATE notify.campaign_recipients
            SET status = 'claimed', claimed_at = now(), claim_run = gen_random_uuid()",
    )
    .await;
    assert_eq!(env.run().await.sent, 6);
}

#[tokio::test]
async fn a_message_under_way_when_its_run_died_does_not_keep_the_campaign_open() {
    let env = Env::new().await;
    let (app, id) = env.sending().await;
    env.sink.down.store(true, Ordering::Relaxed);
    env.run().await;
    env.sink.down.store(false, Ordering::Relaxed);
    exec(
        &env,
        "UPDATE notify.campaign_recipients
            SET status = 'claimed', claimed_at = now(), handed_at = now(), claim_run = gen_random_uuid()
          WHERE user_id = '00000000-0000-0000-0000-000000000001'",
    )
    .await;
    // It may have arrived, so it is not sent again.
    assert_eq!(env.run().await.sent, 5);
    assert!(!env.sent_to().contains("u1@example.test"));
    let campaign = get(&app, id).await;
    assert_eq!(campaign["status"], "sent");
    assert_eq!(campaign["stats"]["failed"], 1);
}

#[tokio::test]
async fn a_provider_that_refuses_the_sender_does_not_use_up_the_audience() {
    let env = Env::new().await;
    let _ = env.sending().await;
    *env.sink.error.lock().unwrap() = Some(NotifyError::Provider(550));
    for _ in 0..2 {
        let report = env.run().await;
        assert_eq!((report.sent, report.failed), (0, 0), "{report:?}");
        assert_eq!(count(&env, "status = 'failed'").await, 0);
    }
    *env.sink.error.lock().unwrap() = None;
    assert_eq!(env.run().await.sent, 6);
}

#[tokio::test]
async fn refusals_of_a_run_that_died_are_looked_at_again() {
    let env = Env::new().await;
    let _ = env.sending().await;
    env.sink.down.store(true, Ordering::Relaxed);
    env.run().await;
    env.sink.down.store(false, Ordering::Relaxed);
    exec(
        &env,
        "UPDATE notify.campaign_recipients
            SET status = 'failed', attempts = 1, refused_by = gen_random_uuid()",
    )
    .await;
    assert_eq!(env.run().await.sent, 6);
    assert_eq!(count(&env, "refused_by IS NOT NULL").await, 0);
}

#[tokio::test]
async fn a_provider_that_never_answers_costs_fewer_and_fewer_recipients() {
    let mut env = Env::new().await;
    env.run.retry_delay = Duration::from_secs(600);
    let _ = env.sending().await;
    *env.sink.error.lock().unwrap() = Some(NotifyError::Uncertain);
    for minutes in [1, 2, 4] {
        assert_eq!(env.run().await.failed, 1);
        // The next runs leave the campaign alone.
        assert_eq!(env.run().await.failed, 0);
        let pause: f64 = sqlx::query_scalar(
            "SELECT extract(epoch FROM paused_until - now())::float8 FROM notify.campaigns",
        )
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
        let expected = f64::from(minutes) * 60.0;
        assert!((expected - 20.0..=expected).contains(&pause), "{pause}");
        exec(&env, "UPDATE notify.campaigns SET paused_until = now()").await;
    }
    *env.sink.error.lock().unwrap() = None;
    assert_eq!(env.run().await.sent, 3);
}

#[tokio::test]
async fn a_list_of_bad_addresses_still_ends() {
    let env = Env::new().await;
    let (app, id) = env.sending().await;
    *env.sink.error.lock().unwrap() = Some(NotifyError::Provider(550));
    let mut failed = 0;
    for _ in 0..20 {
        failed += env.run().await.failed;
        if get(&app, id).await["status"] == "sent" {
            break;
        }
    }
    assert_eq!(get(&app, id).await["stats"]["failed"], 6);
    assert_eq!(failed, 6, "the reports add up");
}

#[tokio::test]
async fn a_bad_address_among_good_ones_fails_at_once() {
    // The first and the last of the audience.
    for user in [1, 6] {
        let env = Env::new().await;
        let (app, id) = env.sending().await;
        let address = format!("u{user}@example.test");
        *env.sink.errors.lock().unwrap() = vec![(address, NotifyError::Provider(550))];
        let report = env.run().await;
        assert_eq!((report.sent, report.failed), (5, 1), "{user}: {report:?}");
        assert_eq!(get(&app, id).await["status"], "sent");
    }
}

#[tokio::test]
async fn a_bad_address_is_not_tried_again_while_the_campaign_goes_on() {
    let mut env = Env::new().await;
    env.run.retry_delay = Duration::from_secs(600);
    let (app, id) = env.sending().await;
    // User 3 keeps the campaign open.
    *env.sink.errors.lock().unwrap() = vec![
        ("u1@example.test".to_owned(), NotifyError::Provider(550)),
        ("u3@example.test".to_owned(), NotifyError::Unreachable),
    ];
    let report = env.run().await;
    assert_eq!((report.sent, report.failed), (4, 1), "{report:?}");
    env.sink.errors.lock().unwrap().clear();
    let report = env.run().await;
    assert_eq!((report.sent, report.failed), (0, 0), "{report:?}");
    assert_eq!(get(&app, id).await["status"], "sending");
    assert_eq!(count(&env, "status = 'failed' AND attempts = 1").await, 1);
}

#[tokio::test]
async fn a_deferred_recipient_waits_for_the_retry_delay() {
    let mut env = Env::new().await;
    env.run.retry_delay = Duration::from_secs(600);
    let (app, id) = env.sending().await;
    let slow = "u3@example.test".to_owned();
    *env.sink.errors.lock().unwrap() = vec![(slow, NotifyError::Unreachable)];
    assert_eq!(env.run().await.sent, 5);
    let waiting = "status = 'pending' AND attempts = 1
                   AND next_attempt_at BETWEEN now() + interval '8 minutes' AND now() + interval '10 minutes'";
    assert_eq!(count(&env, waiting).await, 1);
    // Not due yet: neither tried nor given up, and the campaign stays open.
    env.sink.errors.lock().unwrap().clear();
    assert_eq!(env.run().await.sent, 0);
    assert_eq!(get(&app, id).await["status"], "sending");
    exec(
        &env,
        "UPDATE notify.campaign_recipients SET next_attempt_at = now() WHERE status = 'pending'",
    )
    .await;
    assert_eq!(env.run().await.sent, 1);
    assert_eq!(get(&app, id).await["status"], "sent");
}

/// Somebody edits the campaign, on another connection, while its audience is counted.
struct EditedMeanwhile(sqlx::PgPool);

#[async_trait::async_trait]
impl UserDirectoryPort for EditedMeanwhile {
    async fn summaries(
        &self,
        c: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        let edit = "SET lock_timeout = '2s'; UPDATE notify.campaigns SET version = version + 1;
                    RESET lock_timeout";
        sqlx::raw_sql(edit)
            .execute(&self.0)
            .await
            .expect("the campaign is not locked during the count");
        Dir.summaries(c, ids).await
    }

    async fn locale(&self, c: &mut PgConnection, u: Uuid) -> Result<Option<String>, PortError> {
        Dir.locale(c, u).await
    }

    async fn staff_with_permission(
        &self,
        c: &mut PgConnection,
        p: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Dir.staff_with_permission(c, p).await
    }
}

#[tokio::test]
async fn a_send_counts_without_locking_and_notices_an_edit() {
    let env = Env::new().await;
    env.seed_consent().await;
    let dir = EditedMeanwhile(env.t.db().pool().clone());
    let app = env.app_on(
        env.notify().with_user_directory(Arc::new(dir)),
        &["campaigns.manage", "campaigns.send"],
    );
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    assert_eq!(get(&app, id).await["status"], "draft");
}

#[tokio::test]
async fn an_audience_over_the_limit_is_refused_and_stops_a_scheduled_campaign() {
    let env = Env::new().await;
    // Accepted while the audience was small.
    let (app, accepted) = env.sending().await;
    sqlx::query(
        "INSERT INTO notify.notification_preferences (user_id, category, channel, enabled)
         SELECT lpad(to_hex(n), 32, '0')::uuid, 'marketing', 'email', true
           FROM generate_series(1001, 1001 + $1) n",
    )
    .bind(i32::try_from(MAX_AUDIENCE).unwrap())
    .execute(env.t.db().pool())
    .await
    .unwrap();
    // Autovacuum does this in production; without it the planner sorts everybody for every chunk.
    exec(&env, "ANALYZE notify.notification_preferences").await;
    let (draft, etag) = create(&app, json!({})).await;
    let r = send(&app, draft, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(r.text.contains("larger than one campaign"), "{}", r.text);
    assert_eq!(get(&app, draft).await["status"], "draft");

    let report = env.run().await;
    assert_eq!((report.started, report.sent), (0, 0));
    assert_eq!(get(&app, accepted).await["status"], "canceled");
    let why: Value = sqlx::query_scalar(
        "SELECT meta FROM notify.campaign_audit WHERE campaign_id = $1 AND action = 'cancel'",
    )
    .bind(accepted)
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert_eq!(why, json!({"reason": "audience_too_large"}));
}

#[tokio::test]
async fn every_staff_route_refuses_strangers_and_staff_without_its_permission() {
    let expected = BTreeMap::from([
        (
            "adminListNotificationTemplates",
            "notifications.templates.view",
        ),
        (
            "adminListNotificationTemplateAudit",
            "notifications.templates.view",
        ),
        (
            "adminGetNotificationTemplate",
            "notifications.templates.view",
        ),
        (
            "adminPreviewNotificationTemplate",
            "notifications.templates.view",
        ),
        (
            "adminPutNotificationTemplate",
            "notifications.templates.manage",
        ),
        (
            "adminDeleteNotificationTemplate",
            "notifications.templates.manage",
        ),
        ("adminListMarketingCampaigns", "campaigns.manage"),
        ("adminCreateMarketingCampaign", "campaigns.manage"),
        ("adminCountMarketingAudience", "campaigns.manage"),
        ("adminGetMarketingCampaign", "campaigns.manage"),
        ("adminUpdateMarketingCampaign", "campaigns.manage"),
        ("adminCountMarketingCampaignAudience", "campaigns.manage"),
        ("adminTestMarketingCampaign", "campaigns.manage"),
        ("adminSendMarketingCampaign", "campaigns.send"),
        ("adminCancelMarketingCampaign", "campaigns.send"),
    ]);
    let env = Env::new().await;
    let stranger = env.app_as(env.notify(), None);
    let mut seen = BTreeMap::new();
    for route in mod_notify::routes::<Notify>() {
        if !route.path.starts_with("/api/v1/admin/") {
            continue;
        }
        let Access::Perm(permission) = route.access else {
            panic!("{} has no permission", route.operation_id);
        };
        seen.insert(route.operation_id, permission);
        let others: Vec<&str> = mod_notify::PERMISSIONS
            .iter()
            .copied()
            .filter(|p| *p != permission)
            .collect();
        let method = match route.method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        };
        let path = route
            .path
            .replace("{id}", &uid(1).to_string())
            .replace("{event}/{channel}/{locale}", "auth.otp/email/en");
        for (app, status) in [
            (&stranger, StatusCode::UNAUTHORIZED),
            (&env.app(&[]), StatusCode::FORBIDDEN),
            (&env.app(&others), StatusCode::FORBIDDEN),
        ] {
            let r = call(app, method, &path, &[], None).await;
            assert_eq!(r.status, status, "{}: {}", route.operation_id, r.text);
        }
    }
    assert_eq!(seen, expected);
}
