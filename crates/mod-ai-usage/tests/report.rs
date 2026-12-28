//! Limits as they are stored, the report, and what is deleted.

mod common;

use common::*;
use kit_db::new_id;
use kit_db::sqlx::{self, AssertSqlSafe};
use kit_tenant::ScopeId;
use mod_ai_usage::core::{KeySource, LimitRule, MAX_LIMITS, Period, Tokens, Usage};
use mod_ai_usage::{KEEP_DAYS, UsageError, UsageLine, UsageReport};
use ports::llm_chat::ChatError;

fn used(micro_usd: u64, requests: u64) -> Usage {
    Usage {
        micro_usd,
        requests,
    }
}

/// Every answer of [`paid`] is as long as the others.
fn line<T>(name: T, micro_usd: u64, requests: u64) -> UsageLine<T> {
    UsageLine {
        name,
        used: used(micro_usd, requests),
        tokens: Tokens::new(requests * 100, requests * 10),
    }
}

async fn report(world: &World, period: Period) -> UsageReport {
    let mut conn = world.conn().await;
    let report = world.usage.report(&mut conn, world.scope, "UTC", period);
    report.await.unwrap()
}

#[tokio::test]
async fn limits_are_replaced_as_a_whole() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let mut set =
        async |rules: &[LimitRule]| world.usage.set_limits(&mut conn, world.scope, rules).await;
    let mut both = vec![calls(5), money(7)];
    both[1].period = Period::Month;
    both[1].task = Some(DIGEST.to_owned());
    both[1].warn_percent = Some(80);
    let made = set(&both).await.unwrap();
    let mut unknown = calls(1);
    unknown.task = Some("unheard of".to_owned());
    for (rules, field) in [(vec![unknown], "task"), (vec![money(0)], "cap_micro_usd")] {
        match set(&rules).await {
            Err(UsageError::InvalidField(name)) => assert_eq!(name, field),
            other => panic!("{other:?}"),
        }
    }
    assert!(matches!(
        set(&[calls(5), money(7)]).await,
        Err(UsageError::DuplicateLimit)
    ));
    let many = vec![calls(1); MAX_LIMITS + 1];
    assert!(matches!(set(&many).await, Err(UsageError::TooManyLimits)));
    let there = world.usage.limits(&mut conn, world.scope).await.unwrap();
    assert_eq!(there, made);
    assert_eq!(
        there.iter().map(|limit| &limit.rule).collect::<Vec<_>>(),
        [&both[0], &both[1]]
    );
    let other = ScopeId::from_uuid(new_id());
    assert!(
        world
            .usage
            .limits(&mut conn, other)
            .await
            .unwrap()
            .is_empty()
    );
    world
        .usage
        .set_limits(&mut conn, world.scope, &[])
        .await
        .unwrap();
    assert_eq!(world.count("limits").await, 0);
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_report_adds_up_this_period_and_the_last() {
    let world = World::new().await;
    world.own_key(kit_llm::core::ProviderId::Anthropic).await;
    let answers = [
        Ok(paid(MAIN, 100)),
        Ok(paid(SPARE, 300)),
        Err(ChatError::Busy),
        Ok(paid(DIRECT, 20)),
    ];
    world.provider.answers.lock().unwrap().extend(answers);
    for (task, model) in [
        (REPLY, MAIN),
        (DIGEST, SPARE),
        (REPLY, "acme/broken"),
        (REPLY, DIRECT),
    ] {
        let _answer = world.ask(task, &[model]).await;
    }
    let other = ScopeId::from_uuid(new_id());
    world.past(other, "0 seconds", MAIN, 9_999).await;
    world.past(world.scope, "1 day", MAIN, 40).await;
    world.past(world.scope, "2 days", MAIN, 9_999).await;
    world.limit(&[of_model(money(200), "acme/")]).await;

    let day = report(&world, Period::Day).await;
    assert_eq!((day.period, day.time_zone.as_str()), (Period::Day, "UTC"));
    assert_eq!(day.current.total, used(420, 3));
    assert_eq!(day.current.tokens, Tokens::new(300, 30));
    assert_eq!(
        day.current.by_task,
        [
            line(DIGEST.to_owned(), 300, 1),
            line(REPLY.to_owned(), 120, 2)
        ]
    );
    let models = [
        (SPARE, 300, 1),
        (MAIN, 100, 1),
        (DIRECT, 20, 1),
        ("acme/broken", 0, 0),
    ];
    let models = models.map(|(name, money, calls)| line(name.to_owned(), money, calls));
    assert_eq!(day.current.by_model, models);
    let keys = [line(KeySource::Shared, 400, 2), line(KeySource::Own, 20, 1)];
    assert_eq!(day.current.by_key, keys);
    assert_eq!(day.previous.total, used(40, 1));
    // Nobody wrote down how long that one was.
    assert_eq!(day.previous.tokens, Tokens::default());
    assert_eq!(
        serde_json::to_value(&day.current.by_key[1]).unwrap(),
        serde_json::json!({
            "name": "own", "micro_usd": 20, "requests": 1, "input_tokens": 100, "output_tokens": 10
        })
    );
    assert_eq!(day.previous.window.end, day.current.window.start);
    let limit = &day.limits[0];
    assert_eq!(
        (limit.used, limit.percent, limit.reached),
        (used(100, 1), 50, false)
    );
    assert_eq!(
        (limit.previous.used, limit.previous.percent),
        (used(40, 1), 20)
    );

    let month = report(&world, Period::Month).await;
    assert!(month.current.window.end - month.current.window.start >= chrono::Duration::days(28));
    assert_eq!(month.limits, day.limits, "a limit has its own period");
    world.test.cleanup().await;
}

