//! Entries through the staff routes: permissions, status changes, revisions, events.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use axum::http::StatusCode;
use kit_api::Api;
use mod_cms::Cms;
use serde_json::{Value, json};

use common::*;

#[tokio::test]
async fn route_table_is_valid_and_messages_cover_every_code() {
    let api = Api::<Cms>::new().module(mod_cms::routes());
    api.validate().expect("valid route table");
    kit_http::i18n::register(mod_cms::MESSAGES);
    let known = kit_http::i18n::registered_codes();
    for code in api.error_codes() {
        assert!(known.contains(&code), "no message for {code}");
    }
    for m in mod_cms::MESSAGES {
        assert!(
            !m.fa.is_empty() && !m.ar.is_empty() && !m.en.is_empty(),
            "{}",
            m.code
        );
    }
}

#[tokio::test]
async fn drafts_are_invisible_and_publishing_shows_them() {
    let env = Env::new().await;
    let anon = env.anon();
    let draft = create(&env, "article", "fa", "first-post").await;
    assert_eq!(draft["status"], "draft");
    assert_eq!(draft["version"], 1);
    assert_eq!(draft["path"], "/blog/first-post");
    // Markdown is stored raw, never rendered or stripped.
    assert!(
        draft["content"]["body"]
            .as_str()
            .unwrap()
            .contains("<script>")
    );

    let (st, _) = get(&anon, "/api/v1/public/articles/first-post").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, list) = get(&anon, "/api/v1/public/articles").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["count"], 0);

    let live = publish(&env, &draft).await;
    assert_eq!(live["status"], "published");
    assert_eq!(live["version"], 2);
    assert!(live["published_at"].is_string());

    let (st, a) = get(&anon, "/api/v1/public/articles/first-post").await;
    assert_eq!(st, StatusCode::OK, "{a}");
    assert_eq!(a["title"], "Title first-post");
    assert_eq!(a["path"], "/blog/first-post");
    assert_eq!(a["meta"]["noindex"], false);
    let (_, list) = get(&anon, "/api/v1/public/articles").await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["results"][0]["slug"], "first-post");

    // A static page is not an article.
    let (st, _) = get(&anon, "/api/v1/public/pages/first-post").await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Archiving takes it offline again; so does going back to draft.
    let (st, arch) = set_status(&env, &live, "archived", None).await;
    assert_eq!(st, StatusCode::OK, "{arch}");
    let (st, _) = get(&anon, "/api/v1/public/articles/first-post").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        env.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'cms.unpublished'")
            .await,
        1
    );
    // Archived cannot jump to scheduled; back to draft first.
    let (st, v) = set_status(&env, &arch, "scheduled", Some("2099-01-01T00:00:00Z")).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "invalid_status_change");
}

#[tokio::test]
async fn publishing_needs_content() {
    let env = Env::new().await;
    let (st, d) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "page", "locale": "fa", "content": {"slug": "about", "title": "About"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{d}");
    let (st, v) = set_status(&env, &d, "published", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["body"][0], m("field_required"));
    // The failed attempt changed nothing.
    let (_, cur) = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{}", id(&d)),
    )
    .await;
    assert_eq!(cur["status"], "draft");
    assert_eq!(cur["version"], 1);
}

