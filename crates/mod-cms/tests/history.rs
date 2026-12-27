//! What a change of status, address or author does to redirects, events and the trail.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

const FUTURE: &str = "2099-01-01T00:00:00Z";
const DUE: &str = "UPDATE cms.entries SET publish_at = now() - interval '1 minute'";

fn entry(e: &Value) -> String {
    format!("/api/v1/admin/cms/entries/{}", id(e))
}

/// Saves with a new slug as staff with these permissions.
async fn rename(env: &Env, perms: &[&str], e: &Value, slug: &str) -> (StatusCode, Value) {
    put(
        &env.as_user(PUB, perms),
        &entry(e),
        json!({"version": e["version"], "content": content(slug, "T")}),
    )
    .await
}

async fn redirect(env: &Env, from: &str, to: &str) -> (StatusCode, Value) {
    post(
        &env.publisher(),
        "/api/v1/admin/cms/redirects",
        json!({"from_path": from, "to_path": to}),
    )
    .await
}

/// Where the public route sends a visitor of `path`.
async fn target(env: &Env, path: &str) -> Option<String> {
    let uri = format!("/api/v1/public/redirects?path={path}");
    let (status, v) = get(&env.anon(), &uri).await;
    (status == StatusCode::OK).then(|| v["to_path"].as_str().unwrap().to_owned())
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or_default()
}

/// The events of a kind: (payload, waits for a later time), oldest version first.
async fn events(env: &Env, kind: &str) -> Vec<(Value, bool)> {
    kit_db::sqlx::query_as(
        "SELECT payload, run_at > now() + interval '1 hour' FROM kit_jobs.jobs WHERE kind = $1
         ORDER BY (payload->>'version')::int",
    )
    .bind(kind)
    .fetch_all(env.t.db().pool())
    .await
    .unwrap()
}

/// The trail of one kind of object: (action, before, after), oldest first.
async fn trail(env: &Env, kind: &str) -> Vec<(String, Value, Value)> {
    kit_db::sqlx::query_as(
        "SELECT action, meta->'before', meta->'after' FROM cms.admin_audit
         WHERE object_kind = $1 ORDER BY created_at, id",
    )
    .bind(kind)
    .fetch_all(env.t.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn an_address_that_was_public_moves_only_with_publish() {
    let env = Env::new().await;
    let d = create(&env, "article", "fa", "first").await;
    let live = publish(&env, &d).await;
    let (_, off) = set_status(&env, &live, "draft", None).await;

    // Its texts are a draft again, its address is not.
    let (status, v) = rename(&env, EDITOR, &off, "second").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    let (status, off) = rename(&env, EDITOR, &off, "first").await;
    assert_eq!(status, StatusCode::OK, "{off}");
    let (status, moved) = rename(&env, PUBLISHER, &off, "second").await;
    assert_eq!(status, StatusCode::OK, "{moved}");

    // Bringing the old slug back through a revision is the same change.
    let restore = format!("{}/revisions/1/restore", entry(&d));
    let body = json!({"version": moved["version"]});
    let (status, _) = post(&env.editor(), &restore, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The redirect shows nothing of the draft and works once it is public again.
    assert_eq!(target(&env, "/blog/first").await, None);
    publish(&env, &moved).await;
    assert_eq!(
        target(&env, "/blog/first").await.as_deref(),
        Some("/blog/second")
    );
    let moves: Vec<_> = trail(&env, "cms_entry")
        .await
        .into_iter()
        .filter(|(_, before, _)| before.get("slug").is_some())
        .collect();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0].1["path"], "/blog/first");
    assert_eq!(moves[0].2["path"], "/blog/second");
    let written = trail(&env, "cms_redirect").await;
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].0, "redirect.create");
}

