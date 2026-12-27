//! Banners, redirects, authors and the public, cacheable endpoints.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use common::*;

#[tokio::test]
async fn banners_by_placement_locale_and_window() {
    let env = Env::new().await;
    let anon = env.anon();
    let mk = |placement: &str, locale: &str, order: i32, extra: Value| {
        let mut b = json!({"placement": placement, "locale": locale, "image_url": "https://cdn.example.com/b.webp",
                           "mobile_image_url": "/m.webp", "link_url": "/shop", "alt": "alt", "sort_order": order});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    let ed = env.publisher();
    let (st, b1) = post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk("home_main", "fa", 2, json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{b1}");
    post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk("home_main", "fa", 1, json!({"alt": "first"})),
    )
    .await;
    post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk("home_second", "fa", 0, json!({})),
    )
    .await;
    post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk("home_main", "en", 0, json!({})),
    )
    .await;
    post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk("home_main", "fa", 0, json!({"active": false})),
    )
    .await;
    post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk(
            "home_main",
            "fa",
            0,
            json!({"active_from": "2099-01-01T00:00:00Z"}),
        ),
    )
    .await;
    post(
        &ed,
        "/api/v1/admin/cms/banners",
        mk(
            "home_main",
            "fa",
            0,
            json!({"active_until": "2020-01-01T00:00:00Z"}),
        ),
    )
    .await;
    let (_, l) = get(&anon, "/api/v1/public/banners?placement=home_main").await;
    assert_eq!(l["count"], 2, "{l}");
    assert_eq!(l["results"][0]["alt"], "first");
    assert_eq!(l["results"][0]["sort_order"], 1);
    assert_eq!(
        get(
            &anon,
            "/api/v1/public/banners?placement=home_main&locale=en"
        )
        .await
        .1["count"],
        1
    );
    assert_eq!(
        get(&anon, "/api/v1/public/banners?placement=home_second")
            .await
            .1["count"],
        1
    );
    assert_eq!(
        get(&anon, "/api/v1/public/banners?placement=nothing")
            .await
            .1["count"],
        0
    );
    assert_eq!(
        get(&anon, "/api/v1/public/banners").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Admin sees all seven.
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/cms/banners").await.1["count"],
        7
    );
    // Validation.
    for bad in [
        mk("Home Main", "fa", 0, json!({})),
        mk(
            "home_main",
            "fa",
            0,
            json!({"image_url": "http://x.example/b.png"}),
        ),
        mk("home_main", "fa", 0, json!({"link_url": "javascript:x"})),
        mk("home_main", "fa", -1, json!({})),
        mk(
            "home_main",
            "fa",
            0,
            json!({"active_from": "2030-01-01T00:00:00Z", "active_until": "2029-01-01T00:00:00Z"}),
        ),
    ] {
        let (st, v) = post(&ed, "/api/v1/admin/cms/banners", bad.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }
    // Update and delete.
    let uri = format!("/api/v1/admin/cms/banners/{}", id(&b1));
    let mut upd = mk("home_main", "fa", 5, json!({"alt": "changed"}));
    upd["version"] = json!(1);
    let (st, v) = put(&ed, &uri, upd).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["version"], 2);
    assert_eq!(
        call(&ed, "DELETE", &uri, None, &[]).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&ed, "DELETE", &uri, None, &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn manual_redirects() {
    let env = Env::new().await;
    let anon = env.anon();
    let ed = env.publisher();
    let (st, r) = post(
        &ed,
        "/api/v1/admin/cms/redirects",
        json!({"from_path": "/shop/product/x/", "to_path": "/shop/x"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    assert_eq!(r["from_path"], "/shop/product/x");
    assert_eq!(r["status_code"], 301);
    assert_eq!(r["auto"], false);
    let (_, l) = get(&anon, "/api/v1/public/redirects?path=/shop/product/x").await;
    assert_eq!(l["to_path"], "/shop/x");
    // Persian paths round trip (percent-encoded in the URL).
    post(&ed, "/api/v1/admin/cms/redirects", json!({"from_path": "/shop/دسته", "to_path": "https://example.com/shop", "status_code": 302})).await;
    let (st, l) = get(
        &anon,
        "/api/v1/public/redirects?path=%2Fshop%2F%D8%AF%D8%B3%D8%AA%D9%87",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{l}");
    assert_eq!(l["status_code"], 302);
    assert_eq!(l["to_path"], "https://example.com/shop");
    // Duplicates, loops, bad input.
    let (st, v) = post(
        &ed,
        "/api/v1/admin/cms/redirects",
        json!({"from_path": "/shop/product/x", "to_path": "/other"}),
    )
    .await;
    assert_eq!(
        (st, v["error"]["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "redirect_exists")
    );
    let (st, v) = post(
        &ed,
        "/api/v1/admin/cms/redirects",
        json!({"from_path": "/shop/x", "to_path": "/shop/product/x"}),
    )
    .await;
    assert_eq!(
        (st, v["error"]["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "redirect_loop")
    );
    for bad in [
        json!({"from_path": "no-slash", "to_path": "/a"}),
        json!({"from_path": "/a?x=1", "to_path": "/b"}),
        json!({"from_path": "/a", "to_path": "http://example.com"}),
        json!({"from_path": "/a", "to_path": "/a"}),
        json!({"from_path": "/a", "to_path": "/b", "status_code": 307}),
        json!({"from_path": "//evil.example", "to_path": "/b"}),
    ] {
        let (st, v) = post(&ed, "/api/v1/admin/cms/redirects", bad.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=bad").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(&anon, "/api/v1/public/redirects").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Update then delete.
    let uri = format!("/api/v1/admin/cms/redirects/{}", id(&r));
    let (st, u) = put(&ed, &uri, json!({"version": 1, "from_path": "/shop/product/x", "to_path": "/shop/y", "status_code": 302})).await;
    assert_eq!(st, StatusCode::OK, "{u}");
    assert_eq!(u["version"], 2);
    let (st, _) = put(
        &ed,
        &uri,
        json!({"version": 1, "from_path": "/shop/product/x", "to_path": "/shop/z"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/cms/redirects?auto=false")
            .await
            .1["count"],
        2
    );
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/cms/redirects?auto=true")
            .await
            .1["count"],
        0
    );
    assert_eq!(
        call(&ed, "DELETE", &uri, None, &[]).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=/shop/product/x")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // A draft leaves a redirect from its path alone; the page takes the path over when it goes public.
    post(
        &ed,
        "/api/v1/admin/cms/redirects",
        json!({"from_path": "/blog/taken-over", "to_path": "/elsewhere"}),
    )
    .await;
    let draft = create(&env, "article", "fa", "taken-over").await;
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=/blog/taken-over")
            .await
            .0,
        StatusCode::OK
    );
    publish(&env, &draft).await;
    assert_eq!(
        get(&anon, "/api/v1/public/redirects?path=/blog/taken-over")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn public_responses_are_cacheable_with_etag() {
    let env = Env::new().await;
    let anon = env.anon();
    let d = create(&env, "page", "fa", "about").await;
    publish(&env, &d).await;
    let (st, v, h) = call(&anon, "GET", "/api/v1/public/pages/about", None, &[]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let tag = h
        .get(header::ETAG)
        .expect("etag")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        h.get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("public")
    );
    assert_eq!(h.get(header::CONTENT_TYPE).unwrap(), "application/json");
    // Conditional request: 304, no body, same ETag.
    let (st, body, h2) = call(
        &anon,
        "GET",
        "/api/v1/public/pages/about",
        None,
        &[("if-none-match", &tag)],
    )
    .await;
    assert_eq!(st, StatusCode::NOT_MODIFIED);
    assert!(body.is_null());
    assert_eq!(h2.get(header::ETAG).unwrap().to_str().unwrap(), tag);
    let weak = format!("W/{tag}");
    assert_eq!(
        call(
            &anon,
            "GET",
            "/api/v1/public/pages/about",
            None,
            &[("if-none-match", &weak)]
        )
        .await
        .0,
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        call(
            &anon,
            "GET",
            "/api/v1/public/pages/about",
            None,
            &[("if-none-match", "\"nope\"")]
        )
        .await
        .0,
        StatusCode::OK
    );
    // A change yields a new ETag.
    let (_, cur) = get(
        &env.viewer(),
        &format!("/api/v1/admin/cms/entries/{}", id(&d)),
    )
    .await;
    let mut c = content("about", "About us");
    c["body"] = json!("new body");
    put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&d)),
        json!({"version": cur["version"], "content": c}),
    )
    .await;
    let (_, _, h3) = call(
        &anon,
        "GET",
        "/api/v1/public/pages/about",
        None,
        &[("if-none-match", &tag)],
    )
    .await;
    assert_ne!(h3.get(header::ETAG).unwrap().to_str().unwrap(), tag);
    // Lists carry ETags too.
    let (_, _, h) = call(&anon, "GET", "/api/v1/public/articles", None, &[]).await;
    assert!(h.get(header::ETAG).is_some());
}

#[tokio::test]
async fn sitemap_lists_indexable_public_entries_with_lastmod() {
    let env = Env::new().await;
    let anon = env.anon();
    let a = create(&env, "article", "fa", "in-sitemap").await;
    publish(&env, &a).await;
    let en = create(&env, "article", "en", "english-one").await;
    publish(&env, &en).await;
    let p = create(&env, "page", "fa", "about").await;
    publish(&env, &p).await;
    // noindex and drafts stay out.
    let mut c = content("hidden", "Hidden");
    c["noindex"] = json!(true);
    let (_, h) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        json!({"kind": "article", "locale": "fa", "content": c}),
    )
    .await;
    publish(&env, &h).await;
    create(&env, "article", "fa", "just-a-draft").await;
    // Back-date one entry so lastmod is checkable.
    env.exec("UPDATE cms.entries SET updated_at = '2026-01-02T03:04:05Z' WHERE slug = 'about'")
        .await;

    let (st, s) = get(&anon, "/api/v1/public/sitemap").await;
    assert_eq!(st, StatusCode::OK, "{s}");
    let items = s["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{s}");
    let about = items.iter().find(|i| i["slug"] == "about").unwrap();
    assert_eq!(about["lastmod"], "2026-01-02T03:04:05Z");
    assert_eq!(about["path"], "/pages/about");
    assert_eq!(about["kind"], "page");
    assert!(
        items
            .iter()
            .all(|i| i["slug"] != "hidden" && i["slug"] != "just-a-draft")
    );
    let (_, s) = get(&anon, "/api/v1/public/sitemap?locale=en").await;
    assert_eq!(s["items"].as_array().unwrap().len(), 1);
    assert_eq!(s["items"][0]["path"], "/en/blog/english-one");
    let (_, s) = get(&anon, "/api/v1/public/sitemap?kind=page").await;
    assert_eq!(s["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn publishing_enqueues_outbox_events_without_content() {
    let env = Env::new().await;
    let d = create(&env, "article", "ar", "event-test").await;
    assert_eq!(
        env.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind LIKE 'cms.%'")
            .await,
        0
    );
    let live = publish(&env, &d).await;
    let payload: Value = kit_db::sqlx::query_scalar(
        "SELECT payload FROM kit_jobs.jobs WHERE kind = 'cms.published'",
    )
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert_eq!(payload["entry_id"], id(&live));
    assert_eq!(payload["kind"], "article");
    assert_eq!(payload["locale"], "ar");
    assert_eq!(payload["slug"], "event-test");
    assert_eq!(payload["noindex"], false);
    assert_eq!(payload["version"], live["version"]);
    assert_eq!(payload.as_object().unwrap().len(), 6);
    // An edit of the live entry queues another purge hint (new version, new dedupe key).
    put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&live)),
        json!({"version": live["version"], "content": content("event-test", "Edited")}),
    )
    .await;
    assert_eq!(
        env.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'cms.published'")
            .await,
        2
    );
    // A rolled-back request leaves nothing behind.
    let before = env.count("SELECT count(*) FROM kit_jobs.jobs").await;
    let (st, _) = put(
        &env.publisher(),
        &format!("/api/v1/admin/cms/entries/{}", id(&live)),
        json!({"version": 1, "content": content("event-test", "Stale")}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(
        env.count("SELECT count(*) FROM kit_jobs.jobs").await,
        before
    );
}

#[tokio::test]
async fn admin_list_filters_search_and_paging() {
    let env = Env::new().await;
    for i in 0..5 {
        create(&env, "article", "fa", &format!("post-{i}")).await;
    }
    create(&env, "page", "en", "about").await;
    let v = env.viewer();
    assert_eq!(get(&v, "/api/v1/admin/cms/entries").await.1["count"], 6);
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries?kind=page").await.1["count"],
        1
    );
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries?status=published")
            .await
            .1["count"],
        0
    );
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries?search=post-3").await.1["count"],
        1
    );
    // LIKE wildcards in the search text are literal.
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries?search=%25").await.1["count"],
        0
    );
    let (_, p) = get(
        &v,
        "/api/v1/admin/cms/entries?page_size=2&page=3&ordering=created_at",
    )
    .await;
    assert_eq!(p["results"].as_array().unwrap().len(), 2);
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries?page_size=2&page=9")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries?ordering=body").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(&v, &format!("/api/v1/admin/cms/entries/{}", uid(1)))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&v, "/api/v1/admin/cms/entries/not-a-uuid").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn cover_image_round_trips_through_save_restore_and_public_views() {
    let env = Env::new().await;
    let anon = env.anon();
    let uri = "/api/v1/admin/cms/entries";
    let with_cover = |slug: &str, title: &str, cover: Value| {
        let mut c = content(slug, title);
        c["cover_image_url"] = cover;
        c["og_image_url"] = json!("https://cdn.example.com/og.png");
        c
    };

    // Create: stored and returned next to og_image_url.
    let (st, d) = post(
        &env.editor(),
        uri,
        json!({"kind": "article", "locale": "fa", "content":
            with_cover("cov", "First", json!("https://cdn.example.com/cover.webp"))}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{d}");
    assert_eq!(
        d["content"]["cover_image_url"],
        "https://cdn.example.com/cover.webp"
    );
    assert_eq!(
        d["content"]["og_image_url"],
        "https://cdn.example.com/og.png"
    );
    let eid = id(&d).to_owned();

    // Same URL validation as og_image_url.
    let (st, v) = put(
        &env.editor(),
        &format!("{uri}/{eid}"),
        json!({"version": 1, "content": with_cover("cov", "First", json!("http://insecure.example/c.png"))}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["cover_image_url"][0], m("field_invalid"));

    // Alt text is capped at 200 characters.
    let mut long_alt = with_cover("cov", "Second", json!("/media/cover2.webp"));
    long_alt["cover_image_alt"] = json!("x".repeat(201));
    let (st, v) = put(
        &env.editor(),
        &format!("{uri}/{eid}"),
        json!({"version": 1, "content": long_alt}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["cover_image_alt"][0], m("field_too_long"));

    // Update changes it (a site-relative path is fine), with alt text.
    let mut second = with_cover("cov", "Second", json!("/media/cover2.webp"));
    second["cover_image_alt"] = json!("تصویر جلد");
    let (st, d2) = put(
        &env.editor(),
        &format!("{uri}/{eid}"),
        json!({"version": 1, "content": second}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d2}");
    assert_eq!(d2["content"]["cover_image_url"], "/media/cover2.webp");
    assert_eq!(d2["content"]["cover_image_alt"], "تصویر جلد");

    // Public views (detail, list) expose it, together with og_image_url.
    let live = publish(&env, &d2).await;
    let (_, a) = get(&anon, "/api/v1/public/articles/cov").await;
    assert_eq!(a["meta"]["cover_image_url"], "/media/cover2.webp");
    assert_eq!(a["meta"]["cover_image_alt"], "تصویر جلد");
    assert_eq!(a["meta"]["og_image_url"], "https://cdn.example.com/og.png");
    let (_, l) = get(&anon, "/api/v1/public/articles").await;
    assert_eq!(l["results"][0]["cover_image_url"], "/media/cover2.webp");
    assert_eq!(l["results"][0]["cover_image_alt"], "تصویر جلد");
    assert_eq!(
        l["results"][0]["og_image_url"],
        "https://cdn.example.com/og.png"
    );

    // Revision 1 holds the first cover; restoring brings it back.
    let (_, r1) = get(&env.viewer(), &format!("{uri}/{eid}/revisions/1")).await;
    assert_eq!(
        r1["content"]["cover_image_url"],
        "https://cdn.example.com/cover.webp"
    );
    let (st, restored) = post(
        &env.publisher(),
        &format!("{uri}/{eid}/revisions/1/restore"),
        json!({"version": live["version"]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{restored}");
    assert_eq!(
        restored["content"]["cover_image_url"],
        "https://cdn.example.com/cover.webp"
    );
    let (_, a) = get(&anon, "/api/v1/public/articles/cov").await;
    assert_eq!(
        a["meta"]["cover_image_url"],
        "https://cdn.example.com/cover.webp"
    );

    // Clearing it (null) works, and an old snapshot without the key still restores.
    env.exec("UPDATE cms.revisions SET snapshot = snapshot - 'cover_image_url' WHERE number = 1")
        .await;
    let (st, old) = get(&env.viewer(), &format!("{uri}/{eid}/revisions/1")).await;
    assert_eq!(st, StatusCode::OK, "{old}");
    assert!(old["content"]["cover_image_url"].is_null());
    let (st, restored) = post(
        &env.publisher(),
        &format!("{uri}/{eid}/revisions/1/restore"),
        json!({"version": restored["version"]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{restored}");
    assert!(restored["content"]["cover_image_url"].is_null());
    let (_, a) = get(&anon, "/api/v1/public/articles/cov").await;
    assert!(a["meta"]["cover_image_url"].is_null());
}

#[tokio::test]
async fn single_redirect_get() {
    let env = Env::new().await;
    let (st, r) = post(
        &env.publisher(),
        "/api/v1/admin/cms/redirects",
        json!({"from_path": "/old/page", "to_path": "/new/page"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let uri = format!("/api/v1/admin/cms/redirects/{}", id(&r));
    let (st, got) = get(&env.viewer(), &uri).await;
    assert_eq!(st, StatusCode::OK, "{got}");
    assert_eq!(got, r);
    // Unknown and malformed ids are 404.
    let unknown = format!("/api/v1/admin/cms/redirects/{}", uid(404));
    assert_eq!(get(&env.viewer(), &unknown).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/cms/redirects/not-an-id")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // Needs cms.view; anonymous is 401.
    assert_eq!(
        get(&env.as_user(9, &["cms.other"]), &uri).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(get(&env.anon(), &uri).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn faq_item_errors_are_keyed_per_row() {
    let env = Env::new().await;
    let ed = env.publisher();
    let faq = |items: Value| {
        json!({"kind": "faq_group", "locale": "fa",
               "content": {"slug": "rows", "title": "Rows", "faq_items": items}})
    };
    let (st, v) = post(
        &ed,
        "/api/v1/admin/cms/entries",
        faq(json!([
            {"question": "ok", "answer": "ok"},
            {"question": "  ", "answer": "a"},
            {"question": "q", "answer": ""},
            {"question": "q".repeat(1000), "answer": "a"},
        ])),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let f = fields(&v);
    assert_eq!(f["faq_items.1.question"][0], m("field_required"));
    assert_eq!(f["faq_items.2.answer"][0], m("field_required"));
    assert_eq!(f["faq_items.3.question"][0], m("field_too_long"));
    assert!(f.get("faq_items.0.question").is_none());
    assert!(f.get("faq_items").is_none());

    // List-level problems keep the top-level key.
    let many: Vec<Value> = (0..101)
        .map(|_| json!({"question": "q", "answer": "a"}))
        .collect();
    let (st, v) = post(&ed, "/api/v1/admin/cms/entries", faq(json!(many))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(fields(&v)["faq_items"][0], m("field_too_long"));
}

#[tokio::test]
async fn lists_render_summaries_without_bodies() {
    let env = Env::new().await;
    let d = create(&env, "article", "fa", "long-post").await;
    publish(&env, &d).await;
    let (_, admin) = get(&env.viewer(), "/api/v1/admin/cms/entries").await;
    let row = &admin["results"][0];
    assert_eq!(row["slug"], "long-post");
    assert_eq!(row["status"], "published");
    assert!(row.get("body").is_none());
    let (st, public) = get(&env.anon(), "/api/v1/public/articles").await;
    assert_eq!(st, StatusCode::OK, "{public}");
    let row = &public["results"][0];
    assert_eq!(row["slug"], "long-post");
    assert!(row["title"].as_str().is_some_and(|t| !t.is_empty()));
    assert!(row.get("body").is_none());
}

/// One trail row, newest first: actor, action, object, before, after.
async fn trail(env: &Env) -> Vec<(kit_db::Uuid, String, kit_db::Uuid, Value, Value)> {
    kit_db::sqlx::query_as(
        "SELECT actor_id, action, object_id, meta->'before', meta->'after'
           FROM cms.admin_audit ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(env.t.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn a_live_banner_needs_publish_and_every_write_is_audited() {
    let env = Env::new().await;
    let (ed, publ) = (env.editor(), env.publisher());
    let body = |active: bool, alt: &str| {
        json!({"placement": "home_main", "locale": "fa", "image_url": "/b.webp", "alt": alt,
               "active": active, "version": 1})
    };
    const LIST: &str = "/api/v1/admin/cms/banners";
    // `active` defaults to true, so leaving it out is not a way around.
    let mut silent = body(true, "x");
    silent.as_object_mut().unwrap().remove("active");
    for b in [body(true, "x"), silent] {
        assert_eq!(post(&ed, LIST, b).await.0, StatusCode::FORBIDDEN);
    }
    // A draft banner is the editor's own.
    let (st, b) = post(&ed, LIST, body(false, "one")).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let uri = format!("{LIST}/{}", id(&b));
    assert_eq!(
        put(&ed, &uri, body(true, "one")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(put(&publ, &uri, body(true, "one")).await.0, StatusCode::OK);
    // Live now: the editor can neither change, switch off nor delete it.
    let mut off = body(false, "two");
    off["version"] = json!(2);
    assert_eq!(put(&ed, &uri, off.clone()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&ed, "DELETE", &uri, None, &[]).await.0,
        StatusCode::FORBIDDEN
    );
    // A stale version changes nothing and leaves no row.
    assert_eq!(
        put(&publ, &uri, body(false, "two")).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(put(&publ, &uri, off).await.0, StatusCode::OK);
    assert_eq!(
        call(&ed, "DELETE", &uri, None, &[]).await.0,
        StatusCode::NO_CONTENT
    );

    let rows = trail(&env).await;
    let bid = kit_db::Uuid::parse_str(id(&b)).unwrap();
    assert!(rows.iter().all(|r| r.2 == bid));
    let seen: Vec<_> = rows.iter().rev().map(|r| (r.0, r.1.as_str())).collect();
    assert_eq!(
        seen,
        [
            (uid(ED), "banner.create"),
            (uid(PUB), "banner.update"),
            (uid(PUB), "banner.update"),
            (uid(ED), "banner.delete"),
        ]
    );
    assert!(rows[3].3.is_null() && rows[0].4.is_null());
    assert_eq!(rows[3].4["alt"], "one");
    assert_eq!(
        (&rows[1].3["alt"], &rows[1].4["alt"]),
        (&json!("one"), &json!("two"))
    );
    assert_eq!(
        (&rows[1].3["active"], &rows[1].4["active"]),
        (&json!(true), &json!(false))
    );

    // Visible through the module's audit source; the summary names fields, not values.
    use ports::audit::{AuditFilter, AuditSource};
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    let entries = mod_cms::AuditService
        .entries(&mut conn, &AuditFilter::default(), None, 10)
        .await
        .unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[1].action, "cms.banner.update");
    assert_eq!(entries[1].summary, "changed=active,alt");
}

#[tokio::test]
async fn redirects_need_publish_and_every_write_is_audited() {
    let env = Env::new().await;
    let (ed, publ) = (env.editor(), env.publisher());
    const LIST: &str = "/api/v1/admin/cms/redirects";
    let body = json!({"from_path": "/a", "to_path": "/b", "version": 1});
    assert_eq!(post(&ed, LIST, body.clone()).await.0, StatusCode::FORBIDDEN);
    let (st, r) = post(&publ, LIST, body.clone()).await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let uri = format!("{LIST}/{}", id(&r));
    let next = json!({"from_path": "/a", "to_path": "/c", "version": 1});
    assert_eq!(put(&ed, &uri, next.clone()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&ed, "DELETE", &uri, None, &[]).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(trail(&env).await.len(), 1, "a refusal leaves no row");
    assert_eq!(put(&publ, &uri, next).await.0, StatusCode::OK);
    assert_eq!(
        call(&publ, "DELETE", &uri, None, &[]).await.0,
        StatusCode::NO_CONTENT
    );
    let rows = trail(&env).await;
    let actions: Vec<_> = rows.iter().rev().map(|r| r.1.as_str()).collect();
    assert_eq!(
        actions,
        ["redirect.create", "redirect.update", "redirect.delete"]
    );
    assert_eq!(
        (&rows[1].3["to_path"], &rows[1].4["to_path"]),
        (&json!("/b"), &json!("/c"))
    );
    assert!(rows.iter().all(|r| r.0 == uid(PUB)));
}
