#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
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
use kit_db::{Uuid, testing::TestDb};
use mod_media::{MediaConfig, ObjectHead, ObjectStore, StoreError, Visibility};
use ports::{
    PgConnection, PortError,
    media::{MediaAccessPort, MediaLookupPort},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "support/purpose.rs"]
mod purpose;
use purpose::Purpose;

type Media = mod_media::Media<Purpose>;

const ALICE: u128 = 1;
const BOB: u128 = 2;
const EDITOR: u128 = 3;
const SUPPORT: u128 = 4;
const LIBRARIAN: u128 = 5;
const PARTICIPANT: u128 = 6;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// In-memory storage: what was "uploaded" and what was deleted. No network.
#[derive(Default)]
struct FakeStore {
    objects: Mutex<HashMap<(String, String), ObjectHead>>,
    deleted: Mutex<Vec<String>>,
    fail: Mutex<bool>,
}

impl FakeStore {
    fn put(&self, visibility: Visibility, key: &str, size: u64, content_type: &str) {
        self.objects.lock().unwrap().insert(
            (visibility.as_str().to_owned(), key.to_owned()),
            ObjectHead {
                size,
                content_type: Some(content_type.to_owned()),
            },
        );
    }
}

#[async_trait]
impl ObjectStore for FakeStore {
    async fn head(
        &self,
        visibility: Visibility,
        key: &str,
    ) -> Result<Option<ObjectHead>, StoreError> {
        if *self.fail.lock().unwrap() {
            return Err(StoreError("storage down".into()));
        }
        Ok(self
            .objects
            .lock()
            .unwrap()
            .get(&(visibility.as_str().to_owned(), key.to_owned()))
            .cloned())
    }

    async fn delete(&self, visibility: Visibility, key: &str) -> Result<(), StoreError> {
        self.objects
            .lock()
            .unwrap()
            .remove(&(visibility.as_str().to_owned(), key.to_owned()));
        self.deleted.lock().unwrap().push(key.to_owned());
        Ok(())
    }
}

/// Lets `PARTICIPANT` read every private ticket attachment (a ticket module would check the ticket).
struct Participants;

#[async_trait]
impl MediaAccessPort for Participants {
    async fn can_view(
        &self,
        _conn: &mut PgConnection,
        viewer: Uuid,
        _media_id: Uuid,
        _owner: Uuid,
    ) -> Result<bool, PortError> {
        Ok(viewer == uid(PARTICIPANT))
    }
}

fn config() -> MediaConfig {
    let vars: HashMap<&str, &str> = HashMap::from([
        ("MEDIA_S3_ENDPOINT", "https://s3.example.test"),
        ("MEDIA_S3_BUCKET_PUBLIC", "media-public"),
        ("MEDIA_S3_BUCKET_PRIVATE", "media-private"),
        ("MEDIA_S3_ACCESS_KEY_ID", "GKtestkey"),
        ("MEDIA_S3_SECRET_KEY", "test-secret"),
        ("MEDIA_PUBLIC_BASE_URL", "https://cdn.example.test"),
    ]);
    MediaConfig::from_lookup(&|k| vars.get(k).map(|v| (*v).to_owned()), true)
        .unwrap()
        .unwrap()
}

struct Env {
    t: TestDb,
    state: Media,
    store: Arc<FakeStore>,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_media::MESSAGES);
        let t = TestDb::new(&[&mod_media::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let store = Arc::new(FakeStore::default());
        let state = Media::new(t.db().clone())
            .with_storage(config(), store.clone())
            .with_access(Purpose::TicketAttachment, Arc::new(Participants));
        Env { t, state, store }
    }

    async fn disabled() -> Env {
        kit_http::i18n::register(mod_media::MESSAGES);
        let t = TestDb::new(&[&mod_media::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let state = Media::new(t.db().clone());
        Env {
            t,
            state,
            store: Arc::default(),
        }
    }

    fn router(&self, principal: Option<Principal>) -> Router {
        Api::<Media>::new()
            .module(mod_media::routes::<_, Purpose>())
            .router()
            .layer(middleware::from_fn(move |mut req: Request, next: Next| {
                let p = principal.clone();
                async move {
                    if let Some(p) = p {
                        req.extensions_mut().insert(p);
                    }
                    Ok::<Response, std::convert::Infallible>(next.run(req).await)
                }
            }))
            .layer(middleware::from_fn(kit_http::i18n::localize))
            .with_state(self.state.clone())
    }

    fn as_user(&self, user: u128, perms: &[&str]) -> Router {
        self.router(Some(Principal {
            user_id: Some(uid(user).to_string()),
            permissions: perms
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            ..Default::default()
        }))
    }

    fn alice(&self) -> Router {
        self.as_user(ALICE, &[])
    }
    fn bob(&self) -> Router {
        self.as_user(BOB, &[])
    }
    fn editor(&self) -> Router {
        self.as_user(EDITOR, &["cms.edit", "catalog.edit", "training.manage"])
    }
    fn support(&self) -> Router {
        self.as_user(SUPPORT, &["tickets.view", "training.view"])
    }
    fn librarian(&self) -> Router {
        self.as_user(LIBRARIAN, &["media.manage"])
    }
    fn participant(&self) -> Router {
        self.as_user(PARTICIPANT, &[])
    }
    fn anon(&self) -> Router {
        self.router(None)
    }

    async fn count(&self, sql: &'static str) -> i64 {
        kit_db::sqlx::query_scalar(sql)
            .fetch_one(self.t.db().pool())
            .await
            .unwrap()
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    let req = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            b.body(Body::from(v.to_string()))
        }
        None => b.body(Body::empty()),
    }
    .expect("req");
    let resp = app.clone().oneshot(req).await.expect("resp");
    let st = resp.status();
    let hdrs = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (st, v, hdrs)
}

async fn get(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (s, v, _) = call(app, "GET", uri, None).await;
    (s, v)
}

async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, v, _) = call(app, "POST", uri, Some(body)).await;
    (s, v)
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