#[tokio::test]
async fn redirects_give_way_to_a_page_only_when_it_is_public() {
    let env = Env::new().await;
    for (from, to) in [
        ("/blog/draft", "/a"),
        ("/blog/later", "/b"),
        ("/old", "/blog/moving"),
    ] {
        let (status, v) = redirect(&env, from, to).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
    }
    let draft = create(&env, "article", "fa", "draft").await;
    let later = create(&env, "article", "fa", "later").await;
    set_status(&env, &later, "scheduled", Some(FUTURE)).await;
    assert_eq!(target(&env, "/blog/draft").await.as_deref(), Some("/a"));
    assert_eq!(target(&env, "/blog/later").await.as_deref(), Some("/b"));
    env.exec(
        "UPDATE cms.entries SET publish_at = now() - interval '1 minute' WHERE slug = 'later'",
    )
    .await;
    assert_eq!(target(&env, "/blog/later").await, None, "the page is due");
    publish(&env, &draft).await;
    assert_eq!(target(&env, "/blog/draft").await, None);
    let removed = trail(&env, "cms_redirect").await.pop().unwrap();
    assert_eq!(removed.0, "redirect.delete");
    assert_eq!(removed.1["from_path"], "/blog/draft");

    // A redirect somebody entered follows the page, and the trail says so.
    let moving = create(&env, "article", "fa", "moving").await;
    let live = publish(&env, &moving).await;
    rename(&env, PUBLISHER, &live, "moved").await;
    assert_eq!(target(&env, "/old").await.as_deref(), Some("/blog/moved"));
    let followed = trail(&env, "cms_redirect")
        .await
        .into_iter()
        .find(|(action, ..)| action == "redirect.update")
        .unwrap();
    assert_eq!(followed.1["to_path"], "/blog/moving");
    assert_eq!(followed.2["to_path"], "/blog/moved");
}

#[tokio::test]
async fn a_new_draft_breaks_no_redirect() {
    let env = Env::new().await;
    let live = publish(&env, &create(&env, "article", "fa", "first").await).await;
    let (status, _) = redirect(&env, "/promo", "/blog/first?utm=1#top").await;
    assert_eq!(status, StatusCode::CREATED);
    rename(&env, PUBLISHER, &live, "second").await;
    let promo = async || target(&env, "/promo").await;
    assert_eq!(promo().await.as_deref(), Some("/blog/second?utm=1#top"));
    let followed = trail(&env, "cms_redirect")
        .await
        .into_iter()
        .find(|(action, ..)| action == "redirect.update")
        .unwrap();
    assert_eq!(followed.1["to_path"], "/blog/first?utm=1#top");
    assert_eq!(followed.2["to_path"], "/blog/second?utm=1#top");

    // Somebody writes a new draft where a redirect is on the way.
    let (status, _) = redirect(&env, "/older", "/blog/first").await;
    assert_eq!(status, StatusCode::CREATED);
    create(&env, "article", "fa", "first").await;
    assert_eq!(target(&env, "/older").await.as_deref(), Some("/blog/first"));
    assert_eq!(
        target(&env, "/blog/first").await.as_deref(),
        Some("/blog/second")
    );
}

#[tokio::test]
async fn redirects_never_close_a_circle() {
    let env = Env::new().await;
    for (from, to) in [("/a", "/b?x=1"), ("/b", "/c#top")] {
        assert_eq!(redirect(&env, from, to).await.0, StatusCode::CREATED);
    }
    for (from, to) in [("/c", "/a?y=2"), ("/c", "/a/#z"), ("/c", "/%61")] {
        let (status, v) = redirect(&env, from, to).await;
        assert_eq!(
            (status, code(&v)),
            (StatusCode::CONFLICT, "redirect_loop"),
            "{to}"
        );
    }
    let (status, v) = redirect(&env, "/d", "/d?x=1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    let (status, _) = redirect(&env, "/100%25", "/100%25").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = redirect(&env, "/100%25", "/z").await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = redirect(&env, "/z", "/100%25").await;
    assert_eq!(status, StatusCode::CONFLICT);

    // An encoded path is stored the way it is looked up.
    let (status, v) = redirect(&env, "/caf%C3%A9/", "/s?next=/").await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(
        (&v["from_path"], &v["to_path"]),
        (&json!("/caf\u{e9}"), &json!("/s?next=/"))
    );
    assert_eq!(
        target(&env, "/caf%C3%A9").await.as_deref(),
        Some("/s?next=/")
    );

    // Two halves of a circle at the same time: one is refused.
    for round in 0..5 {
        let (x, y) = (format!("/x{round}"), format!("/y{round}"));
        let ((one, _), (two, _)) = tokio::join!(redirect(&env, &x, &y), redirect(&env, &y, &x));
        let mut both = [one, two];
        both.sort();
        assert_eq!(both, [StatusCode::CREATED, StatusCode::CONFLICT]);
    }

    // A stale version is told before the loop.
    let (_, r) = redirect(&env, "/e", "/f").await;
    let (status, v) = put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/redirects/{}", id(&r)),
        json!({"version": 9, "from_path": "/c", "to_path": "/a"}),
    )
    .await;
    assert_eq!(
        (status, code(&v)),
        (StatusCode::CONFLICT, "version_conflict")
    );
}

