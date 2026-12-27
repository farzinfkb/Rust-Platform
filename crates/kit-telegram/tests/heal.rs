//! `heal_webhook` against a local server and a store in memory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use common::{Mock, Reply, err, ok, spawn};
use kit_egress::Secret;
use kit_telegram::{
    ALLOWED_UPDATES, HealError, HealOutcome, TelegramError, WebhookSecretStore, heal_webhook,
};
use serde_json::{Value, json};

const URL: &str = "https://bot.example/hook";

/// The secret deliveries must carry, and the one from before.
#[derive(Default)]
struct Store {
    now: Mutex<String>,
    before: Mutex<Option<String>>,
    busy: bool,
    broken: bool,
    no_way_back: bool,
}

impl Store {
    fn new() -> Self {
        Self {
            now: Mutex::new("old".into()),
            ..Self::default()
        }
    }
    fn now(&self) -> String {
        self.now.lock().unwrap().clone()
    }
}

impl WebhookSecretStore for Store {
    type Error = &'static str;

    async fn replace(&self, secret: &Secret) -> Result<bool, Self::Error> {
        if self.broken {
            return Err("down");
        }
        if self.busy {
            return Ok(false);
        }
        let old = std::mem::replace(&mut *self.now.lock().unwrap(), secret.expose().to_owned());
        *self.before.lock().unwrap() = Some(old);
        Ok(true)
    }

    async fn restore(&self, refused: &Secret) -> Result<(), Self::Error> {
        if self.no_way_back {
            return Err("down");
        }
        let mut now = self.now.lock().unwrap();
        if *now == refused.expose() {
            *now = self.before.lock().unwrap().take().unwrap();
        }
        Ok(())
    }
}

/// Telegram with the webhook `info`, answering the n-th `setWebhook` with the n-th of `sets`.
async fn telegram(info: Value, sets: Vec<Reply>) -> Mock {
    let n = AtomicUsize::new(0);
    let sets = Arc::new(sets);
    spawn(move |r| match r.method() {
        "getWebhookInfo" => ok(info.clone()),
        "setWebhook" => sets[n.fetch_add(1, Ordering::SeqCst)].clone(),
        other => panic!("{other} was called"),
    })
    .await
}

async fn heal(mock: &Mock, store: &Store) -> Result<HealOutcome, HealError<&'static str>> {
    heal_webhook(&mock.client(), URL, ALLOWED_UPDATES, store).await
}

fn sent_secrets(mock: &Mock) -> Vec<String> {
    let sets = mock
        .requests()
        .into_iter()
        .filter(|r| r.method() == "setWebhook");
    sets.map(|r| r.json()["secret_token"].as_str().unwrap().to_owned())
        .collect()
}

/// A gateway error: Telegram may have done it.
fn unclear() -> Reply {
    (502, b"<html>".to_vec())
}

#[tokio::test]
async fn a_good_webhook_and_one_of_somebody_else_are_left_alone() {
    let mut turned = ALLOWED_UPDATES.to_vec();
    turned.reverse();
    let mock = telegram(json!({"url": URL, "allowed_updates": turned}), vec![]).await;
    let store = Store::new();
    assert_eq!(heal(&mock, &store).await.unwrap(), HealOutcome::Fine);

    let mock = telegram(json!({"url": "https://other.example/"}), vec![]).await;
    assert_eq!(heal(&mock, &store).await.unwrap(), HealOutcome::Elsewhere);
    assert_eq!(store.now(), "old");
}

#[tokio::test]
async fn a_lost_or_outdated_webhook_is_set_with_the_stored_secret() {
    for info in [
        json!({"url": ""}),
        json!({"url": URL}),
        json!({"url": URL, "allowed_updates": ["message"]}),
    ] {
        let mock = telegram(info, vec![ok(json!(true))]).await;
        let store = Store::new();
        assert_eq!(heal(&mock, &store).await.unwrap(), HealOutcome::Healed);
        assert_eq!(sent_secrets(&mock), [store.now()]);
        assert_eq!(store.now().len(), 64);
        let set = mock.requests().pop().unwrap().json();
        assert_eq!(set["url"], URL);
        assert_eq!(set["allowed_updates"], json!(ALLOWED_UPDATES));
    }
}

