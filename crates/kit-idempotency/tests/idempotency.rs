//! Requests that come twice, against a real Postgres.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse as _;
use http_body_util::BodyExt as _;
use kit_db::sqlx::{self, PgPool};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_http::{ApiError, i18n};
use kit_idempotency::core::{Fingerprint, Refusal};
use kit_idempotency::{
    ABANDONED_AFTER, Answer, Claim, Idempotency, IdempotencyError, MIGRATIONS, Owner, RETENTION,
    key, required_key,
};
use kit_tenant::ScopeId;
use serde_json::{Value, json};
use tokio::sync::Notify;

struct World {
    test: TestDb,
    once: Idempotency,
    owner: Owner,
    request: Fingerprint,
    runs: Arc<AtomicU32>,
}

fn of(body: &Value) -> Fingerprint {
    Fingerprint::of("POST /items", &Value::Null, body)
}

impl World {
    async fn new() -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        let changes = "CREATE TABLE public.changes (id uuid)";
        sqlx::query(changes)
            .execute(test.db().pool())
            .await
            .unwrap();
        Self {
            once: Idempotency::new(test.db().pool().clone()),
            owner: Owner {
                scope: ScopeId::from_uuid(new_id()),
                id: new_id(),
            },
            request: of(&json!({"name": "a"})),
            runs: Arc::default(),
            test,
        }
    }

    fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    /// Makes a change and says so with it.
    async fn change(&self) -> Result<Answer, ApiError> {
        let (pool, runs) = (self.pool().clone(), Arc::clone(&self.runs));
        self.run(async move |claim| {
            change(&pool, &claim).await?;
            let run = runs.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(json!({"z": run, "a": "\0"}))
        })
        .await
    }

    async fn run<F, Fut>(&self, work: F) -> Result<Answer, ApiError>
    where
        F: FnOnce(Claim) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value, ApiError>> + Send + 'static,
    {
        let run = self
            .once
            .run(self.owner, "k-1", self.request, StatusCode::CREATED, work);
        run.await
    }

    async fn changes(&self) -> i64 {
        let count = sqlx::query_scalar("SELECT count(*) FROM public.changes");
        count.fetch_one(self.pool()).await.unwrap()
    }

    async fn age(&self, by: Duration) {
        let sql =
            "UPDATE idempotency.claims SET created_at = created_at - make_interval(secs => $1)";
        let update = sqlx::query(sql).bind(by.as_secs_f64());
        update.execute(self.pool()).await.unwrap();
    }

    async fn answered(&self) {
        let answered = async {
            while self.state().await.as_deref() != Some("answered") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let answered = tokio::time::timeout(Duration::from_secs(30), answered);
        answered.await.unwrap();
    }

    async fn state(&self) -> Option<String> {
        let state = sqlx::query_scalar("SELECT state FROM idempotency.claims");
        state.fetch_optional(self.pool()).await.unwrap()
    }
}

/// One row, with the word that it is made.
async fn change(pool: &PgPool, claim: &Claim) -> Result<(), IdempotencyError> {
    let mut tx = pool.begin().await?;
    let insert = sqlx::query("INSERT INTO public.changes VALUES ($1)").bind(new_id());
    insert.execute(&mut *tx).await?;
    claim.mark_in(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

fn refused(result: Result<Answer, ApiError>) -> (u16, &'static str) {
    let error = result.unwrap_err();
    (error.status.as_u16(), error.code)
}

fn broken() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "broken", "It broke.")
}