/// Without one of these columns a report reads each row of two periods.
#[tokio::test]
async fn the_index_of_the_report_has_all_that_it_reads() {
    let world = World::new().await;
    let covers: bool = sqlx::query_scalar(
        "SELECT array_agg(a.attname::text) @> ARRAY['scope_id', 'created_at', 'task', 'counted_model', 'key_source',
                                                    'status', 'spent_micro_usd', 'input_tokens', 'output_tokens']
           FROM pg_attribute a WHERE a.attrelid = 'ai_usage.ledger_report'::regclass",
    )
    .fetch_one(world.pool())
    .await
    .unwrap();
    assert!(covers);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_period_without_calls_has_a_report_too() {
    let world = World::new().await;
    let empty = report(&world, Period::Month).await;
    assert_eq!(empty.current.total, Usage::default());
    assert!(empty.current.by_task.is_empty() && empty.limits.is_empty());
    let mut conn = world.conn().await;
    let nowhere = world
        .usage
        .report(&mut conn, world.scope, "Nowhere/City", Period::Day);
    let error = nowhere.await.unwrap_err();
    assert_eq!(error.code(), (500, "internal"));
    drop(conn);
    world.test.cleanup().await;
}

/// The same limit, asked in Rust and in SQL.
#[tokio::test]
async fn what_counts_is_the_same_in_the_database_as_in_the_core() {
    let world = World::new().await;
    let models = [
        "acme/large",
        "acme/large:free",
        "acme",
        "acmes/x",
        DIRECT,
        "a%me/x",
        "~a+me/x",
        "a_me/x",
    ];
    for model in models {
        world.past(world.scope, "0 seconds", model, 1).await;
    }
    for scope in [
        "acme/",
        "acme/large",
        "direct/anthropic/",
        "direct/",
        "~a+me/",
        "a_me/",
    ] {
        let rule = of_model(calls(1_000), scope);
        let expected = models
            .iter()
            .filter(|model| rule.counts_call(REPLY, model))
            .count();
        world.limit(&[rule]).await;
        let found = report(&world, Period::Day).await.limits[0].used.requests;
        assert_eq!(found, expected as u64, "{scope}");
    }
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_day_begins_at_midnight_in_the_zone_of_the_workspace() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    for zone in ["Asia/Tehran", "Pacific/Kiritimati", "America/New_York"] {
        let report = world
            .usage
            .report(&mut conn, world.scope, zone, Period::Day);
        let window = report.await.unwrap().current.window;
        let at = format!(
            "SELECT ('{}'::timestamptz AT TIME ZONE '{zone}')::time = '00:00'
                AND now() >= '{0}'::timestamptz AND now() < '{}'::timestamptz",
            window.start, window.end
        );
        let good: bool = sqlx::query_scalar(AssertSqlSafe(at))
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert!(good, "{zone}: {window:?}");
    }
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn what_is_old_goes_in_steps() {
    let world = World::new().await;
    for _ in 0..3 {
        world
            .past(world.scope, &format!("{} days", KEEP_DAYS + 1), MAIN, 1)
            .await;
    }
    world
        .past(world.scope, &format!("{} days", KEEP_DAYS - 1), MAIN, 1)
        .await;
    world
        .exec(&format!(
            "INSERT INTO ai_usage.warnings (scope_id, limit_key, period_start)
             SELECT gen_random_uuid(), 'day:*:*', now() - make_interval(days => d)
               FROM unnest(ARRAY[1, {}]) d",
            KEEP_DAYS + 1
        ))
        .await;
    let prune = || world.usage.prune(world.pool(), 2);
    // The calls were at the same time, so there is one sum of them.
    assert_eq!(prune().await.unwrap(), 4);
    assert_eq!(prune().await.unwrap(), 1);
    assert_eq!(prune().await.unwrap(), 0);
    assert_eq!(
        (world.count("ledger").await, world.count("warnings").await),
        (1, 1)
    );
    assert_eq!(world.count("sums").await, 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_workspace_that_goes_leaves_nothing() {
    let world = World::new().await;
    let other = ScopeId::from_uuid(new_id());
    for scope in [world.scope, other] {
        for hours in 0..3 {
            let ago = format!("{hours} hours");
            world.past(scope, &ago, MAIN, 1).await;
        }
        world
            .exec(&format!(
                "INSERT INTO ai_usage.provider_keys (id, scope_id, provider, secret, last4, status)
                 VALUES (gen_random_uuid(), '{scope}', 'groq', '', 'abcd', 'ok');
                 INSERT INTO ai_usage.limits (id, scope_id, period, cap_requests, position)
                 VALUES (gen_random_uuid(), '{scope}', 'day', 1, 1);
                 INSERT INTO ai_usage.warnings VALUES ('{scope}', 'day', now());
                 INSERT INTO ai_usage.model_rules (id, scope_id, name, name_key, tasks, conditions, model, position)
                 VALUES (gen_random_uuid(), '{scope}', 'n', 'n', '{{t}}', '{{}}', 'm', 1);"
            ))
            .await;
    }
    let mut conn = world.conn().await;
    let mut delete = async || world.usage.delete_scope(&mut conn, world.scope, 2).await;
    assert_eq!(delete().await.unwrap(), 8);
    assert_eq!(delete().await.unwrap(), 2);
    assert_eq!(delete().await.unwrap(), 0);
    let left = [
        ("provider_keys", 1),
        ("limits", 1),
        ("model_rules", 1),
        ("warnings", 1),
        ("ledger", 3),
        ("sums", 3),
    ];
    for (table, rows) in left {
        let of = format!("{table} WHERE scope_id = '{other}'");
        assert_eq!(world.count(&of).await, rows, "{table}");
        assert_eq!(world.count(table).await, rows, "{table}");
    }
    drop(conn);
    world.test.cleanup().await;
}