#[tokio::test]
async fn a_refusal_puts_the_old_secret_back() {
    let refused = err(400, "Bad Request: bad webhook", None);
    let mock = telegram(json!({"url": ""}), vec![refused]).await;
    let store = Store::new();
    let e = heal(&mock, &store).await.unwrap_err();
    assert!(matches!(e, HealError::Telegram(TelegramError::BadRequest)));
    assert_eq!(store.now(), "old");
}

#[tokio::test]
async fn an_unclear_answer_is_tried_once_more_with_the_same_secret() {
    let mock = telegram(json!({"url": ""}), vec![unclear(), ok(json!(true))]).await;
    let store = Store::new();
    assert_eq!(heal(&mock, &store).await.unwrap(), HealOutcome::Healed);
    assert_eq!(sent_secrets(&mock), [store.now(), store.now()]);
}

#[tokio::test]
async fn the_new_secret_stays_when_telegram_may_have_it() {
    let refused = err(400, "Bad Request: bad webhook", None);
    for second in [unclear(), refused] {
        let mock = telegram(json!({"url": ""}), vec![unclear(), second]).await;
        let store = Store::new();
        assert!(matches!(
            heal(&mock, &store).await,
            Err(HealError::Telegram(_))
        ));
        assert_eq!(sent_secrets(&mock).first(), Some(&store.now()));
    }
}

#[tokio::test]
async fn nothing_is_set_when_the_store_does_not_take_the_secret() {
    let mock = telegram(json!({"url": ""}), vec![]).await;
    let busy = Store {
        busy: true,
        ..Store::new()
    };
    assert_eq!(heal(&mock, &busy).await.unwrap(), HealOutcome::Busy);
    let broken = Store {
        broken: true,
        ..Store::new()
    };
    let e = heal(&mock, &broken).await.unwrap_err();
    assert!(matches!(e, HealError::Store("down")));
    assert!(!format!("{e} {e:?}").contains("down"));
}

#[tokio::test]
async fn an_invalid_token_stops_before_the_store() {
    let mock = spawn(|_| err(401, "Unauthorized", None)).await;
    let store = Store::new();
    let e = heal(&mock, &store).await.unwrap_err();
    assert!(matches!(
        e,
        HealError::Telegram(TelegramError::Unauthorized)
    ));
    assert_eq!(store.now(), "old");
}

#[tokio::test]
async fn a_secret_set_meanwhile_is_not_overwritten() {
    let store = Arc::new(Store::new());
    let other = Arc::clone(&store);
    let mock = spawn(move |r| {
        if r.method() == "getWebhookInfo" {
            return ok(json!({"url": ""}));
        }
        // Another process sets its own while this call is under way.
        *other.now.lock().unwrap() = "theirs".into();
        err(409, "Conflict: terminated by other setWebhook", None)
    })
    .await;
    assert!(heal(&mock, &store).await.is_err());
    assert_eq!(store.now(), "theirs");
}

#[tokio::test]
async fn a_long_wait_is_not_waited_out_with_a_secret_in_hand() {
    let mock = telegram(
        json!({"url": ""}),
        vec![err(429, "Too Many Requests", Some(1))],
    )
    .await;
    let store = Store::new();
    let patient = mock
        .client()
        .with_max_retry_wait(std::time::Duration::from_secs(3600));
    let e = heal_webhook(&patient, URL, ALLOWED_UPDATES, &store)
        .await
        .unwrap_err();
    assert!(matches!(
        e,
        HealError::Telegram(TelegramError::RateLimited { .. })
    ));
    assert_eq!(store.now(), "old");
}

#[tokio::test]
async fn a_failed_way_back_is_told_and_the_next_round_repairs_it() {
    let refused = err(400, "Bad Request: bad webhook", None);
    let mock = telegram(json!({"url": ""}), vec![refused, ok(json!(true))]).await;
    let store = Store {
        no_way_back: true,
        ..Store::new()
    };
    let e = heal(&mock, &store).await.unwrap_err();
    assert!(matches!(e, HealError::Store(_)));
    assert_eq!(heal(&mock, &store).await.unwrap(), HealOutcome::Healed);
    assert_eq!(sent_secrets(&mock).last(), Some(&store.now()));
}

#[tokio::test]
async fn telegrams_own_choice_of_updates_needs_no_healing() {
    let mock = telegram(json!({"url": URL}), vec![]).await;
    let store = Store::new();
    let healed = heal_webhook(&mock.client(), URL, &[], &store).await;
    assert_eq!(healed.unwrap(), HealOutcome::Fine);
}