#[tokio::test]
async fn a_repeated_request_gets_the_same_answer() {
    let world = World::new().await;
    let first = world.change().await.unwrap();
    assert_eq!((first.status, first.replayed), (201, false));
    assert!(!format!("{first:?}").contains("\\u0000"));
    let second = world.change().await.unwrap();
    assert!(second.replayed);
    assert_eq!((second.status, &second.body), (201, &first.body));
    assert_eq!(world.changes().await, 1);

    let response = second.into_response();
    assert_eq!(response.status(), 201);
    assert_eq!(response.headers()["idempotent-replayed"], "true");
    assert_eq!(response.headers()["content-type"], "application/json");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, first.body.as_bytes());
    let response = first.into_response();
    assert!(!response.headers().contains_key("idempotent-replayed"));
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_answer_without_content_has_none() {
    let world = World::new().await;
    for replayed in [false, true] {
        let run = world.once.run(
            world.owner,
            "k",
            world.request,
            StatusCode::NO_CONTENT,
            async |_| Ok::<_, ApiError>(()),
        );
        let answer = run.await.unwrap();
        assert_eq!(answer.replayed, replayed);
        let body = answer.into_response().into_body().collect().await.unwrap();
        assert!(body.to_bytes().is_empty());
    }
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_key_is_for_one_request_of_one_owner() {
    let mut world = World::new().await;
    world.change().await.unwrap();
    let request = std::mem::replace(&mut world.request, of(&json!({"name": "b"})));
    let reused = (422, "idempotency_key_reused");
    assert_eq!(refused(world.change().await), reused);
    world.request = request;
    let scope = ScopeId::from_uuid(new_id());
    let first = world.owner;
    for owner in [
        Owner { scope, ..first },
        Owner {
            id: new_id(),
            ..first
        },
    ] {
        world.owner = owner;
        assert!(!world.change().await.unwrap().replayed);
    }
    assert_eq!(world.changes().await, 3);

    let mut conn = world.pool().acquire().await.unwrap();
    assert_eq!(Idempotency::forget(&mut conn, first).await.unwrap(), 1);
    drop(conn);
    world.owner = first;
    assert!(!world.change().await.unwrap().replayed);
    world.test.cleanup().await;
}

#[tokio::test]
async fn of_many_at_once_one_runs() {
    let world = World::new().await;
    let all = futures_util::future::join_all((0..8).map(|_| world.change())).await;
    assert_eq!(world.changes().await, 1);
    let mut answered = 0;
    for result in all {
        match result {
            Ok(_) => answered += 1,
            Err(error) => assert_eq!(error.code, "idempotency_in_progress"),
        }
    }
    assert!(answered >= 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_failure_before_the_change_gives_the_key_back() {
    let world = World::new().await;
    let failed = world.run(async |_| Err(broken())).await;
    assert_eq!(refused(failed), (409, "broken"));
    assert_eq!(world.state().await, None);

    // The word about the change goes with it.
    let pool = world.pool().clone();
    let undone = world.run(async move |claim| {
        let mut tx = pool.begin().await.unwrap();
        claim.mark_in(&mut tx).await?;
        Err(broken())
    });
    assert_eq!(refused(undone.await), (409, "broken"));
    assert_eq!(world.state().await, None);
    assert!(!world.change().await.unwrap().replayed);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_failure_after_the_change_does_not() {
    let unknown = (409, "idempotency_result_unknown");
    let world = World::new().await;
    let pool = world.pool().clone();
    let failed = world.run(async move |claim| {
        change(&pool, &claim).await?;
        Err(broken())
    });
    assert_eq!(refused(failed.await), (409, "broken"));
    assert_eq!(refused(world.change().await), unknown);
    world.age(ABANDONED_AFTER * 2).await;
    assert_eq!(refused(world.change().await), unknown);
    assert_eq!(world.changes().await, 1);
    world.test.cleanup().await;

    // The same for one outside of the database.
    let world = World::new().await;
    let failed = world.run(async |claim| {
        assert_eq!(claim.key(), "k-1");
        claim.mark().await;
        Err(broken())
    });
    assert_eq!(refused(failed.await), (409, "broken"));
    assert_eq!(refused(world.change().await), unknown);
    world.test.cleanup().await;
}

#[tokio::test]
async fn between_its_change_and_its_answer_a_request_still_runs() {
    let world = World::new().await;
    let (made, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let slow = {
        let (made, go) = (Arc::clone(&made), Arc::clone(&go));
        let pool = world.pool().clone();
        world.run(async move |claim| {
            change(&pool, &claim).await?;
            made.notify_one();
            go.notified().await;
            Ok(json!("done"))
        })
    };
    let meanwhile = async {
        made.notified().await;
        assert_eq!(
            refused(world.change().await),
            (409, "idempotency_in_progress")
        );
        // One that died there cannot be taken over: its change is made.
        world.age(ABANDONED_AFTER).await;
        assert_eq!(
            refused(world.change().await),
            (409, "idempotency_result_unknown")
        );
        go.notify_one();
    };
    let (answer, ()) = tokio::join!(slow, meanwhile);
    assert_eq!(answer.unwrap().body, r#""done""#);
    assert!(world.change().await.unwrap().replayed);
    assert_eq!(world.changes().await, 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_request_that_died_is_taken_over() {
    let world = World::new().await;
    let (begun, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let slow = {
        let (begun, go) = (Arc::clone(&begun), Arc::clone(&go));
        let pool = world.pool().clone();
        world.run(async move |claim| {
            begun.notify_one();
            go.notified().await;
            change(&pool, &claim).await?;
            Ok(json!("late"))
        })
    };
    let meanwhile = async {
        begun.notified().await;
        world.age(ABANDONED_AFTER - Duration::from_secs(60)).await;
        let running = world.change().await.unwrap_err();
        assert_eq!(running.code, "idempotency_in_progress");
        world.age(Duration::from_secs(60)).await;
        let taken = world.change().await.unwrap();
        assert!(!taken.replayed);
        go.notify_one();
        taken
    };
    let (late, taken) = tokio::join!(slow, meanwhile);
    // It was not dead after all, and its change is undone.
    assert_eq!(refused(late), (409, "idempotency_in_progress"));
    assert_eq!(world.changes().await, 1);
    let again = world.change().await.unwrap();
    assert_eq!((again.replayed, again.body), (true, taken.body));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_request_runs_to_its_end_though_nobody_waits() {
    let world = World::new().await;
    let (begun, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let (told, wait) = (Arc::clone(&begun), Arc::clone(&go));
        let pool = world.pool().clone();
        let run = world.run(async move |claim| {
            told.notify_one();
            wait.notified().await;
            change(&pool, &claim).await?;
            Ok(json!("done"))
        });
        // The client goes away.
        tokio::select! {
            _ = run => panic!("it waits"),
            () = begun.notified() => {}
        }
    }
    go.notify_one();
    world.answered().await;
    let again = world.change().await.unwrap();
    assert_eq!((again.replayed, &*again.body), (true, r#""done""#));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_client_that_leaves_while_its_key_is_taken_leaves_no_key_behind() {
    let world = World::new().await;
    let mut other = world.pool().begin().await.unwrap();
    let lock = "LOCK TABLE idempotency.claims IN EXCLUSIVE MODE";
    sqlx::query(lock).execute(&mut *other).await.unwrap();
    tokio::select! {
        _ = world.change() => panic!("it waits"),
        () = world.test.wait_for_locks(1) => {}
    }
    other.rollback().await.unwrap();
    world.answered().await;
    assert!(world.change().await.unwrap().replayed);
    assert_eq!(world.changes().await, 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn work_knows_the_language_of_its_request() {
    let world = World::new().await;
    let run = world.run(async |_| Ok(json!(i18n::current().code())));
    let answer = i18n::with_locale(i18n::Locale::En, run).await.unwrap();
    assert_eq!(answer.body, r#""en""#);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_panic_gives_the_key_back() {
    let world = World::new().await;
    let once = world.once.clone();
    let (owner, request) = (world.owner, world.request);
    let panics = tokio::spawn(async move {
        let work = async |_| -> Result<Value, ApiError> { panic!("on purpose") };
        once.run(owner, "k-1", request, StatusCode::OK, work).await
    });
    assert!(panics.await.unwrap_err().is_panic());
    assert_eq!(world.state().await, None);
    // The same before there is anything to wait for.
    let once = world.once.clone();
    let panics = tokio::spawn(async move {
        let work = |_| -> std::future::Ready<Result<Value, ApiError>> { panic!("on purpose") };
        once.run(owner, "k-1", request, StatusCode::OK, work).await
    });
    assert!(panics.await.unwrap_err().is_panic());
    assert_eq!(world.state().await, None);
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_answer_that_cannot_be_kept_is_unknown() {
    /// Not a name of an object.
    #[derive(PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
    struct Name(Vec<u8>);

    let world = World::new().await;
    let work = async |_| Ok::<_, ApiError>(std::collections::BTreeMap::from([(Name(vec![1]), 1)]));
    let run = world
        .once
        .run(world.owner, "k-1", world.request, StatusCode::OK, work);
    assert_eq!(refused(run.await), (500, "internal_error"));
    let unknown = (409, "idempotency_result_unknown");
    assert_eq!(refused(world.change().await), unknown);

    // The database takes no answer: at least the key says that the change is made.
    sqlx::query("DELETE FROM idempotency.claims")
        .execute(world.pool())
        .await
        .unwrap();
    let full = "ALTER TABLE idempotency.claims ADD CHECK (state <> 'answered')";
    sqlx::query(full).execute(world.pool()).await.unwrap();
    let answer = world.run(async |_| Ok(json!(1))).await.unwrap();
    assert_eq!(answer.body, "1");
    assert_eq!(refused(world.change().await), unknown);
    world.test.cleanup().await;
}

#[tokio::test]
async fn keys_are_forgotten_after_a_day() {
    let world = World::new().await;
    world.change().await.unwrap();
    world.age(RETENTION - Duration::from_secs(60)).await;
    assert_eq!(world.once.prune(10).await.unwrap(), 0);
    assert!(world.change().await.unwrap().replayed);
    world.age(Duration::from_secs(60)).await;
    assert_eq!(world.once.prune(0).await.unwrap(), 0);
    assert_eq!(world.once.prune(10).await.unwrap(), 1);
    assert!(!world.change().await.unwrap().replayed);
    world.test.cleanup().await;
}

#[test]
fn keys_are_read_from_headers() {
    let mut headers = HeaderMap::new();
    assert_eq!(key(&headers), Ok(None));
    assert_eq!(required_key(&headers), Err(Refusal::KeyRequired));
    headers.append("idempotency-key", HeaderValue::from_static("a-1"));
    assert_eq!(required_key(&headers), Ok("a-1"));
    headers.append("idempotency-key", HeaderValue::from_static("a-1"));
    assert_eq!(key(&headers), Err(Refusal::KeyInvalid));
    let _: Uuid = kit_idempotency::core::derived_uuid(new_id(), "a-1");
}