#[tokio::test]
async fn events_follow_a_schedule_that_changes() {
    let env = Env::new().await;
    let d = create(&env, "article", "fa", "planned").await;
    let (_, planned) = set_status(&env, &d, "scheduled", Some(FUTURE)).await;
    // An edit before the time queues the new text for the same time.
    let (_, edited) = rename(&env, PUBLISHER, &planned, "planned-better").await;
    let queued = events(&env, "cms.published").await;
    assert_eq!(queued.len(), 2);
    assert!(queued.iter().all(|(_, waits)| *waits));
    assert_eq!(queued[1].0["slug"], "planned-better");
    assert_eq!(queued[1].0["version"], edited["version"]);
    assert!(queued[1].0.get("previous_slug").is_none(), "nobody saw it");

    // Withdrawn before its time: nothing went offline, and the handler can tell.
    let (_, off) = set_status(&env, &edited, "draft", None).await;
    assert!(events(&env, "cms.unpublished").await.is_empty());
    let entry_id = id(&d).parse().unwrap();
    assert!(!env.state.is_public(entry_id).await.unwrap());

    // Put off after it came out: offline now, public again later.
    let (_, again) = set_status(&env, &off, "scheduled", Some(FUTURE)).await;
    env.exec(DUE).await;
    assert!(env.state.is_public(entry_id).await.unwrap());
    let (status, off) = set_status(&env, &again, "scheduled", Some(FUTURE)).await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(events(&env, "cms.unpublished").await.len(), 1);
    let last = events(&env, "cms.published").await.pop().unwrap();
    assert!(last.1 && last.0["version"] == off["version"]);

    // A public page that moves tells its old address.
    let live = publish(&env, &off).await;
    rename(&env, PUBLISHER, &live, "final").await;
    let last = events(&env, "cms.published").await.pop().unwrap();
    assert_eq!(last.0["previous_slug"], "planned-better");
}

#[tokio::test]
async fn a_scheduled_entry_keeps_the_date_it_came_out() {
    let env = Env::new().await;
    let d = create(&env, "article", "fa", "dated").await;
    let (_, planned) = set_status(&env, &d, "scheduled", Some(FUTURE)).await;
    assert!(planned["published_at"].is_null());
    env.exec(DUE).await;
    let (_, due) = get(&env.viewer(), &entry(&d)).await;
    let (_, off) = set_status(&env, &planned, "archived", None).await;
    assert_eq!(off["published_at"], due["publish_at"]);
    assert_eq!(events(&env, "cms.unpublished").await.len(), 1);

    // It has been public, so its old address keeps working after a move.
    let (_, moved) = rename(&env, PUBLISHER, &off, "dated-2").await;
    let live = publish(&env, &moved).await;
    assert_eq!(live["published_at"], due["publish_at"]);
    assert_eq!(
        target(&env, "/blog/dated").await.as_deref(),
        Some("/blog/dated-2")
    );

    let changes: Vec<_> = trail(&env, "cms_entry")
        .await
        .into_iter()
        .filter(|(_, before, _)| before.get("status").is_some())
        .map(|(_, before, after)| (before["status"].clone(), after["status"].clone()))
        .collect();
    assert_eq!(
        changes,
        [
            (json!("draft"), json!("scheduled")),
            (json!("scheduled"), json!("archived")),
            (json!("archived"), json!("published")),
        ]
    );
}

