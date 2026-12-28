//! Calls through the gate: let through, refused, counted.

mod common;

use std::sync::PoisonError;

use common::*;
use kit_db::new_id;
use kit_llm::core::ProviderId;
use kit_tenant::ScopeId;
use mod_ai_usage::core::{DEFAULT_ESTIMATE, MIN_ESTIMATE, Period};
use mod_ai_usage::{PLATFORM_BUDGET_RULE, REASON_USAGE_LIMIT, REFUSED_CODE, UNAVAILABLE_CODE};
use ports::llm_catalog::ModelPrice;
use ports::llm_chat::{CallMeta, ChatError, LlmChatPort, Refusal};
use serde_json::{Value, json};

fn refusal(answer: Answer) -> Refusal {
    match answer {
        Err(ChatError::Refused(refusal)) => refusal,
        other => panic!("not refused: {other:?}"),
    }
}

fn refused_by(answer: Answer) -> Value {
    let refusal = refusal(answer);
    assert_eq!(refusal.code, REFUSED_CODE);
    assert_eq!(refusal.message, REASON_USAGE_LIMIT);
    refusal.meta
}

fn row(model: &str, served: Option<&str>, key: &str, end: &str, spent: i64) -> Row {
    let served = served.map(str::to_owned);
    (
        model.to_owned(),
        served,
        key.to_owned(),
        end.to_owned(),
        spent,
    )
}
type Row = (String, Option<String>, String, String, i64);