/// The code of the first message of `field` (messages come localized, fa by default).
fn field_code(v: &Value, field: &str) -> String {
    let text = v["error"]["fields"][field][0].as_str().unwrap_or("");
    mod_media::MESSAGES
        .iter()
        .find(|m| m.fa == text)
        .map_or_else(|| text.to_owned(), |m| m.code.to_owned())
}

fn req(purpose: &str, filename: &str, content_type: &str, size: i64) -> Value {
    json!({"purpose": purpose, "filename": filename, "content_type": content_type, "size": size})
}

fn png(size: i64) -> Value {
    req("avatar", "me.png", "image/png", size)
}

/// Requests a slot, "uploads" the object into the fake storage, completes. Returns the media id.
async fn upload_ready(
    e: &Env,
    app: &Router,
    purpose: &str,
    content_type: &str,
    size: i64,
) -> String {
    let (st, v) = post(
        app,
        "/api/v1/media/uploads",
        req(purpose, "f.bin", content_type, size),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_owned();
    let (vis, key) = key_of(e, &id).await;
    e.store.put(vis, &key, size.unsigned_abs(), content_type);
    let (st, v) = post(app, &format!("/api/v1/media/{id}/complete"), json!({})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "ready");
    id
}

async fn key_of(e: &Env, id: &str) -> (Visibility, String) {
    let (vis, key): (String, String) =
        kit_db::sqlx::query_as("SELECT visibility, object_key FROM media.media WHERE id = $1")
            .bind(Uuid::parse_str(id).unwrap())
            .fetch_one(e.t.db().pool())
            .await
            .unwrap();
    let vis = if vis == "public" {
        Visibility::Public
    } else {
        Visibility::Private
    };
    (vis, key)
}

// ------------------------------------------------------------------ disabled mode

#[tokio::test]
async fn without_storage_uploads_and_reads_answer_503() {
    let e = Env::disabled().await;
    assert!(!e.state.enabled());
    let (st, v) = post(&e.alice(), "/api/v1/media/uploads", png(100)).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code(&v), "media_unavailable");
    let id = Uuid::from_u128(77);
    let (st, v) = get(&e.alice(), &format!("/api/v1/media/{id}")).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "media_unavailable")
    );
    let (st, v) = post(
        &e.alice(),
        &format!("/api/v1/media/{id}/complete"),
        json!({}),
    )
    .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::SERVICE_UNAVAILABLE, "media_unavailable")
    );
    // The library still lists, deleting needs storage.
    let (st, v) = get(&e.librarian(), "/api/v1/admin/media").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["count"], 0);
    let (st, _, _) = call(
        &e.librarian(),
        "DELETE",
        &format!("/api/v1/admin/media/{id}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    // The cleanup job is a no-op.
    assert_eq!(e.state.cleanup_pending().await.unwrap(), 0);
    assert!(e.state.purge(id).await.is_err());
    assert_eq!(e.count("SELECT count(*) FROM media.media").await, 0);
}

#[tokio::test]
async fn everything_needs_a_signed_in_user() {
    let e = Env::new().await;
    let (st, _) = post(&e.anon(), "/api/v1/media/uploads", png(100)).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = get(&e.anon(), &format!("/api/v1/media/{}", uid(9))).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = get(&e.anon(), "/api/v1/admin/media").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, v) = get(&e.alice(), "/api/v1/admin/media").await;
    assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
}

// ------------------------------------------------------------------ upload requests