#[tokio::test]
async fn an_author_of_live_entries_changes_only_with_publish() {
    let env = Env::new().await;
    let new = json!({"slug": "ada", "name": "Ada", "bio": "", "avatar_url": null});
    let (status, author) = post(&env.editor(), "/api/v1/admin/cms/authors", new).await;
    assert_eq!(status, StatusCode::CREATED, "{author}");
    let uri = format!("/api/v1/admin/cms/authors/{}", id(&author));
    let change =
        |version: i32, name: &str| json!({"slug": "ada", "name": name, "version": version});

    let mut c = content("by-ada", "By Ada");
    c["author_id"] = author["id"].clone();
    let (_, draft) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "article", "locale": "fa", "content": c}),
    )
    .await;
    let (status, v) = put(&env.editor(), &uri, change(1, "Ada L.")).await;
    assert_eq!(status, StatusCode::OK, "only a draft names them: {v}");
    publish(&env, &draft).await;
    let (status, _) = put(&env.editor(), &uri, change(2, "Someone")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = put(&env.publisher(), &uri, change(1, "Stale")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, v) = put(&env.publisher(), &uri, change(2, "Ada Lovelace")).await;
    assert_eq!((status, &v["version"]), (StatusCode::OK, &json!(3)), "{v}");

    let (_, spare) = post(
        &env.editor(),
        "/api/v1/admin/cms/authors",
        json!({"slug": "spare", "name": "Spare"}),
    )
    .await;
    let spare = format!("/api/v1/admin/cms/authors/{}", id(&spare));
    let (status, ..) = call(&env.editor(), "DELETE", &spare, None, &[]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let trail = trail(&env, "cms_author").await;
    let actions: Vec<&str> = trail.iter().map(|(action, ..)| action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "author.create",
            "author.update",
            "author.update",
            "author.create",
            "author.delete"
        ]
    );
    assert_eq!(trail[2].1["name"], "Ada L.");
    assert_eq!(trail[2].2["name"], "Ada Lovelace");
}

#[tokio::test]
async fn an_author_cannot_go_while_an_entry_takes_them() {
    let env = Env::new().await;
    for round in 0..5 {
        let (_, author) = post(
            &env.editor(),
            "/api/v1/admin/cms/authors",
            json!({"slug": format!("a{round}"), "name": "A"}),
        )
        .await;
        let mut c = content(&format!("e{round}"), "E");
        c["author_id"] = author["id"].clone();
        let editor = env.editor();
        let uri = format!("/api/v1/admin/cms/authors/{}", id(&author));
        let ((saved, _), (deleted, ..)) = tokio::join!(
            post(
                &editor,
                "/api/v1/admin/cms/entries",
                json!({"kind": "article", "locale": "fa", "content": c}),
            ),
            call(&editor, "DELETE", &uri, None, &[]),
        );
        assert!(
            matches!(
                (saved, deleted),
                (StatusCode::CREATED, StatusCode::CONFLICT)
                    | (StatusCode::UNPROCESSABLE_ENTITY, StatusCode::NO_CONTENT)
            ),
            "{saved} {deleted}"
        );
    }
}

#[tokio::test]
async fn a_placement_shows_at_most_a_hundred_banners() {
    let env = Env::new().await;
    env.exec(
        "INSERT INTO cms.banners (id, placement, locale, image_url)
         SELECT gen_random_uuid(), 'home', 'fa', '/b.webp' FROM generate_series(1, 120)",
    )
    .await;
    let (_, v) = get(&env.anon(), "/api/v1/public/banners?placement=home").await;
    assert_eq!(v["count"], 100);
}

#[tokio::test]
async fn the_public_article_list_reads_an_index_in_order() {
    let env = Env::new().await;
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    kit_db::sqlx::query("SET enable_seqscan = off")
        .execute(&mut *conn)
        .await
        .unwrap();
    let plan: Vec<String> = kit_db::sqlx::query_scalar(
        "EXPLAIN SELECT e.id FROM cms.entries e
          WHERE e.kind = 'article' AND e.locale = 'fa'
            AND (e.status = 'published' OR (e.status = 'scheduled' AND e.publish_at <= now()))
          ORDER BY CASE e.status WHEN 'scheduled' THEN e.publish_at ELSE e.published_at END DESC,
                   e.id DESC LIMIT 20",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    let plan = plan.join("\n");
    assert!(plan.contains("entries_public_order_idx"), "{plan}");
    assert!(!plan.contains("Sort"), "{plan}");
}
