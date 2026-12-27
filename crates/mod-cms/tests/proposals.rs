//! CMS proposal handlers: `cms.article_draft` and `cms.article_text`, driven the way a proposals
//! module drives them, with the CMS admin routes seeding and checking.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::collections::BTreeSet;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::sqlx::Acquire;
use kit_db::{Uuid, testing::TestDb};
use mod_cms::{Cms, ProposalService};
use ports::proposals::{ProposalError, ProposalHandler, ProposalRejection};
use serde_json::{Value, json};
use tower::ServiceExt;

const BOSS: u128 = 2;
const PUB: u128 = 4;

const DRAFT: &str = "cms.article_draft";
const TEXT: &str = "cms.article_text";

const PUB_PERMS: &[&str] = &["cms.view", "cms.edit", "cms.publish"];

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

struct Env {
    t: TestDb,
    cms: Cms,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_cms::MESSAGES);
        let t = TestDb::new(&[&mod_cms::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let cms = Cms::new(t.db().clone());
        Env { t, cms }
    }

    fn principal(user: u128, perms: &[&str]) -> Principal {
        Principal {
            user_id: Some(uid(user).to_string()),
            permissions: perms
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            ..Default::default()
        }
    }

    fn wrap<S: Clone + Send + Sync + 'static>(r: Router<S>, p: Principal) -> Router<S> {
        r.layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = p.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .layer(middleware::from_fn(kit_http::i18n::localize))
    }

    fn admin(&self, user: u128, perms: &[&str]) -> Router {
        let r = Api::<Cms>::new().module(mod_cms::routes()).router();
        Self::wrap(r, Self::principal(user, perms)).with_state(self.cms.clone())
    }

    async fn count(&self, sql: &'static str) -> i64 {
        kit_db::sqlx::query_scalar(sql)
            .fetch_one(self.t.db().pool())
            .await
            .unwrap()
    }
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = axum::http::Request::builder().method(method).uri(uri);
    let req = match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .expect("req");
    let resp = app.clone().oneshot(req).await.expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (st, v)
}