#[tokio::test]
async fn upload_returns_a_presigned_put_with_a_generated_key() {
    let e = Env::new().await;
    let (st, v, hdrs) = call(
        &e.editor(),
        "POST",
        "/api/v1/media/uploads",
        Some(req("cms_image", "../../etc/Ba nner.PNG", "image/png", 1234)),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap();
    assert_eq!(hdrs["location"], format!("/api/v1/media/{id}").as_str());
    assert_eq!(v["status"], "pending");
    assert_eq!(v["method"], "PUT");
    assert_eq!(v["headers"], json!({"Content-Type": "image/png"}));
    let url = v["url"].as_str().unwrap();
    let (vis, key) = key_of(&e, id).await;
    assert_eq!(vis, Visibility::Public);
    // `<purpose>/<yyyy>/<mm>/<uuid>.<ext>`, nothing of the file name.
    let parts: Vec<&str> = key.split('/').collect();
    assert_eq!(parts.len(), 4, "{key}");
    assert_eq!(parts[0], "cms_image");
    assert_eq!(parts[1].len(), 4);
    assert_eq!(parts[2].len(), 2);
    assert_eq!(parts[3], format!("{id}.png"));
    assert!(!key.to_lowercase().contains("banner") && !url.contains("etc"));
    assert!(
        url.starts_with(&format!("https://s3.example.test/media-public/{key}?")),
        "{url}"
    );
    assert!(url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    assert!(url.contains("X-Amz-Expires=600"));
    assert!(url.contains("X-Amz-SignedHeaders=content-length%3Bcontent-type%3Bhost"));
    assert!(url.contains("X-Amz-Signature="));
    assert!(!url.contains("test-secret"));
    // Row: pending, owner, display name sanitized, ten-minute expiry.
    let (owner, filename, status, ttl): (Uuid, String, String, f64) = kit_db::sqlx::query_as(
        "SELECT owner_id, filename, status,
                extract(epoch FROM upload_expires_at - created_at)::float8 FROM media.media",
    )
    .fetch_one(e.t.db().pool())
    .await
    .unwrap();
    assert_eq!(owner, uid(EDITOR));
    assert_eq!(filename, ".._.._etc_Ba nner.PNG");
    assert_eq!(status, "pending");
    assert!((ttl - 600.0).abs() < 5.0);
    // The expiry in the answer is about ten minutes from now.
    let expires: chrono::DateTime<chrono::Utc> = v["expires_at"].as_str().unwrap().parse().unwrap();
    let left = (expires - chrono::Utc::now()).num_seconds();
    assert!((590..=600).contains(&left), "{left}");
}

#[tokio::test]
async fn private_purposes_use_the_private_bucket() {
    let e = Env::new().await;
    let (st, v) = post(
        &e.alice(),
        "/api/v1/media/uploads",
        req("ticket_attachment", "scan.pdf", "application/pdf", 5000),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let url = v["url"].as_str().unwrap();
    assert!(
        url.starts_with("https://s3.example.test/media-private/ticket_attachment/"),
        "{url}"
    );
    let (vis, key) = key_of(&e, v["id"].as_str().unwrap()).await;
    assert_eq!(vis, Visibility::Private);
    assert!(key.ends_with(".pdf"));
}

const REVIEWER: u128 = 7;

#[tokio::test]
async fn kyc_documents_are_private_typed_limited_and_read_by_owner_and_reviewers_only() {
    let e = Env::new().await;
    let doc = |ct: &str, size: i64| req("kyc_document", "id-card", ct, size);
    // Any signed-in customer uploads; jpeg, png, webp and pdf only; at most 10 MiB.
    for ct in ["image/jpeg", "image/png", "image/webp", "application/pdf"] {
        let (st, v) = post(&e.alice(), "/api/v1/media/uploads", doc(ct, 5000)).await;
        assert_eq!(st, StatusCode::CREATED, "{ct}: {v}");
        assert!(
            v["url"]
                .as_str()
                .unwrap()
                .starts_with("https://s3.example.test/media-private/kyc_document/"),
            "{v}"
        );
    }
    for ct in ["image/gif", "text/plain", "image/svg+xml", "video/mp4", ""] {
        let (st, v) = post(&e.alice(), "/api/v1/media/uploads", doc(ct, 5000)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{ct}");
        assert_eq!(field_code(&v, "content_type"), "media_type_not_allowed");
    }
    let (st, v) = post(
        &e.alice(),
        "/api/v1/media/uploads",
        doc("application/pdf", 10 * 1024 * 1024 + 1),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_code(&v, "size"), "media_too_large");
    let (st, _) = post(
        &e.alice(),
        "/api/v1/media/uploads",
        doc("application/pdf", 10 * 1024 * 1024),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Read: the owner, and staff holding kyc.review; nobody else (not another customer, not
    // staff with only the ticket or KYC view permission, not the media librarian, not anyone
    // whom the ticket access port would allow).
    let id = upload_ready(&e, &e.alice(), "kyc_document", "image/png", 700).await;
    let uri = format!("/api/v1/media/{id}");
    let (vis, _) = key_of(&e, &id).await;
    assert_eq!(vis, Visibility::Private);
    let reviewer = e.as_user(REVIEWER, &["kyc.review"]);
    let (st, v) = get(&e.alice(), &uri).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        v["url"].as_str().unwrap().contains("X-Amz-Signature"),
        "{v}"
    );
    assert!(!v["url"].as_str().unwrap().contains("cdn.example.test"));
    let (st, v) = get(&reviewer, &uri).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["url"].as_str().unwrap().contains("X-Amz-Signature"));
    for (who, app) in [
        ("another customer", e.bob()),
        ("a ticket participant", e.participant()),
        ("support with tickets.view", e.support()),
        ("the media librarian", e.librarian()),
        (
            "staff with kyc.view only",
            e.as_user(REVIEWER, &["kyc.view"]),
        ),
        ("staff with no permission", e.as_user(REVIEWER, &[])),
        ("anonymous", e.anon()),
    ] {
        let (st, v) = get(&app, &uri).await;
        assert!(
            matches!(st, StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED),
            "{who}: {st} {v}"
        );
        assert!(v["url"].is_null(), "{who}");
    }
    // An unfinished upload is not shown to reviewers (the permission never exposes pending rows).
    let (_, v) = post(&e.alice(), "/api/v1/media/uploads", doc("image/png", 10)).await;
    let pending = v["id"].as_str().unwrap().to_owned();
    let (st, _) = get(&reviewer, &format!("/api/v1/media/{pending}")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn upload_validation_errors_name_the_field() {
    let e = Env::new().await;
    let a = e.alice();
    // Script-capable and unlisted types.
    for ct in [
        "image/svg+xml",
        "text/html",
        "application/octet-stream",
        "image/avif",
        "",
    ] {
        let (st, v) = post(&a, "/api/v1/media/uploads", req("avatar", "a", ct, 10)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{ct}");
        assert_eq!(code(&v), "validation_failed");
        assert_eq!(
            field_code(&v, "content_type"),
            "media_type_not_allowed",
            "{ct}"
        );
    }
    // Size.
    let (st, v) = post(&a, "/api/v1/media/uploads", png(2 * 1024 * 1024 + 1)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_code(&v, "size"), "media_too_large");
    for bad in [0, -5] {
        let (st, v) = post(&a, "/api/v1/media/uploads", png(bad)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(field_code(&v, "size"), "field_invalid");
    }
    // The limit itself is fine.
    let (st, _) = post(&a, "/api/v1/media/uploads", png(2 * 1024 * 1024)).await;
    assert_eq!(st, StatusCode::CREATED);
    // File name.
    let (_, v) = post(
        &a,
        "/api/v1/media/uploads",
        req("avatar", "   ", "image/png", 10),
    )
    .await;
    assert_eq!(field_code(&v, "filename"), "field_required");
    let long = "a".repeat(256);
    let (_, v) = post(
        &a,
        "/api/v1/media/uploads",
        req("avatar", &long, "image/png", 10),
    )
    .await;
    assert_eq!(field_code(&v, "filename"), "field_too_long");
    // All problems are reported together.
    let (_, v) = post(&a, "/api/v1/media/uploads", req("avatar", "", "x/y", 0)).await;
    assert_eq!(v["error"]["fields"].as_object().unwrap().len(), 3);
    // Unknown purpose or a broken body.
    let (st, v) = post(
        &a,
        "/api/v1/media/uploads",
        req("nope", "a", "image/png", 10),
    )
    .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    let (st, _) = post(&a, "/api/v1/media/uploads", json!({"purpose": "avatar"})).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    // Per-purpose rules: PDF only for tickets, video size, MIME parameters and case.
    let (_, v) = post(
        &a,
        "/api/v1/media/uploads",
        req("avatar", "a", "application/pdf", 10),
    )
    .await;
    assert_eq!(field_code(&v, "content_type"), "media_type_not_allowed");
    let (st, v) = post(
        &e.editor(),
        "/api/v1/media/uploads",
        req(
            "training_video",
            "l.mp4",
            "Video/MP4; codecs=avc1",
            2048 * 1024 * 1024,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["headers"]["Content-Type"], "video/mp4");
    let (_, v) = post(
        &e.editor(),
        "/api/v1/media/uploads",
        req(
            "training_video",
            "l.mp4",
            "video/mp4",
            2048 * 1024 * 1024 + 1,
        ),
    )
    .await;
    assert_eq!(field_code(&v, "size"), "media_too_large");
    // Nothing was stored for the refused requests.
    assert_eq!(e.count("SELECT count(*) FROM media.media").await, 2);
}

#[tokio::test]
async fn catalog_videos_are_public_typed_limited_and_need_catalog_edit() {
    let e = Env::new().await;
    let video = |ct: &str, size: i64| req("catalog_video", "clip", ct, size);
    // mp4 and webm only, at most 100 MiB, public bucket, `catalog.edit` to upload
    for ct in ["video/mp4", "video/webm", "Video/MP4; codecs=avc1"] {
        let (st, v) = post(
            &e.as_user(13, &["catalog.edit"]),
            "/api/v1/media/uploads",
            video(ct, 5000),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{ct}: {v}");
        assert!(
            v["url"]
                .as_str()
                .unwrap()
                .starts_with("https://s3.example.test/media-public/catalog_video/"),
            "{v}"
        );
    }
    for ct in [
        "video/quicktime",
        "video/x-matroska",
        "video/ogg",
        "image/png",
        "text/html",
        "application/octet-stream",
        "image/svg+xml",
        "",
    ] {
        let (st, v) = post(
            &e.as_user(13, &["catalog.edit"]),
            "/api/v1/media/uploads",
            video(ct, 5000),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{ct}");
        assert_eq!(field_code(&v, "content_type"), "media_type_not_allowed");
    }
    let editor = e.as_user(13, &["catalog.edit"]);
    let (st, _) = post(
        &editor,
        "/api/v1/media/uploads",
        video("video/mp4", 100 * 1024 * 1024),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, v) = post(
        &editor,
        "/api/v1/media/uploads",
        video("video/mp4", 100 * 1024 * 1024 + 1),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_code(&v, "size"), "media_too_large");
    let (st, v) = post(&editor, "/api/v1/media/uploads", video("video/mp4", 0)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // other permissions, and a plain signed-in user, are refused
    for who in [
        e.alice(),
        e.as_user(11, &["cms.edit"]),
        e.as_user(14, &["training.manage"]),
        e.as_user(15, &["settings.manage"]),
    ] {
        let (st, v) = post(&who, "/api/v1/media/uploads", video("video/mp4", 100)).await;
        assert_eq!((st, code(&v)), (StatusCode::FORBIDDEN, "permission_denied"));
    }

    // a finished upload has a permanent public URL and is never decoded for image variants
    let id = upload_ready(&e, &editor, "catalog_video", "video/mp4", 4000).await;
    let (st, v) = get(&editor, &format!("/api/v1/media/{id}")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        v["url"]
            .as_str()
            .unwrap()
            .starts_with("https://cdn.example.test/catalog_video/")
    );
    assert_eq!(e.count("SELECT count(*) FROM media.variants").await, 0);
}

#[tokio::test]
async fn the_lookup_port_tells_a_product_video_from_other_files() {
    let e = Env::new().await;
    let editor = e.as_user(13, &["catalog.edit"]);
    let video = upload_ready(&e, &editor, "catalog_video", "video/webm", 900).await;
    let image = upload_ready(&e, &editor, "catalog_image", "image/png", 900).await;
    let private = upload_ready(&e, &e.editor(), "training_video", "video/mp4", 900).await;
    let (_, v) = post(
        &editor,
        "/api/v1/media/uploads",
        req("catalog_video", "p.mp4", "video/mp4", 300),
    )
    .await;
    let pending = v["id"].as_str().unwrap().to_owned();

    let id = |s: &str| Uuid::parse_str(s).unwrap();
    let lookup = mod_media::MediaLookup::<Purpose>::new().with_config(config());
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    for (name, want) in [
        (&video, true),
        (&image, false),
        (&private, false),
        (&pending, false),
    ] {
        let got = lookup
            .ready_of_purpose(&mut conn, "catalog_video", id(name))
            .await
            .unwrap();
        assert_eq!(got, want, "{name}");
    }
    let found = lookup
        .public_media(&mut conn, &[id(&video), id(&private), id(&pending)])
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[&id(&video)].content_type.as_deref(),
        Some("video/webm")
    );
}

#[tokio::test]
async fn purposes_enforce_their_upload_permissions() {
    let e = Env::new().await;
    let img = |p: &str| req(p, "a.png", "image/png", 100);
    for (purpose, who, ok) in [
        ("cms_image", e.alice(), false),
        ("catalog_image", e.alice(), false),
        ("training_video", e.alice(), false),
        (
            "cms_image",
            e.as_user(10, &["catalog.edit", "training.manage"]),
            false,
        ),
        ("catalog_image", e.as_user(11, &["cms.edit"]), false),
        ("cms_image", e.as_user(12, &["cms.edit"]), true),
        ("catalog_image", e.as_user(13, &["catalog.edit"]), true),
        ("brand_image", e.alice(), false),
        (
            "brand_image",
            e.as_user(15, &["cms.edit", "catalog.edit"]),
            false,
        ),
        ("cms_image", e.as_user(16, &["settings.manage"]), false),
        ("catalog_image", e.as_user(16, &["settings.manage"]), false),
        ("brand_image", e.as_user(16, &["settings.manage"]), true),
        ("avatar", e.alice(), true),
        ("ticket_attachment", e.alice(), true),
    ] {
        let body = if purpose == "training_video" {
            req(purpose, "a.mp4", "video/mp4", 100)
        } else {
            img(purpose)
        };
        let (st, v) = post(&who, "/api/v1/media/uploads", body).await;
        if ok {
            assert_eq!(st, StatusCode::CREATED, "{purpose}: {v}");
        } else {
            assert_eq!(
                (st, code(&v)),
                (StatusCode::FORBIDDEN, "permission_denied"),
                "{purpose}"
            );
        }
    }
    let (st, _) = post(
        &e.as_user(14, &["training.manage"]),
        "/api/v1/media/uploads",
        req("training_video", "a.webm", "video/webm", 100),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
}

#[tokio::test]
async fn uploads_are_rate_limited_per_user_per_hour() {
    let e = Env::new().await;
    kit_db::sqlx::query(
        "INSERT INTO media.media (id, owner_id, purpose, visibility, object_key, content_type,
                                  filename, size, upload_expires_at)
         SELECT gen_random_uuid(), $1, 'avatar', 'public', 'avatar/x/' || g, 'image/png', 'a', 1,
                now() + interval '10 minutes'
           FROM generate_series(1, 60) g",
    )
    .bind(uid(ALICE))
    .execute(e.t.db().pool())
    .await
    .unwrap();
    let (st, v, hdrs) = call(&e.alice(), "POST", "/api/v1/media/uploads", Some(png(100))).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    let wait: u64 = hdrs["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=3600).contains(&wait));
    // Other users are not affected, and the window moves on.
    let (st, _) = post(&e.bob(), "/api/v1/media/uploads", png(100)).await;
    assert_eq!(st, StatusCode::CREATED);
    kit_db::sqlx::query("UPDATE media.media SET created_at = now() - interval '2 hours'")
        .execute(e.t.db().pool())
        .await
        .unwrap();
    let (st, _) = post(&e.alice(), "/api/v1/media/uploads", png(100)).await;
    assert_eq!(st, StatusCode::CREATED);
}

// ------------------------------------------------------------------ complete

#[tokio::test]
async fn complete_moves_pending_to_ready_after_checking_the_object() {
    let e = Env::new().await;
    let a = e.alice();
    let (_, v) = post(&a, "/api/v1/media/uploads", png(500)).await;
    let id = v["id"].as_str().unwrap().to_owned();
    let done = format!("/api/v1/media/{id}/complete");

    // Nothing uploaded yet.
    let (st, v) = post(&a, &done, json!({})).await;
    assert_eq!((st, code(&v)), (StatusCode::CONFLICT, "media_not_uploaded"));
    // Somebody else cannot confirm it.
    let (st, _) = post(&e.bob(), &done, json!({})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Storage trouble is a 502, the row stays pending.
    *e.store.fail.lock().unwrap() = true;
    let (st, v) = post(&a, &done, json!({})).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_GATEWAY, "media_storage_error")
    );
    *e.store.fail.lock().unwrap() = false;

    let (vis, key) = key_of(&e, &id).await;
    e.store.put(vis, &key, 500, "image/png");
    let (st, v) = post(&a, &done, json!({})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "ready");
    assert_eq!(v["size"], 500);
    assert_eq!(v["owner_id"], uid(ALICE).to_string());
    assert_eq!(v["url"], format!("https://cdn.example.test/{key}").as_str());
    assert!(v["ready_at"].is_string());
    // Idempotent.
    let (st, v2) = post(&a, &done, json!({})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v2["ready_at"], v["ready_at"]);
    assert_eq!(
        e.count("SELECT count(*) FROM media.media WHERE status = 'ready'")
            .await,
        1
    );
    // Unknown and malformed ids are 404.
    let (st, _) = post(
        &a,
        &format!("/api/v1/media/{}/complete", uid(99)),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = post(&a, "/api/v1/media/not-a-uuid/complete", json!({})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_mismatching_object_is_rejected_and_removed() {
    let e = Env::new().await;
    let a = e.alice();
    for (i, (stored_size, stored_type, expect)) in [
        (501_u64, "image/png", "media_size_mismatch"),
        (500, "image/jpeg", "media_type_mismatch"),
    ]
    .into_iter()
    .enumerate()
    {
        let (_, v) = post(&a, "/api/v1/media/uploads", png(500)).await;
        let id = v["id"].as_str().unwrap().to_owned();
        let (vis, key) = key_of(&e, &id).await;
        e.store.put(vis, &key, stored_size, stored_type);
        let (st, v) = post(&a, &format!("/api/v1/media/{id}/complete"), json!({})).await;
        assert_eq!((st, code(&v)), (StatusCode::UNPROCESSABLE_ENTITY, expect));
        let status: String =
            kit_db::sqlx::query_scalar("SELECT status FROM media.media WHERE id = $1")
                .bind(Uuid::parse_str(&id).unwrap())
                .fetch_one(e.t.db().pool())
                .await
                .unwrap();
        assert_eq!(status, "deleted");
        // A purge job removes the stored object.
        assert!(e.state.purge(Uuid::parse_str(&id).unwrap()).await.unwrap());
        assert_eq!(e.store.deleted.lock().unwrap().len(), i + 1);
        assert!(e.store.objects.lock().unwrap().is_empty());
        let (st, _) = post(&a, &format!("/api/v1/media/{id}/complete"), json!({})).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        e.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'media.purge'")
            .await,
        2
    );
}

// ------------------------------------------------------------------ read

#[tokio::test]
async fn public_files_have_a_permanent_url_once_ready() {
    let e = Env::new().await;
    let a = e.alice();
    let (_, v) = post(&a, "/api/v1/media/uploads", png(300)).await;
    let id = v["id"].as_str().unwrap().to_owned();
    let uri = format!("/api/v1/media/{id}");
    // Pending: the owner sees metadata without a URL, others see nothing.
    let (st, v) = get(&a, &uri).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (v["status"].as_str(), v["url"].is_null()),
        (Some("pending"), true)
    );
    assert_eq!(get(&e.bob(), &uri).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&e.librarian(), &uri).await.0, StatusCode::OK);

    let (vis, key) = key_of(&e, &id).await;
    e.store.put(vis, &key, 300, "image/png");
    post(&a, &format!("{uri}/complete"), json!({})).await;
    for who in [e.alice(), e.bob(), e.librarian()] {
        let (st, v) = get(&who, &uri).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["url"], format!("https://cdn.example.test/{key}").as_str());
        assert!(v["url_expires_at"].is_null());
        assert_eq!(v["visibility"], "public");
        assert_eq!(v["purpose"], "avatar");
        assert_eq!(v["filename"], "me.png");
    }
}

#[tokio::test]
async fn private_files_are_presigned_for_permitted_people_only() {
    let e = Env::new().await;
    let id = upload_ready(&e, &e.alice(), "ticket_attachment", "application/pdf", 900).await;
    let uri = format!("/api/v1/media/{id}");
    let (_, key) = key_of(&e, &id).await;

    // The uploader, staff with tickets.view and the port's participants.
    for who in [e.alice(), e.support(), e.participant()] {
        let (st, v) = get(&who, &uri).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let url = v["url"].as_str().unwrap();
        assert!(
            url.starts_with(&format!("https://s3.example.test/media-private/{key}?")),
            "{url}"
        );
        assert!(url.contains("X-Amz-Expires=300") && url.contains("X-Amz-Signature="));
        let expires: chrono::DateTime<chrono::Utc> =
            v["url_expires_at"].as_str().unwrap().parse().unwrap();
        let left = (expires - chrono::Utc::now()).num_seconds();
        assert!((290..=300).contains(&left), "{left}");
        assert_eq!(v["visibility"], "private");
    }
    // Everybody else does not even learn that it exists: other users, media.manage, other
    // purposes' permissions.
    for who in [e.bob(), e.librarian(), e.editor()] {
        assert_eq!(get(&who, &uri).await.0, StatusCode::NOT_FOUND);
    }
    // Completing a private upload gives no URL (use GET).
    let (_, v) = post(
        &e.alice(),
        "/api/v1/media/uploads",
        req("ticket_attachment", "b.txt", "text/plain", 10),
    )
    .await;
    let id2 = v["id"].as_str().unwrap().to_owned();
    let (vis, key2) = key_of(&e, &id2).await;
    e.store.put(vis, &key2, 10, "text/plain");
    let (_, v) = post(
        &e.alice(),
        &format!("/api/v1/media/{id2}/complete"),
        json!({}),
    )
    .await;
    assert!(v["url"].is_null());
    // A pending private upload is visible to its owner only, even to permitted staff.
    let (_, v) = post(
        &e.alice(),
        "/api/v1/media/uploads",
        req("ticket_attachment", "c.txt", "text/plain", 10),
    )
    .await;
    let pending = format!("/api/v1/media/{}", v["id"].as_str().unwrap());
    assert_eq!(get(&e.alice(), &pending).await.0, StatusCode::OK);
    assert_eq!(get(&e.support(), &pending).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&e.participant(), &pending).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn training_videos_follow_training_view() {
    let e = Env::new().await;
    let id = upload_ready(&e, &e.editor(), "training_video", "video/mp4", 4000).await;
    let uri = format!("/api/v1/media/{id}");
    assert_eq!(get(&e.support(), &uri).await.0, StatusCode::OK);
    assert_eq!(get(&e.editor(), &uri).await.0, StatusCode::OK);
    assert_eq!(get(&e.alice(), &uri).await.0, StatusCode::NOT_FOUND);
    // The participants port is registered for tickets only.
    assert_eq!(get(&e.participant(), &uri).await.0, StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------------ staff library

#[tokio::test]
async fn library_lists_filters_and_pages() {
    let e = Env::new().await;
    let a1 = upload_ready(&e, &e.alice(), "avatar", "image/png", 10).await;
    let _a2 = upload_ready(&e, &e.bob(), "avatar", "image/jpeg", 20).await;
    let _t = upload_ready(&e, &e.alice(), "ticket_attachment", "text/plain", 30).await;
    let (_, v) = post(
        &e.editor(),
        "/api/v1/media/uploads",
        req("cms_image", "p.png", "image/png", 40),
    )
    .await;
    let pending = v["id"].as_str().unwrap().to_owned();

    let lib = e.librarian();
    let (st, v) = get(&lib, "/api/v1/admin/media").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["count"], 4);
    // Newest first.
    assert_eq!(v["results"][0]["id"], pending.as_str());
    // Private rows list without a URL; public ready rows carry the permanent one.
    let private = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["purpose"] == "ticket_attachment")
        .unwrap();
    assert!(private["url"].is_null());
    let public = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == a1.as_str())
        .unwrap();
    assert!(
        public["url"]
            .as_str()
            .unwrap()
            .starts_with("https://cdn.example.test/avatar/")
    );

    let n = |q: &str| {
        let lib = lib.clone();
        let q = q.to_owned();
        async move {
            get(&lib, &format!("/api/v1/admin/media?{q}")).await.1["count"]
                .as_i64()
                .unwrap()
        }
    };
    assert_eq!(n("purpose=avatar").await, 2);
    assert_eq!(n(&format!("owner_id={}", uid(ALICE))).await, 2);
    assert_eq!(n("status=pending").await, 1);
    assert_eq!(n("status=ready").await, 3);
    assert_eq!(n("status=deleted").await, 0);
    assert_eq!(n(&format!("purpose=avatar&owner_id={}", uid(BOB))).await, 1);

    let (st, v) = get(&lib, "/api/v1/admin/media?page_size=3&page=2").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (v["results"].as_array().unwrap().len(), v["count"].as_i64()),
        (1, Some(4))
    );
    assert_eq!(
        get(&lib, "/api/v1/admin/media?page=9").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&lib, "/api/v1/admin/media?status=weird").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(&lib, "/api/v1/admin/media?purpose=weird").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn delete_is_soft_and_a_job_removes_the_object() {
    let e = Env::new().await;
    let id = upload_ready(&e, &e.alice(), "avatar", "image/png", 10).await;
    let (_, key) = key_of(&e, &id).await;
    let uri = format!("/api/v1/admin/media/{id}");

    // Only media.manage.
    assert_eq!(
        call(&e.alice(), "DELETE", &uri, None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&e.support(), "DELETE", &uri, None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(e.store.objects.lock().unwrap().len(), 1);

    assert_eq!(
        call(&e.librarian(), "DELETE", &uri, None).await.0,
        StatusCode::NO_CONTENT
    );
    let (status, by, purged): (String, Option<Uuid>, bool) = kit_db::sqlx::query_as(
        "SELECT status, deleted_by, purged_at IS NOT NULL FROM media.media WHERE id = $1",
    )
    .bind(Uuid::parse_str(&id).unwrap())
    .fetch_one(e.t.db().pool())
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), by, purged),
        ("deleted", Some(uid(LIBRARIAN)), false)
    );
    // Gone for readers, hidden in the default list, visible when asked.
    assert_eq!(
        get(&e.alice(), &format!("/api/v1/media/{id}")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&e.librarian(), "/api/v1/admin/media").await.1["count"],
        0
    );
    assert_eq!(
        get(&e.librarian(), "/api/v1/admin/media?status=deleted")
            .await
            .1["count"],
        1
    );
    assert_eq!(
        call(&e.librarian(), "DELETE", &uri, None).await.0,
        StatusCode::NOT_FOUND
    );

    // One purge job was queued (deduplicated); running it removes the object once.
    assert_eq!(
        e.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'media.purge'")
            .await,
        1
    );
    assert_eq!(e.store.objects.lock().unwrap().len(), 1);
    assert!(e.state.purge(Uuid::parse_str(&id).unwrap()).await.unwrap());
    assert_eq!(e.store.deleted.lock().unwrap().as_slice(), [key]);
    assert!(e.store.objects.lock().unwrap().is_empty());
    assert!(!e.state.purge(Uuid::parse_str(&id).unwrap()).await.unwrap());
    // A live row is never purged.
    let live = upload_ready(&e, &e.alice(), "avatar", "image/png", 10).await;
    assert!(
        !e.state
            .purge(Uuid::parse_str(&live).unwrap())
            .await
            .unwrap()
    );
    assert_eq!(e.store.objects.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stale_pending_uploads_are_retired_by_the_cleanup_job() {
    let e = Env::new().await;
    let (_, old) = post(&e.alice(), "/api/v1/media/uploads", png(10)).await;
    let (_, fresh) = post(&e.alice(), "/api/v1/media/uploads", png(10)).await;
    let ready = upload_ready(&e, &e.alice(), "avatar", "image/png", 10).await;
    let old = Uuid::parse_str(old["id"].as_str().unwrap()).unwrap();
    // An abandoned upload that did reach storage, and a ready file that is just old.
    let (vis, key) = key_of(&e, &old.to_string()).await;
    e.store.put(vis, &key, 10, "image/png");
    kit_db::sqlx::query(
        "UPDATE media.media SET created_at = now() - interval '25 hours' WHERE id = $1 OR id = $2",
    )
    .bind(old)
    .bind(Uuid::parse_str(&ready).unwrap())
    .execute(e.t.db().pool())
    .await
    .unwrap();

    assert_eq!(e.state.cleanup_pending().await.unwrap(), 1);
    assert_eq!(e.state.cleanup_pending().await.unwrap(), 0);
    let status = |id: Uuid| {
        let pool = e.t.db().pool().clone();
        async move {
            kit_db::sqlx::query_scalar::<_, String>("SELECT status FROM media.media WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(status(old).await, "deleted");
    assert_eq!(
        status(Uuid::parse_str(fresh["id"].as_str().unwrap()).unwrap()).await,
        "pending"
    );
    assert_eq!(status(Uuid::parse_str(&ready).unwrap()).await, "ready");
    // The queued purge removes the object that had been uploaded.
    assert!(e.state.purge(old).await.unwrap());
    assert!(e.store.deleted.lock().unwrap().contains(&key));
    let deleted_by: Option<Uuid> =
        kit_db::sqlx::query_scalar("SELECT deleted_by FROM media.media WHERE id = $1")
            .bind(old)
            .fetch_one(e.t.db().pool())
            .await
            .unwrap();
    assert_eq!(deleted_by, None);
}

// ------------------------------------------------------------------ lookup port

#[tokio::test]
async fn public_urls_resolve_ready_public_objects_only() {
    let e = Env::new().await;
    let editor = e.editor();
    let public = upload_ready(&e, &editor, "cms_image", "image/png", 300).await;
    let private = upload_ready(&e, &e.alice(), "ticket_attachment", "image/png", 300).await;
    let (_, v) = post(
        &editor,
        "/api/v1/media/uploads",
        req("cms_image", "p.png", "image/png", 300),
    )
    .await;
    let pending = v["id"].as_str().unwrap().to_owned();
    let deleted = upload_ready(&e, &editor, "catalog_image", "image/png", 300).await;
    kit_db::sqlx::query("UPDATE media.media SET status = 'deleted' WHERE id = $1")
        .bind(Uuid::parse_str(&deleted).unwrap())
        .execute(e.t.db().pool())
        .await
        .unwrap();

    let id = |s: &str| Uuid::parse_str(s).unwrap();
    let ids = [
        id(&public),
        id(&private),
        id(&pending),
        id(&deleted),
        uid(9999),
    ];
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    let lookup = mod_media::MediaLookup::<Purpose>::new().with_config(config());
    let urls = lookup.public_urls(&mut conn, &ids).await.unwrap();
    let (_, key) = key_of(&e, &public).await;
    assert_eq!(urls.len(), 1, "{urls:?}");
    assert_eq!(
        urls[&id(&public)],
        format!("https://cdn.example.test/{key}")
    );

    // Without the storage configuration, or with no ids, nothing resolves.
    let bare = mod_media::MediaLookup::<Purpose>::new();
    assert!(bare.public_urls(&mut conn, &ids).await.unwrap().is_empty());
    assert!(lookup.public_urls(&mut conn, &[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn brand_image_rules_and_public_media_metadata() {
    let e = Env::new().await;
    let staff = e.as_user(16, &["settings.manage"]);
    // Raster and icon types pass; SVG, gif and anything over 1 MiB do not.
    for (ct, size, ok) in [
        ("image/png", 1024, true),
        ("image/jpeg", 1024, true),
        ("image/webp", 1024, true),
        ("image/x-icon", 1024, true),
        ("image/vnd.microsoft.icon", 1024, true),
        ("image/svg+xml", 1024, false),
        ("image/gif", 1024, false),
        ("image/png", 1024 * 1024, true),
        ("image/png", 1024 * 1024 + 1, false),
    ] {
        let (st, v) = post(
            &staff,
            "/api/v1/media/uploads",
            req("brand_image", "b.bin", ct, size),
        )
        .await;
        assert_eq!(st == StatusCode::CREATED, ok, "{ct} {size}: {v}");
    }

    let ico = upload_ready(&e, &staff, "brand_image", "image/x-icon", 300).await;
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    let lookup = mod_media::MediaLookup::<Purpose>::new().with_config(config());
    let id = Uuid::parse_str(&ico).unwrap();
    let found = lookup.public_media(&mut conn, &[id]).await.unwrap();
    let (_, key) = key_of(&e, &ico).await;
    assert!(
        key.starts_with("brand_image/") && key.ends_with(".ico"),
        "{key}"
    );
    let m = &found[&id];
    assert_eq!(m.url, format!("https://cdn.example.test/{key}"));
    assert_eq!(m.content_type.as_deref(), Some("image/x-icon"));
    // Images are not decoded, so no size is reported.
    assert_eq!((m.width, m.height), (None, None));
    let bare = mod_media::MediaLookup::<Purpose>::new();
    assert!(
        bare.public_media(&mut conn, &[id])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn retire_owned_touches_only_the_owners_upload_of_that_purpose() {
    let e = Env::new().await;
    let mine = upload_ready(&e, &e.alice(), "avatar", "image/png", 10).await;
    let ticket = upload_ready(&e, &e.alice(), "ticket_attachment", "image/png", 10).await;
    let bobs = upload_ready(&e, &e.bob(), "avatar", "image/png", 10).await;
    let (mine, ticket, bobs) = (
        Uuid::parse_str(&mine).unwrap(),
        Uuid::parse_str(&ticket).unwrap(),
        Uuid::parse_str(&bobs).unwrap(),
    );
    let lookup = mod_media::MediaLookup::<Purpose>::new();
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    let alice = uid(ALICE);
    // Another purpose, someone else's and unknown ids: untouched.
    for id in [ticket, bobs, uid(9999)] {
        assert!(
            !lookup
                .retire_owned(&mut conn, alice, "avatar", id)
                .await
                .unwrap()
        );
    }
    let live = e
        .count("SELECT count(*) FROM media.media WHERE status = 'ready'")
        .await;
    assert_eq!(live, 3);
    assert_eq!(
        e.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'media.purge'")
            .await,
        0
    );
    // The owner's avatar: retired once, the object removal queued, a replay is a no-op.
    assert!(
        lookup
            .retire_owned(&mut conn, alice, "avatar", mine)
            .await
            .unwrap()
    );
    assert!(
        !lookup
            .retire_owned(&mut conn, alice, "avatar", mine)
            .await
            .unwrap()
    );
    assert_eq!(
        e.count("SELECT count(*) FROM media.media WHERE status = 'deleted'")
            .await,
        1
    );
    assert_eq!(
        e.count("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'media.purge'")
            .await,
        1
    );
    assert!(e.state.purge(mine).await.unwrap());
}

// ------------------------------------------------------------------ app catalog

#[test]
fn the_test_catalog_passes_the_module_checks() {
    assert_eq!(mod_media::check_purposes::<Purpose>(), Ok(()));
}

/// Account erasure retires exactly the purposes the app marks personal, of that user only, and
/// queues their objects' removal; other files stay.
#[tokio::test]
async fn account_erasure_retires_only_the_users_personal_files() {
    use mod_media::AccountDataService;
    use ports::account::AccountDataPort;

    let e = Env::new().await;
    let avatar = upload_ready(&e, &e.alice(), "avatar", "image/png", 10).await;
    let kyc = upload_ready(&e, &e.alice(), "kyc_document", "application/pdf", 10).await;
    let ticket = upload_ready(&e, &e.alice(), "ticket_attachment", "text/plain", 10).await;
    let bobs = upload_ready(&e, &e.bob(), "avatar", "image/png", 10).await;

    let mut tx = e.t.db().pool().begin().await.unwrap();
    AccountDataService::<Purpose>::new()
        .anonymise(&mut tx, uid(ALICE))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let status = |id: String| {
        let pool = e.t.db().pool().clone();
        async move {
            kit_db::sqlx::query_scalar::<_, String>("SELECT status FROM media.media WHERE id = $1")
                .bind(Uuid::parse_str(&id).unwrap())
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(status(avatar).await, "deleted");
    assert_eq!(status(kyc).await, "deleted");
    assert_eq!(status(ticket).await, "ready");
    assert_eq!(status(bobs).await, "ready");
    let purges: i64 =
        kit_db::sqlx::query_scalar("SELECT count(*) FROM kit_jobs.jobs WHERE kind = $1")
            .bind(mod_media::PURGE_JOB)
            .fetch_one(e.t.db().pool())
            .await
            .unwrap();
    assert_eq!(purges, 2);
}

/// Without the CHECK constraint the database accepts any text; the app's enum is the gate.
#[tokio::test]
async fn purposes_outside_the_apps_catalog_are_refused() {
    let e = Env::new().await;
    let (st, _) = post(
        &e.editor(),
        "/api/v1/media/uploads",
        req("not_a_purpose", "a.png", "image/png", 10),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let constraint: Option<String> = kit_db::sqlx::query_scalar(
        "SELECT conname::text FROM pg_constraint WHERE conname = 'media_purpose_check'",
    )
    .fetch_optional(e.t.db().pool())
    .await
    .unwrap();
    assert_eq!(constraint, None);
}