#[tokio::test]
async fn scheduled_entries_appear_when_due() {
    let env = Env::new().await;
    let anon = env.anon();
    let draft = create(&env, "article", "fa", "later").await;

    // In the past or missing: 422.
    let (st, v) = set_status(&env, &draft, "scheduled", Some("2020-01-01T00:00:00Z")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["publish_at"][0], m("field_invalid"));
    let (st, v) = set_status(&env, &draft, "scheduled", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["publish_at"][0], m("field_required"));

    // An editor may not schedule.
    let (st, _) = post(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}/status", id(&draft)),
        json!({"version": 1, "status": "scheduled", "publish_at": "2099-01-01T00:00:00Z"}),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, sched) = set_status(&env, &draft, "scheduled", Some("2099-01-01T00:00:00Z")).await;
    assert_eq!(st, StatusCode::OK, "{sched}");
    assert_eq!(sched["status"], "scheduled");
    // Not yet due: invisible everywhere public.
    assert_eq!(
        get(&anon, "/api/v1/public/articles/later").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&anon, "/api/v1/public/articles").await.1["count"], 0);
    assert_eq!(
        get(&anon, "/api/v1/public/sitemap").await.1["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    // `cms.published` is queued for the due time, not now.
    assert_eq!(
        env.count(
            "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'cms.published' AND run_at > now() + interval '1 year'"
        )
        .await,
        1
    );

    // Time passes (the publisher's job is only the schedule; visibility is computed).
    env.exec(
        "UPDATE cms.entries SET publish_at = now() - interval '1 minute' WHERE slug = 'later'",
    )
    .await;
    let (st, a) = get(&anon, "/api/v1/public/articles/later").await;
    assert_eq!(st, StatusCode::OK, "{a}");
    assert_eq!(get(&anon, "/api/v1/public/articles").await.1["count"], 1);
    assert_eq!(
        get(&anon, "/api/v1/public/sitemap").await.1["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // The shown date is the scheduled time.
    let shown = chrono::DateTime::parse_from_rfc3339(a["published_at"].as_str().unwrap()).unwrap();
    let ago = (chrono::Utc::now() - shown.to_utc()).num_seconds();
    assert!((55..600).contains(&ago), "{ago} s ago");
}

#[tokio::test]
async fn slug_change_of_a_public_entry_creates_a_redirect() {
    let env = Env::new().await;
    let anon = env.anon();
    let draft = create(&env, "article", "fa", "old-slug").await;

    // Draft slug changes leave no history: nobody ever saw the URL.
    let (st, d2) = put(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}", id(&draft)),
        json!({"version": 1, "content": content("older-slug", "T")}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d2}");
    assert_eq!(env.count("SELECT count(*) FROM cms.redirects").await, 0);
    let (st, d3) = put(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}", id(&draft)),
        json!({"version": 2, "content": content("old-slug", "T")}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d3}");
    let live = publish(&env, &d3).await;

    // Live edits need cms.publish.
    let (st, _) = put(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}", id(&live)),
        json!({"version": live["version"], "content": content("new-slug", "T")}),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, moved) = put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&live)),
        json!({"version": live["version"], "content": content("new-slug", "T")}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{moved}");
    let (st, r) = get(&anon, "/api/v1/public/redirects?path=/blog/old-slug").await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!(r["to_path"], "/blog/new-slug");
    assert_eq!(r["status_code"], 301);
    // Trailing slash and URL-encoding do not matter.
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=/blog/old-slug/")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=/blog/nothing")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // The old slug is gone, the new one serves.
    assert_eq!(
        get(&anon, "/api/v1/public/articles/old-slug").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&anon, "/api/v1/public/articles/new-slug").await.0,
        StatusCode::OK
    );

    // A second change re-points the first redirect (no chains).
    let (st, moved2) = put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&moved)),
        json!({"version": moved["version"], "content": content("newest-slug", "T")}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{moved2}");
    let (_, r1) = get(&anon, "/api/v1/public/redirects?path=/blog/old-slug").await;
    assert_eq!(r1["to_path"], "/blog/newest-slug");
    let (_, r2) = get(&anon, "/api/v1/public/redirects?path=/blog/new-slug").await;
    assert_eq!(r2["to_path"], "/blog/newest-slug");
    assert_eq!(
        env.count("SELECT count(*) FROM cms.redirects WHERE auto")
            .await,
        2
    );

    // Going back to an old slug removes the redirect that would loop.
    let (st, back) = put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&moved2)),
        json!({"version": moved2["version"], "content": content("old-slug", "T")}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{back}");
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=/blog/old-slug")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (_, r) = get(&anon, "/api/v1/public/redirects?path=/blog/newest-slug").await;
    assert_eq!(r["to_path"], "/blog/old-slug");
    assert_eq!(
        env.count("SELECT count(*) FROM cms.redirects WHERE from_path = to_path")
            .await,
        0
    );

    // Redirects of the English locale carry the locale prefix.
    let en = create(&env, "page", "en", "terms").await;
    let en = publish(&env, &en).await;
    put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&en)),
        json!({"version": en["version"], "content": content("terms-of-use", "T")}),
    )
    .await;
    let (_, r) = get(&anon, "/api/v1/public/redirects?path=/en/pages/terms").await;
    assert_eq!(r["to_path"], "/en/pages/terms-of-use");
}