#[tokio::test]
async fn a_call_is_counted_at_what_it_cost() {
    let world = World::new().await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(
        world.calls().await,
        [row(MAIN, Some(MAIN), "shared", "settled", 2_000)]
    );
    let asked = world.provider.asked.lock().unwrap()[0].max_tokens;
    assert_eq!(asked, 1_000, "no more than the task may write");
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_limit_of_money_refuses_what_could_pass_it() {
    let world = World::new().await;
    world.limit(&[money(DEFAULT_ESTIMATE + 2_000)]).await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    // Now 4 000 are expected of the next one, and later calls find 2 000 more used each time.
    for _ in 0..8 {
        world.ask(REPLY, &[MAIN]).await.unwrap();
    }
    let used: i64 = world.calls().await.iter().map(|call| call.4).sum();
    assert_eq!(used, 18_000);
    world.ask(REPLY, &[MAIN]).await.unwrap();
    let meta = refused_by(world.ask(REPLY, &[MAIN]).await);
    let mut conn = world.conn().await;
    let limits = world.usage.limits(&mut conn, world.scope).await.unwrap();
    assert_eq!(
        meta,
        json!({"limit_id": limits[0].id, "period": "day", "task": null, "model": null,
               "cap_micro_usd": DEFAULT_ESTIMATE + 2_000, "cap_requests": null})
    );
    assert_eq!(
        world.provider.asked.lock().unwrap().len(),
        10,
        "it was not sent"
    );
    assert_eq!(world.count("ledger").await, 10, "nor written down");
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_at_the_same_time_cannot_pass_a_limit_of_calls() {
    let world = World::new().await;
    world.limit(&[calls(3)]).await;
    let ask = || {
        let (gate, scope) = (world.gate.clone(), world.scope);
        tokio::spawn(async move { gate.chat(request(scope, REPLY, &[MAIN])).await })
    };
    let all: Vec<_> = (0..12).map(|_| ask()).collect();
    let mut through = 0;
    for one in all {
        match one.await.unwrap() {
            Ok(_) => through += 1,
            refused => assert_eq!(refused_by(refused)["cap_requests"], 3),
        }
    }
    assert_eq!(through, 3);
    world.test.cleanup().await;
}

#[tokio::test]
async fn failures_count_for_nothing_unless_the_provider_may_have_charged() {
    let world = World::new().await;
    world.limit(&[calls(3)]).await;
    for (error, end) in [
        (ChatError::Transport, "failed"),
        (ChatError::Provider(500), "failed"),
        (ChatError::Busy, "failed"),
        (ChatError::Provider(504), "settled"),
        (ChatError::Timeout, "settled"),
        (ChatError::BadResponse, "settled"),
    ] {
        world
            .provider
            .answers
            .lock()
            .unwrap()
            .push_back(Err(error.clone()));
        assert_eq!(world.ask(REPLY, &[MAIN]).await.unwrap_err(), error);
        let spent = if end == "failed" { 0 } else { DEFAULT_ESTIMATE };
        assert_eq!(
            world.last().await,
            (end.to_owned(), i64::try_from(spent).unwrap())
        );
    }
    refused_by(world.ask(REPLY, &[MAIN]).await);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_call_is_counted_though_nobody_waits_for_it() {
    let world = World::new().await;
    world.limit(&[calls(1)]).await;
    let closed = world.provider.gate.lock().await;
    let call = tokio::spawn({
        let (gate, scope) = (world.gate.clone(), world.scope);
        async move { gate.chat(request(scope, REPLY, &[MAIN])).await }
    });
    while world
        .provider
        .asked
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_empty()
    {
        tokio::task::yield_now().await;
    }
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    let held = i64::try_from(DEFAULT_ESTIMATE).unwrap();
    assert_eq!(world.last().await, ("held".to_owned(), held));
    refused_by(world.ask(REPLY, &[MAIN]).await);
    drop(closed);
    let settled = async {
        while world.last().await.0 == "held" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let settled = tokio::time::timeout(std::time::Duration::from_secs(30), settled);
    settled.await.unwrap();
    assert_eq!(world.last().await, ("settled".to_owned(), 2_000));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_limit_is_about_its_task_and_model_only() {
    let world = World::new().await;
    let mut digests = calls(1);
    digests.task = Some(DIGEST.to_owned());
    world.limit(&[digests, of_model(calls(1), "other/")]).await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    world.ask(REPLY, &[MAIN]).await.unwrap();
    world.ask(DIGEST, &[MAIN]).await.unwrap();
    assert_eq!(refused_by(world.ask(DIGEST, &[MAIN]).await)["task"], DIGEST);
    // A call can end up with its fallback, so the limit of that one counts, too.
    world.ask(REPLY, &[MAIN, SPARE]).await.unwrap();
    world.ask(REPLY, &[SPARE]).await.unwrap();
    assert_eq!(
        refused_by(world.ask(REPLY, &[MAIN, SPARE]).await)["model"],
        "other/"
    );
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_answer_counts_for_the_model_that_gave_it() {
    let world = World::new().await;
    let mut auto = paid("vendor/auto", 5);
    auto.served_model = Some("vendor/chosen".to_owned());
    let mut dated = paid(MAIN, 5);
    dated.served_model = Some(format!("{MAIN}-2026-01-01"));
    let mut wordy = paid(MAIN, 5);
    wordy.served_model = Some("x".repeat(300));
    world.will_answer([paid(SPARE, 5), auto, dated, wordy].map(Ok));
    world.ask(REPLY, &[MAIN, SPARE]).await.unwrap();
    world.ask(REPLY, &["vendor/auto"]).await.unwrap();
    world.ask(REPLY, &[MAIN]).await.unwrap();
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(
        world.calls().await,
        [
            row(MAIN, Some(SPARE), "shared", "settled", 5),
            row("vendor/auto", Some("vendor/chosen"), "shared", "settled", 5),
            row(MAIN, Some(MAIN), "shared", "settled", 5),
            row(MAIN, Some(MAIN), "shared", "settled", 5),
        ]
    );
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_missing_cost_comes_from_the_price_and_else_stays_an_estimate() {
    let world = World::new().await;
    let price = ModelPrice::new(1_000_000, 10_000_000);
    world
        .catalog
        .prices
        .lock()
        .unwrap()
        .insert(MAIN.to_owned(), price);
    let answers = [
        unpaid(MAIN, 300, 20),
        unpaid(SPARE, 300, 20),
        unpaid(MAIN, 0, 0),
    ]
    .map(Ok);
    world.provider.answers.lock().unwrap().extend(answers);
    for model in [MAIN, SPARE, MAIN] {
        world.ask(REPLY, &[model]).await.unwrap();
    }
    let spent: Vec<_> = world.calls().await.iter().map(|call| call.4).collect();
    let unknown = i64::try_from(DEFAULT_ESTIMATE).unwrap();
    assert_eq!(spent, [500, unknown, i64::try_from(MIN_ESTIMATE).unwrap()]);
    // Zero of both is what a provider that says nothing leaves, and not a length.
    assert_eq!(
        world.tokens().await,
        [(Some(300), Some(20)), (Some(300), Some(20)), (None, None)]
    );
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_shared_key_has_a_budget_of_its_own() {
    let world = World::new().await;
    *world.shops.budget.lock().unwrap() = Some(DEFAULT_ESTIMATE);
    world.ask(REPLY, &[MAIN]).await.unwrap();
    *world.shops.budget.lock().unwrap() = Some(5_999);
    let meta = refused_by(world.ask(REPLY, &[MAIN]).await);
    assert_eq!(meta["limit_id"], PLATFORM_BUDGET_RULE);
    assert_eq!(meta["cap_micro_usd"], 5_999);
    // Another workspace has its own.
    *world.shops.budget.lock().unwrap() = Some(DEFAULT_ESTIMATE);
    let other = ScopeId::from_uuid(new_id());
    world
        .gate
        .chat(request(other, REPLY, &[MAIN]))
        .await
        .unwrap();
    // Who brings a key pays for it.
    *world.shops.budget.lock().unwrap() = Some(0);
    world.own_key(ProviderId::OpenRouter).await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    world.test.cleanup().await;
}

#[tokio::test]
async fn without_a_key_nothing_is_held() {
    let world = World::new().await;
    let answer = world.ask(REPLY, &[DIRECT, MAIN]).await;
    assert_eq!(
        answer.unwrap_err(),
        ChatError::KeyMissing("anthropic".to_owned())
    );
    world.ask(REPLY, &[MAIN, DIRECT]).await.unwrap();
    let answer = world.ask(REPLY, &["no route"]).await;
    assert_eq!(
        answer.unwrap_err(),
        ChatError::InvalidRequest("model route")
    );
    let answer = world.ask("unheard of", &[MAIN]).await;
    assert_eq!(answer.unwrap_err(), ChatError::InvalidRequest("task"));
    assert_eq!(world.count("ledger").await, 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_call_of_no_workspace_passes_uncounted() {
    let world = World::new().await;
    let mut call = request(world.scope, DIGEST, &[MAIN]);
    call.meta = CallMeta::app(DIGEST);
    world.gate.chat(call).await.unwrap();
    assert_eq!(world.provider.asked.lock().unwrap()[0].max_tokens, 4_000);
    assert_eq!(world.count("ledger").await, 0);
    world.test.cleanup().await;
}

#[tokio::test]
async fn what_cannot_be_checked_is_not_sent() {
    let world = World::new().await;
    world.limit(&[calls(9)]).await;
    *world.shops.zone.lock().unwrap() = "Nowhere/City".to_owned();
    assert_eq!(
        refusal(world.ask(REPLY, &[MAIN]).await).code,
        UNAVAILABLE_CODE
    );
    *world.shops.zone.lock().unwrap() = "UTC".to_owned();
    world
        .exec("ALTER TABLE ai_usage.limits RENAME TO gone")
        .await;
    assert_eq!(
        refusal(world.ask(REPLY, &[MAIN]).await).code,
        UNAVAILABLE_CODE
    );
    world
        .exec("ALTER TABLE ai_usage.provider_keys RENAME TO gone_too")
        .await;
    assert_eq!(
        world.ask(REPLY, &[MAIN]).await.unwrap_err(),
        ChatError::KeysUnavailable
    );
    assert!(world.provider.asked.lock().unwrap().is_empty());
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_answer_arrives_even_when_it_cannot_be_settled() {
    let world = World::new().await;
    world
        .exec(
            "CREATE FUNCTION no() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE 'no'; END $$",
        )
        .await;
    world
        .exec("CREATE TRIGGER no BEFORE UPDATE ON ai_usage.ledger EXECUTE FUNCTION no()")
        .await;
    assert_eq!(world.ask(REPLY, &[MAIN]).await.unwrap().text(), "hello");
    assert_eq!(world.last().await.0, "held");
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_warning_is_given_once_in_a_period() {
    let world = World::new().await;
    let mut warning = calls(4);
    warning.warn_percent = Some(50);
    let mut quiet = calls(4);
    quiet.period = Period::Month;
    world.limit(&[warning.clone(), quiet.clone()]).await;
    let heard = || world.shops.heard.lock().unwrap().len();
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(heard(), 0);
    *world.shops.deaf.lock().unwrap() = true;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(world.count("warnings").await, 0, "told again next time");
    *world.shops.deaf.lock().unwrap() = false;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(heard(), 1);
    let told = world.shops.heard.lock().unwrap()[0].clone();
    assert_eq!((&told.rule, told.percent), (&warning, 75));
    world
        .exec("UPDATE ai_usage.warnings SET period_start = period_start - interval '1 day'")
        .await;
    quiet.cap_requests = Some(9);
    warning.cap_requests = Some(9);
    world.limit(&[warning.clone(), quiet.clone()]).await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(heard(), 2, "another period");
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(heard(), 2);
    // Who raises a limit that has warned wants to hear of the new one, too.
    warning.cap_requests = Some(12);
    world.limit(&[warning, quiet]).await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    assert_eq!(heard(), 3);
    world.test.cleanup().await;
}

/// The next call could pass the limit, so none goes, long before the limit warns.
#[tokio::test]
async fn who_is_refused_was_warned() {
    let world = World::new().await;
    let mut limit = money(DEFAULT_ESTIMATE);
    limit.warn_percent = Some(90);
    world.limit(&[limit]).await;
    let half = i64::try_from(DEFAULT_ESTIMATE / 2).unwrap();
    world.past(world.scope, "0 seconds", MAIN, half).await;
    for _ in 0..2 {
        refused_by(world.ask(REPLY, &[SPARE]).await);
    }
    let heard: Vec<_> = world
        .shops
        .heard
        .lock()
        .unwrap()
        .iter()
        .map(|one| one.percent)
        .collect();
    assert_eq!(heard, [50]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_warning_is_about_the_period_of_the_call() {
    let world = World::new().await;
    let mut limit = calls(1);
    limit.warn_percent = Some(90);
    world.limit(&[limit]).await;
    let closed = world.provider.gate.lock().await;
    let call = world.ask(REPLY, &[MAIN]);
    let midnight = async {
        world.until_asked(1).await;
        world
            .exec("UPDATE ai_usage.ledger SET created_at = created_at - interval '1 day'")
            .await;
        drop(closed);
    };
    let (answer, ()) = tokio::join!(call, midnight);
    answer.unwrap();
    assert_eq!(world.shops.heard.lock().unwrap().len(), 1);
    assert_eq!(
        world
            .count("warnings WHERE period_start < now() - interval '1 day'")
            .await,
        1
    );
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_estimate_follows_the_last_calls() {
    let world = World::new().await;
    for _ in 0..20 {
        world.past(world.scope, "1 hour", MAIN, 100_000).await;
    }
    world
        .past(world.scope, "2 hours", MAIN, 1_000_000_000)
        .await;
    let closed = world.provider.gate.lock().await;
    let call = world.ask(REPLY, &[MAIN]);
    let look = async {
        while world.provider.asked.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        let last = world.last().await;
        drop(closed);
        last
    };
    let (answer, last) = tokio::join!(call, look);
    answer.unwrap();
    assert_eq!(last, ("held".to_owned(), 200_000), "of the last 20 only");
    world.test.cleanup().await;
}

/// Asks all at once and waits until each of them is with the provider or refused. Returns how many got through.
async fn all_at_once(world: &World, calls: usize, routes: &'static [&'static str]) -> usize {
    let closed = world.provider.gate.lock().await;
    let earlier = world.provider.asked.lock().unwrap().len();
    let ask = || {
        let (gate, scope) = (world.gate.clone(), world.scope);
        tokio::spawn(async move { gate.chat(request(scope, REPLY, routes)).await })
    };
    let mut all: Vec<_> = (0..calls).map(|_| ask()).collect();
    while world.provider.asked.lock().unwrap().len()
        + all.iter().filter(|one| one.is_finished()).count()
        < earlier + calls
    {
        tokio::task::yield_now().await;
    }
    drop(closed);
    let mut through = 0;
    for one in all.drain(..) {
        match one.await.unwrap() {
            Ok(_) => through += 1,
            refused => drop(refused_by(refused)),
        }
    }
    through
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_of_a_fallback_holds_before_anybody_knows_who_answers() {
    let world = World::new().await;
    world.limit(&[of_model(calls(3), "other/")]).await;
    assert_eq!(all_at_once(&world, 8, &[MAIN, SPARE]).await, 3);
    // The first model gave all the answers, so nothing of it is left.
    assert_eq!(all_at_once(&world, 8, &[MAIN, SPARE]).await, 3);
    world.test.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_at_the_same_time_are_held_against_a_limit_of_money() {
    let world = World::new().await;
    world.limit(&[money(3 * DEFAULT_ESTIMATE)]).await;
    assert_eq!(all_at_once(&world, 8, &[MAIN]).await, 3);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_first_call_of_a_period_always_goes() {
    let world = World::new().await;
    world.limit(&[money(1)]).await;
    world.past(world.scope, "2 days", MAIN, 1_000_000).await;
    world.ask(REPLY, &[MAIN]).await.unwrap();
    refused_by(world.ask(REPLY, &[MAIN]).await);
    world.test.cleanup().await;
}

#[tokio::test]
async fn every_request_to_a_provider_is_counted_by_itself() {
    let world = World::new().await;
    world.own_key(ProviderId::Anthropic).await;
    let gate = world.patient();
    let ask = async |routes: &[&str]| gate.chat(request(world.scope, REPLY, routes)).await;
    let estimate = i64::try_from(DEFAULT_ESTIMATE).unwrap();
    // The first one was perhaps paid for, and nobody knows for which model.
    world.will_answer([Err(ChatError::Timeout), Ok(paid(DIRECT, 5))]);
    let answer = ask(&[MAIN, SPARE, DIRECT]).await.unwrap();
    assert_eq!(answer.route, DIRECT);
    let asked = world.provider.asked.lock().unwrap().clone();
    let asked: Vec<_> = asked.into_iter().map(|call| call.model).collect();
    assert_eq!(
        (asked[0].route.as_str(), &asked[0].fallbacks[..]),
        (MAIN, &[SPARE.to_owned()][..])
    );
    assert_eq!(
        (asked[1].route.as_str(), asked[1].fallbacks.len()),
        (DIRECT, 0)
    );
    assert_eq!(
        world.calls().await,
        [
            row(MAIN, None, "shared", "settled", estimate),
            row(DIRECT, Some(DIRECT), "own", "settled", 5),
        ]
    );
    // Both models at the gateway count for it.
    for model in [MAIN, SPARE] {
        world.limit(&[of_model(calls(1), model)]).await;
        refused_by(ask(&[model]).await);
    }
    // One that is refused does not hide why the first failed, and one that is at fault itself ends it.
    world.limit(&[of_model(calls(1), DIRECT)]).await;
    world.will_answer([Err(ChatError::Provider(503)), Err(ChatError::Provider(400))]);
    assert_eq!(
        ask(&[MAIN, DIRECT]).await.unwrap_err(),
        ChatError::Provider(503)
    );
    assert_eq!(
        ask(&[MAIN, DIRECT]).await.unwrap_err(),
        ChatError::Provider(400)
    );
    assert_eq!(world.count("ledger").await, 4);
    // Left to itself the gate asks one provider.
    world.will_answer([Err(ChatError::Provider(503))]);
    let answer = world.ask(REPLY, &[MAIN, DIRECT]).await;
    assert_eq!(answer.unwrap_err(), ChatError::Provider(503));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_key_that_changes_on_the_way_stops_the_call() {
    let world = World::new().await;
    *world.provider.keys.lock().unwrap() = Some(world.keys.clone());
    world.ask(REPLY, &[MAIN]).await.unwrap();
    for (calls, added) in [(2, true), (3, false)] {
        let closed = world.provider.gate.lock().await;
        let change = async {
            world.until_asked(calls).await;
            if added {
                world.own_key(ProviderId::OpenRouter).await;
            } else {
                let removed = world.keys.remove(world.scope, ProviderId::OpenRouter);
                assert!(removed.await.unwrap());
            }
            drop(closed);
        };
        let (answer, ()) = tokio::join!(world.ask(REPLY, &[MAIN]), change);
        assert_eq!(answer.unwrap_err(), ChatError::KeysUnavailable);
        assert_eq!(world.last().await, ("failed".to_owned(), 0));
    }
    world.ask(REPLY, &[MAIN]).await.unwrap();
    world.test.cleanup().await;
}