/// Seeds an article through the admin routes (a draft); returns the detail.
async fn seed(env: &Env, slug: &str) -> Value {
    let (st, v) = call(
        &env.admin(PUB, PUB_PERMS),
        "POST",
        "/api/v1/admin/cms/entries",
        Some(json!({"kind": "article", "locale": "fa", "content":
            {"slug": slug, "title": "Old title", "excerpt": "old", "body": "old body"}})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    v
}

async fn publish(env: &Env, e: &Value) -> Value {
    let (st, v) = call(
        &env.admin(PUB, PUB_PERMS),
        "POST",
        &format!(
            "/api/v1/admin/cms/entries/{}/status",
            e["id"].as_str().unwrap()
        ),
        Some(json!({"version": e["version"], "status": "published"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v
}

async fn entry(env: &Env, id: &str) -> Value {
    let (st, v) = call(
        &env.admin(PUB, PUB_PERMS),
        "GET",
        &format!("/api/v1/admin/cms/entries/{id}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v
}

fn draft_payload(slug: &str) -> Value {
    json!({"locale": "fa", "slug": slug, "title": "Proposed title",
        "excerpt": "short", "body": "# Hello\n\n<b>raw</b> markdown",
        "meta_title": "Meta", "meta_description": "Meta desc"})
}

/// A stored proposal: checked when it was made, not applied yet.
struct Proposal {
    kind: &'static str,
    target: Uuid,
    payload: Value,
}

fn rejection(r: Result<(), ProposalError>) -> Result<(), ProposalRejection> {
    match r {
        Ok(()) => Ok(()),
        Err(ProposalError::Rejected(r)) => Err(r),
        Err(ProposalError::Port(e)) => panic!("infrastructure error: {e}"),
    }
}

async fn propose(
    env: &Env,
    kind: &'static str,
    target: Uuid,
    payload: Value,
) -> Result<Proposal, ProposalRejection> {
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    rejection(
        ProposalService
            .validate(&mut conn, kind, target, &payload)
            .await,
    )?;
    Ok(Proposal {
        kind,
        target,
        payload,
    })
}

/// Checks again and applies inside a savepoint, which a refusal rolls back; the decision itself
/// commits either way.
async fn approve(env: &Env, p: &Proposal) -> Result<(), ProposalRejection> {
    let mut tx = env.t.db().pool().begin().await.unwrap();
    let mut step = tx.begin().await.unwrap();
    let mut done = ProposalService
        .validate(&mut step, p.kind, p.target, &p.payload)
        .await;
    if done.is_ok() {
        done = ProposalService
            .apply(&mut step, p.kind, p.target, &p.payload, uid(BOSS))
            .await;
    }
    if done.is_ok() {
        step.commit().await.unwrap();
    } else {
        step.rollback().await.unwrap();
    }
    tx.commit().await.unwrap();
    rejection(done)
}

#[tokio::test]
async fn proposed_draft_is_created_unpublished_on_approval() {
    let env = Env::new().await;
    let target = uid(7001);
    let p = propose(&env, DRAFT, target, draft_payload("agent-post"))
        .await
        .expect("valid");
    // Nothing exists before approval.
    assert_eq!(env.count("SELECT count(*) FROM cms.entries").await, 0);

    approve(&env, &p).await.expect("applied");

    let e = entry(&env, &target.to_string()).await;
    assert_eq!(e["status"], "draft");
    assert_eq!(e["kind"], "article");
    assert_eq!(e["version"], 1);
    assert_eq!(e["published_at"], Value::Null);
    assert_eq!(e["content"]["slug"], "agent-post");
    assert_eq!(e["content"]["title"], "Proposed title");
    assert_eq!(e["created_by"], json!(uid(BOSS)));
    assert_eq!(env.count("SELECT count(*) FROM cms.revisions").await, 1);
    // A draft is not public and queues no publish event.
    assert_eq!(
        env.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind LIKE 'cms.%'")
            .await,
        0
    );
    let (st, _) = call(
        &env.admin(PUB, PUB_PERMS),
        "GET",
        "/api/v1/public/articles/agent-post?locale=fa",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn invalid_draft_is_refused_at_creation_and_stores_nothing() {
    let env = Env::new().await;
    for payload in [
        json!({"locale": "fa", "slug": "Bad Slug!", "title": "t", "body": "b"}),
        json!({"locale": "fa", "slug": "ok", "title": "", "body": "b"}),
        json!({"locale": "fa", "slug": "ok", "title": "t", "body": ""}),
        json!({"locale": "fa", "slug": "ok", "title": "t", "body": "b", "excerpt": "x".repeat(501)}),
        // Not reachable through a proposal: status, cover, categories.
        json!({"locale": "fa", "slug": "ok", "title": "t", "body": "b", "status": "published"}),
        json!({"locale": "fa", "slug": "ok", "title": "t", "body": "b", "tags": ["a"]}),
    ] {
        let refused = propose(&env, DRAFT, uid(7100), payload.clone()).await;
        assert!(refused.is_err(), "{payload}");
    }
    assert_eq!(env.count("SELECT count(*) FROM cms.entries").await, 0);
}

#[tokio::test]
async fn slug_taken_in_between_fails_the_proposal_and_writes_nothing() {
    let env = Env::new().await;
    let target = uid(7200);
    let p = propose(&env, DRAFT, target, draft_payload("race"))
        .await
        .expect("valid");
    seed(&env, "race").await;
    assert_eq!(env.count("SELECT count(*) FROM cms.entries").await, 1);

    let r = approve(&env, &p).await.expect_err("refused");
    assert_eq!(r.code, "slug_taken");
    assert_eq!(env.count("SELECT count(*) FROM cms.entries").await, 1);
    assert_eq!(env.count("SELECT count(*) FROM cms.revisions").await, 1);
}

#[tokio::test]
async fn text_change_edits_an_unpublished_article_in_place() {
    let env = Env::new().await;
    let a = seed(&env, "draft-one").await;
    let target: Uuid = a["id"].as_str().unwrap().parse().unwrap();
    let p = propose(
        &env,
        TEXT,
        target,
        json!({"expected_version": a["version"], "title": "New title", "body": "new body"}),
    )
    .await
    .expect("valid");
    approve(&env, &p).await.expect("applied");

    let e = entry(&env, a["id"].as_str().unwrap()).await;
    assert_eq!(e["status"], "draft");
    assert_eq!(e["version"], 2);
    assert_eq!(e["content"]["title"], "New title");
    assert_eq!(e["content"]["body"], "new body");
    // Untouched fields stay, the slug cannot change here.
    assert_eq!(e["content"]["excerpt"], "old");
    assert_eq!(e["content"]["slug"], "draft-one");
    assert_eq!(env.count("SELECT count(*) FROM cms.revisions").await, 2);
}

#[tokio::test]
async fn text_change_of_a_published_article_only_adds_a_revision() {
    let env = Env::new().await;
    let a = seed(&env, "live-one").await;
    let live = publish(&env, &a).await;
    let target: Uuid = live["id"].as_str().unwrap().parse().unwrap();
    let p = propose(
        &env,
        TEXT,
        target,
        json!({"expected_version": live["version"], "title": "Proposed live title"}),
    )
    .await
    .expect("valid");
    approve(&env, &p).await.expect("applied");

    // The live row is exactly as before: text, version, status.
    let e = entry(&env, live["id"].as_str().unwrap()).await;
    assert_eq!(e["status"], "published");
    assert_eq!(e["version"], live["version"]);
    assert_eq!(e["content"]["title"], "Old title");
    // The proposal sits in the revisions, ready for a publisher to restore.
    let (st, revs) = call(
        &env.admin(PUB, PUB_PERMS),
        "GET",
        &format!(
            "/api/v1/admin/cms/entries/{}/revisions",
            live["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{revs}");
    assert_eq!(env.count("SELECT count(*) FROM cms.revisions").await, 2);
    assert_eq!(revs["results"][0]["proposed"], true, "{revs}");
    assert_eq!(revs["results"][1]["proposed"], false, "{revs}");
    let snap: Value = kit_db::sqlx::query_scalar::<_, Value>(
        "SELECT snapshot FROM cms.revisions ORDER BY number DESC LIMIT 1",
    )
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert_eq!(snap["title"], "Proposed live title");
    // Nothing about the live page changed, so no publish event beyond the manual publish.
    assert_eq!(
        env.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'cms.published'")
            .await,
        1
    );
}

#[tokio::test]
async fn invalid_text_change_is_refused_at_creation() {
    let env = Env::new().await;
    let a = seed(&env, "text-checks").await;
    let target: Uuid = a["id"].as_str().unwrap().parse().unwrap();
    let v = a["version"].clone();
    for payload in [
        json!({"expected_version": v}),
        json!({"expected_version": v, "title": "x".repeat(201)}),
        json!({"expected_version": v, "title": "  "}),
        json!({"expected_version": v, "slug": "other"}),
        json!({"expected_version": v, "status": "published", "title": "t"}),
        json!({"title": "no version"}),
    ] {
        let refused = propose(&env, TEXT, target, payload.clone()).await;
        assert!(refused.is_err(), "{payload}");
    }
    // A page is not an article.
    let (_, page) = call(
        &env.admin(PUB, PUB_PERMS),
        "POST",
        "/api/v1/admin/cms/entries",
        Some(json!({"kind": "page", "locale": "fa", "content":
            {"slug": "about", "title": "About", "body": "b"}})),
    )
    .await;
    let pt: Uuid = page["id"].as_str().unwrap().parse().unwrap();
    let refused = propose(&env, TEXT, pt, json!({"expected_version": 1, "title": "t"})).await;
    assert!(refused.is_err());
    // An unknown article.
    let refused = propose(
        &env,
        TEXT,
        uid(999),
        json!({"expected_version": 1, "title": "t"}),
    )
    .await;
    assert!(refused.is_err());
}

#[tokio::test]
async fn stale_article_fails_the_proposal_with_stale_version() {
    let env = Env::new().await;
    let a = seed(&env, "stale-one").await;
    let target: Uuid = a["id"].as_str().unwrap().parse().unwrap();
    let p = propose(
        &env,
        TEXT,
        target,
        json!({"expected_version": a["version"], "body": "proposed body"}),
    )
    .await
    .expect("valid");

    // A person edits the article meanwhile.
    let (st, upd) = call(
        &env.admin(PUB, PUB_PERMS),
        "PUT",
        &format!("/api/v1/admin/cms/entries/{}", a["id"].as_str().unwrap()),
        Some(json!({"version": a["version"], "content":
            {"slug": "stale-one", "title": "Edited by hand", "excerpt": "old", "body": "old body"}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{upd}");

    let r = approve(&env, &p).await.expect_err("refused");
    let stale =
        ProposalRejection::new("stale_version").field("expected_version", "cms_stale_version");
    assert_eq!(r, stale);
    let e = entry(&env, a["id"].as_str().unwrap()).await;
    assert_eq!(e["content"]["body"], "old body");
    assert_eq!(e["content"]["title"], "Edited by hand");
    assert_eq!(e["version"], 2);
}

#[tokio::test]
async fn stale_check_also_applies_when_proposing() {
    let env = Env::new().await;
    let a = seed(&env, "stale-two").await;
    let target: Uuid = a["id"].as_str().unwrap().parse().unwrap();
    let refused = propose(
        &env,
        TEXT,
        target,
        json!({"expected_version": 41, "title": "t"}),
    )
    .await;
    assert!(refused.is_err());
}

#[test]
fn both_kinds_belong_to_the_cms_and_need_its_edit_permission() {
    assert_eq!(ProposalService.module(), "cms");
    assert_eq!(ProposalService.kinds(), [DRAFT, TEXT]);
    for kind in ProposalService.kinds() {
        assert_eq!(ProposalService.decide_permission(kind), "cms.edit");
    }
}