#[tokio::test]
async fn revisions_are_stored_and_restorable() {
    let env = Env::new().await;
    let anon = env.anon();
    let d = create(&env, "article", "fa", "rev").await;
    let eid = id(&d).to_owned();
    let mut c2 = content("rev", "Second title");
    c2["body"] = json!("second body");
    let (st, d2) = put(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{eid}"),
        json!({"version": 1, "content": c2}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d2}");
    assert_eq!(d2["version"], 2);

    let (st, revs) = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{eid}/revisions"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(revs["count"], 2);
    assert_eq!(revs["results"][0]["number"], 2);
    assert_eq!(revs["results"][0]["title"], "Second title");
    let (_, r1) = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{eid}/revisions/1"),
    )
    .await;
    assert_eq!(r1["content"]["title"], "Title rev");
    assert_eq!(
        get(
            &env.viewer(),
            &format!("/api/v1/admin/cms/entries/{eid}/revisions/9")
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Publish, then restore revision 1 (needs cms.publish: the entry is live).
    let live = publish(&env, &d2).await;
    let uri = format!("/api/v1/admin/cms/entries/{eid}/revisions/1/restore");
    let (st, _) = post(&env.editor(), &uri, json!({"version": live["version"]})).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, stale) = post(&env.publisher(), &uri, json!({"version": 1})).await;
    assert_eq!(st, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"]["code"], "version_conflict");
    let (st, restored) = post(&env.publisher(), &uri, json!({"version": live["version"]})).await;
    assert_eq!(st, StatusCode::OK, "{restored}");
    assert_eq!(restored["content"]["title"], "Title rev");
    assert_eq!(restored["status"], "published");
    // The live page shows the restored text.
    let (_, a) = get(&anon, "/api/v1/public/articles/rev").await;
    assert_eq!(a["title"], "Title rev");
    // The restore is itself a revision that points at its source.
    let (_, revs) = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{eid}/revisions"),
    )
    .await;
    assert_eq!(revs["count"], 3);
    assert_eq!(revs["results"][0]["restored_from"], 1);
    // Saving a live entry queued a purge event per version.
    assert!(
        env.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'cms.published'")
            .await
            >= 2
    );
}

#[tokio::test]
async fn permissions_are_enforced() {
    let env = Env::new().await;
    let body = entry_body("article", "fa", "perm");
    // Anonymous: 401 on every admin route.
    let (st, _) = get(&env.anon(), "/api/v1/admin/cms/entries").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // Viewer reads, cannot write.
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/cms/entries").await.0,
        StatusCode::OK
    );
    assert_eq!(
        post(&env.viewer(), "/api/v1/admin/cms/entries", body.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &env.viewer(),
            "/api/v1/admin/cms/authors",
            json!({"slug": "a", "name": "A"})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Someone with no cms permission cannot even read.
    let nobody = env.as_user(5, &[]);
    assert_eq!(
        get(&nobody, "/api/v1/admin/cms/entries").await.0,
        StatusCode::FORBIDDEN
    );
    // Editor creates and edits drafts, cannot publish or archive live content.
    let d = create(&env, "article", "fa", "perm").await;
    let (st, v) = post(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}/status", id(&d)),
        json!({"version": 1, "status": "published"}),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["code"], "permission_denied");
    let live = publish(&env, &d).await;
    let (st, _) = post(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}/status", id(&live)),
        json!({"version": live["version"], "status": "draft"}),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // An editor may archive a draft.
    let d2 = create(&env, "article", "fa", "perm-2").await;
    let (st, _) = post(
        &env.editor(),
        &format!("/api/v1/admin/cms/entries/{}/status", id(&d2)),
        json!({"version": 1, "status": "archived"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    // Public endpoints need no sign-in.
    assert_eq!(
        get(&env.anon(), "/api/v1/public/articles/perm").await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn version_conflicts_answer_409() {
    let env = Env::new().await;
    let d = create(&env, "article", "fa", "conc").await;
    let uri = format!("/api/v1/admin/cms/entries/{}", id(&d));
    let (st, d2) = put(
        &env.editor(),
        &uri,
        json!({"version": 1, "content": content("conc", "A")}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d2}");
    // Two editors started from version 1: the second loses.
    let (st, v) = put(
        &env.editor(),
        &uri,
        json!({"version": 1, "content": content("conc", "B")}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "version_conflict");
    let (_, cur) = get(&env.viewer(), &uri).await;
    assert_eq!(cur["content"]["title"], "A");
    // Status changes carry the version too.
    let (st, v) = post(
        &env.publisher(),
        &format!("{uri}/status"),
        json!({"version": 1, "status": "published"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    // Authors, banners and redirects as well.
    let (_, a) = post(
        &env.editor(),
        "/api/v1/admin/cms/authors",
        json!({"slug": "sara", "name": "Sara"}),
    )
    .await;
    let au = format!("/api/v1/admin/cms/authors/{}", id(&a));
    assert_eq!(
        put(
            &env.editor(),
            &au,
            json!({"version": 1, "slug": "sara", "name": "S2"})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, v) = put(
        &env.editor(),
        &au,
        json!({"version": 1, "slug": "sara", "name": "S3"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    // A missing id is 404, not 409.
    let (st, _) = put(
        &env.editor(),
        &format!("/api/v1/admin/cms/authors/{}", uid(77)),
        json!({"version": 1, "slug": "x", "name": "X"}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn locales_are_separate_and_translations_are_grouped() {
    let env = Env::new().await;
    let anon = env.anon();
    // The same slug may exist in every locale.
    let fa = create(&env, "article", "fa", "gift-cards").await;
    let en_body = json!({"kind": "article", "locale": "en", "translation_of": id(&fa),
                         "content": content("gift-cards", "English title")});
    let (st, en) = post(&env.editor(), "/api/v1/admin/cms/entries", en_body.clone()).await;
    assert_eq!(st, StatusCode::CREATED, "{en}");
    assert_eq!(en["translation_group"], fa["translation_group"]);
    assert_eq!(en["path"], "/en/blog/gift-cards");
    // One entry per locale in a group; one slug per locale and kind.
    let (st, v) = post(&env.editor(), "/api/v1/admin/cms/entries", json!({"kind": "article", "locale": "en", "translation_of": id(&fa), "content": content("other", "x")})).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "translation_exists");
    let (st, v) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        entry_body("article", "fa", "gift-cards"),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "slug_taken");
    // A translation must have the same kind.
    let (st, v) = post(&env.editor(), "/api/v1/admin/cms/entries", json!({"kind": "page", "locale": "ar", "translation_of": id(&fa), "content": content("x", "x")})).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    publish(&env, &fa).await;
    // Only the Persian one is public; the English draft stays hidden, and there is no leak
    // across locales.
    assert_eq!(
        get(&anon, "/api/v1/public/articles/gift-cards").await.0,
        StatusCode::OK
    );
    assert_eq!(
        get(&anon, "/api/v1/public/articles/gift-cards?locale=en")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&anon, "/api/v1/public/articles/gift-cards?locale=ar")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&anon, "/api/v1/public/articles?locale=en").await.1["count"],
        0
    );
    let (_, a) = get(&anon, "/api/v1/public/articles/gift-cards").await;
    assert_eq!(a["translations"].as_array().unwrap().len(), 0);

    publish(&env, &en).await;
    let (_, a) = get(&anon, "/api/v1/public/articles/gift-cards").await;
    assert_eq!(a["title"], "Title gift-cards");
    assert_eq!(a["translations"][0]["locale"], "en");
    assert_eq!(a["translations"][0]["path"], "/en/blog/gift-cards");
    let (_, e) = get(&anon, "/api/v1/public/articles/gift-cards?locale=en").await;
    assert_eq!(e["title"], "English title");
    assert_eq!(e["translations"][0]["locale"], "fa");
    // Admin filters by locale and shows the group's other members.
    let (_, l) = get(&env.viewer(), "/api/v1/admin/cms/entries?locale=en").await;
    assert_eq!(l["count"], 1);
    let (_, d) = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{}", id(&fa)),
    )
    .await;
    assert_eq!(d["translations"][0]["locale"], "en");
    // Unknown locale is a validation error.
    assert_eq!(
        get(&anon, "/api/v1/public/articles?locale=de").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn validation_rules() {
    let env = Env::new().await;
    let ed = env.editor();
    let try_create = |c: Value, kind: &'static str| {
        let ed = ed.clone();
        async move {
            post(
                &ed,
                "/api/v1/admin/cms/entries",
                json!({"kind": kind, "locale": "fa", "content": c}),
            )
            .await
        }
    };
    // Slugs: lowercase Latin, digits, hyphen, Persian/Arabic letters.
    for bad in [
        "Upper",
        "has space",
        "-lead",
        "trail-",
        "dou--ble",
        "a_b",
        "a/b",
        "نقطه.",
        "",
    ] {
        let (st, v) = try_create(content(bad, "T"), "article").await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        assert!(fields(&v)["slug"].is_array(), "{bad}");
    }
    for ok in [
        "abc-123",
        "خرید-گیفت-کارت",
        "پرداخت-۱۲۳",
        "مقاله-arabic-مقالة",
    ] {
        let (st, v) = try_create(content(ok, "T"), "article").await;
        assert_eq!(st, StatusCode::CREATED, "{ok}: {v}");
    }
    // The Persian slug is addressable on the public API after publishing.
    let (_, l) = get(&env.viewer(), "/api/v1/admin/cms/entries?search=خرید").await;
    assert_eq!(l["count"], 1);
    let e = l["results"][0].clone();
    let e = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{}", id(&e)),
    )
    .await
    .1;
    publish(&env, &e).await;
    let (st, a) = get(&env.anon(), "/api/v1/public/articles/%D8%AE%D8%B1%DB%8C%D8%AF-%DA%AF%DB%8C%D9%81%D8%AA-%DA%A9%D8%A7%D8%B1%D8%AA").await;
    assert_eq!(st, StatusCode::OK, "{a}");
    assert_eq!(a["path"], "/blog/خرید-گیفت-کارت");

    // URLs: https or site-relative only.
    let mut base = content("urls", "T");
    for (field, bad) in [
        ("canonical_url", "http://example.com/x"),
        ("og_image_url", "javascript:alert(1)"),
        ("og_image_url", "//evil.example/x.png"),
        ("canonical_url", "https://user@example.com/x"),
        ("og_image_url", "data:image/png;base64,AAAA"),
        ("canonical_url", "https://exa mple.com"),
        ("canonical_url", "/with space"),
    ] {
        base[field] = json!(bad);
        let (st, v) = try_create(base.clone(), "article").await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        assert_eq!(fields(&v)[field][0], m("field_invalid"), "{bad}");
        base[field] = Value::Null;
    }
    base["canonical_url"] = json!("https://example.com/blog/urls");
    base["og_image_url"] = json!("/media/og.png");
    assert_eq!(try_create(base, "article").await.0, StatusCode::CREATED);

    // Lengths.
    let mut c = content("lengths", &"x".repeat(201));
    c["meta_description"] = json!("d".repeat(321));
    c["excerpt"] = json!("e".repeat(501));
    let (st, v) = try_create(c, "article").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    for f in ["title", "meta_description", "excerpt"] {
        assert_eq!(fields(&v)[f][0], m("field_too_long"), "{f}");
    }
    let (st, v) = try_create(content("empty-title", "   "), "article").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(fields(&v)["title"][0], m("field_required"));

    // FAQ items only on faq_group.
    let mut c = content("faq-on-article", "T");
    c["faq_items"] = json!([{"question": "q", "answer": "a"}]);
    assert_eq!(
        try_create(c.clone(), "article").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(try_create(c, "faq_group").await.0, StatusCode::CREATED);
    // An unknown author is rejected; unknown kind is a body error.
    let mut c = content("ghost-author", "T");
    c["author_id"] = json!(uid(404).to_string());
    let (st, v) = try_create(c, "article").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["author_id"][0], m("field_invalid"));
    let (st, _) = post(
        &ed,
        "/api/v1/admin/cms/entries",
        json!({"kind": "video", "locale": "fa", "content": content("v", "V")}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn faq_groups_authors_and_article_filter() {
    let env = Env::new().await;
    let anon = env.anon();
    let (st, au) = post(
        &env.editor(),
        "/api/v1/admin/cms/authors",
        json!({"slug": "sara-ahmadi", "name": "Sara Ahmadi", "bio": "Editor", "avatar_url": "https://cdn.example.com/s.jpg"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{au}");
    let (st, v) = post(
        &env.editor(),
        "/api/v1/admin/cms/authors",
        json!({"slug": "sara-ahmadi", "name": "Dup"}),
    )
    .await;
    assert_eq!(
        (st, v["error"]["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "slug_taken")
    );
    let (st, _) = post(
        &env.editor(),
        "/api/v1/admin/cms/authors",
        json!({"slug": "bad", "name": "B", "avatar_url": "http://x.example/a.png"}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, none) = get(&anon, "/api/v1/public/authors/sara-ahmadi").await;
    assert_eq!(
        (&none["article_count"], &none["locales"]),
        (&json!(0), &json!([]))
    );

    // Two articles, one by Sara, and an English draft of hers that does not count.
    let mut c = content("by-sara", "By Sara");
    c["author_id"] = au["id"].clone();
    let (_, a1) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "article", "locale": "fa", "content": c}),
    )
    .await;
    let a2 = create(&env, "article", "fa", "anonymous-post").await;
    let mut c = content("by-sara-en", "By Sara");
    c["author_id"] = au["id"].clone();
    let (st, draft) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "article", "locale": "en", "content": c}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{draft}");
    publish(&env, &a1).await;
    publish(&env, &a2).await;
    let (_, l) = get(&anon, "/api/v1/public/articles?author=sara-ahmadi").await;
    assert_eq!(l["count"], 1);
    assert_eq!(l["results"][0]["author"]["name"], "Sara Ahmadi");
    let (st, p) = get(&anon, "/api/v1/public/authors/sara-ahmadi").await;
    assert_eq!(st, StatusCode::OK, "{p}");
    assert_eq!(p["article_count"], 1);
    assert_eq!(p["bio"], "Editor");
    assert_eq!(
        get(&anon, "/api/v1/public/authors/nobody").await.0,
        StatusCode::NOT_FOUND
    );
    let (_, list) = get(&anon, "/api/v1/public/authors").await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["results"][0]["locales"], json!(["fa"]));
    publish(&env, &draft).await;
    let (_, list) = get(&anon, "/api/v1/public/authors").await;
    assert_eq!(list["results"][0]["locales"], json!(["en", "fa"]));
    // An author with entries cannot be deleted.
    let uri = format!("/api/v1/admin/cms/authors/{}", id(&au));
    let (st, v, _) = call(&env.editor(), "DELETE", &uri, None, &[]).await;
    assert_eq!(
        (st, v["error"]["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "author_in_use")
    );

    // FAQ group with questions.
    let (st, f) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "faq_group", "locale": "fa", "content": {"slug": "payments", "title": "Payments",
            "faq_items": [{"question": "How?", "answer": "**Card**"}, {"question": "When?", "answer": "Now"}]}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{f}");
    // Empty FAQ group cannot go live.
    let (_, empty) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "faq_group", "locale": "fa", "content": {"slug": "empty", "title": "E"}}),
    )
    .await;
    let (st, v) = set_status(&env, &empty, "published", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["faq_items"][0], m("field_required"));
    publish(&env, &f).await;
    let (_, g) = get(&anon, "/api/v1/public/faq-groups").await;
    assert_eq!(g["count"], 1);
    assert_eq!(g["results"][0]["faq_items"].as_array().unwrap().len(), 2);
    assert_eq!(g["results"][0]["faq_items"][0]["answer"], "**Card**");
    assert_eq!(
        get(&anon, "/api/v1/public/faq-groups/payments").await.0,
        StatusCode::OK
    );
    assert_eq!(
        get(&anon, "/api/v1/public/faq-groups?locale=en").await.1["count"],
        0
    );

    // Now delete the author after detaching: still blocked while any revision-free entry
    // references it, so remove via a fresh unused author.
    let (_, tmp) = post(
        &env.editor(),
        "/api/v1/admin/cms/authors",
        json!({"slug": "temp", "name": "Temp"}),
    )
    .await;
    let tmp_uri = format!("/api/v1/admin/cms/authors/{}", id(&tmp));
    assert_eq!(
        call(&env.editor(), "DELETE", &tmp_uri, None, &[]).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(get(&env.viewer(), &tmp_uri).await.0, StatusCode::NOT_FOUND);
}

/// Another module reads articles by group: the same rule as the public routes decides what shows.
#[tokio::test]
async fn articles_are_read_by_group_with_the_public_visibility_rule() {
    let env = Env::new().await;
    let live = create(&env, "article", "fa", "live").await;
    publish(&env, &live).await;
    let draft = create(&env, "article", "fa", "draft").await;
    let page = create(&env, "page", "fa", "about").await;
    publish(&env, &page).await;
    let group =
        |v: &Value| -> kit_db::Uuid { v["translation_group"].as_str().unwrap().parse().unwrap() };
    let asked = [group(&live), group(&draft), group(&page), uid(999)];
    let mut heads = env.state.articles_in_groups(&asked).await.unwrap();
    heads.sort_by_key(|h| !h.visible);
    let seen: Vec<_> = heads
        .iter()
        .map(|h| {
            (
                h.translation_group,
                h.locale.as_str(),
                h.title.as_str(),
                h.visible,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (asked[0], "fa", "Title live", true),
            (asked[1], "fa", "Title draft", false),
        ]
    );
    assert_eq!(heads[0].excerpt, "ex");

    let read = |g, l| env.state.public_article(g, l);
    let a = read(asked[0], "fa").await.unwrap().expect("public");
    assert_eq!(a.title, "Title live");
    assert!(a.body.starts_with("# Body"));
    assert_eq!(read(asked[0], "en").await.unwrap(), None);
    assert_eq!(read(asked[1], "fa").await.unwrap(), None, "a draft");
    assert_eq!(read(asked[2], "fa").await.unwrap(), None, "a page");
}
