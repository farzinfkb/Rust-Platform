#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]
//! AVIF/WebP renditions of public images: the job, the views, the public
//! endpoint, the rebuild endpoint, the sweep and the purge. Storage is an in-memory fake.

use std::collections::{BTreeSet, HashMap};
use std::io::Cursor;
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
use mod_media::{
    EncodedVariant, ImageCrateTranscoder, ImageTranscoder, MediaConfig, ObjectHead, ObjectStore,
    StoreError, TranscodeError, Transcoded, VariantFormat, VariantsOutcome, Visibility,
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "support/purpose.rs"]
mod purpose;
use purpose::Purpose;

type Media = mod_media::Media<Purpose>;

const ALICE: u128 = 1;
const EDITOR: u128 = 3;
const LIBRARIAN: u128 = 5;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

type Key = (String, String);

/// In-memory storage with bytes. `on_put` runs after every put (race simulation).
#[derive(Default)]
struct FakeStore {
    objects: Mutex<HashMap<Key, (Vec<u8>, String)>>,
    deleted: Mutex<Vec<String>>,
    puts: Mutex<Vec<String>>,
    fail_put: Mutex<bool>,
    /// Puts that succeed before the next ones fail.
    puts_left: Mutex<Option<usize>>,
    fail_delete: Mutex<bool>,
    on_put: Mutex<Option<(kit_db::sqlx::PgPool, Uuid)>>,
    /// Keys read whole.
    gets: Mutex<Vec<String>>,
    /// The put of a key with this ending waits, once written, until the test goes on.
    hold: Mutex<Option<(&'static str, Arc<Gate>)>>,
    /// The delete of a key with this ending waits until the test goes on: before the file goes, or
    /// (`true`) after. With `fail_delete` set by then, its answer is lost.
    hold_delete: Mutex<Option<(&'static str, bool, Arc<Gate>)>>,
}

#[derive(Default)]
struct Gate {
    reached: tokio::sync::Notify,
    open: tokio::sync::Notify,
}

impl FakeStore {
    fn key(v: Visibility, k: &str) -> Key {
        (v.as_str().to_owned(), k.to_owned())
    }

    fn seed(&self, v: Visibility, k: &str, bytes: Vec<u8>, ct: &str) {
        self.objects
            .lock()
            .unwrap()
            .insert(Self::key(v, k), (bytes, ct.to_owned()));
    }

    fn has(&self, v: Visibility, k: &str) -> bool {
        self.objects.lock().unwrap().contains_key(&Self::key(v, k))
    }

    fn bytes(&self, v: Visibility, k: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(&Self::key(v, k))
            .map(|o| o.0.clone())
    }

    fn keys(&self) -> BTreeSet<String> {
        self.objects
            .lock()
            .unwrap()
            .keys()
            .map(|k| k.1.clone())
            .collect()
    }
}

#[async_trait]
impl ObjectStore for FakeStore {
    async fn head(&self, v: Visibility, key: &str) -> Result<Option<ObjectHead>, StoreError> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .get(&Self::key(v, key))
            .map(|(b, ct)| ObjectHead {
                size: b.len() as u64,
                content_type: Some(ct.clone()),
            }))
    }

    async fn delete(&self, v: Visibility, key: &str) -> Result<(), StoreError> {
        if *self.fail_delete.lock().unwrap() {
            return Err(StoreError("storage down".into()));
        }
        let held = self
            .hold_delete
            .lock()
            .unwrap()
            .take_if(|(end, ..)| key.ends_with(*end));
        let remove = || self.objects.lock().unwrap().remove(&Self::key(v, key));
        if let Some((_, gone_first, gate)) = held {
            if gone_first {
                remove();
            }
            gate.reached.notify_one();
            gate.open.notified().await;
            if !gone_first {
                remove();
            }
            if *self.fail_delete.lock().unwrap() {
                return Err(StoreError("no answer".into()));
            }
        } else {
            remove();
        }
        self.deleted.lock().unwrap().push(key.to_owned());
        Ok(())
    }

    async fn get(
        &self,
        v: Visibility,
        key: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.gets.lock().unwrap().push(key.to_owned());
        let got = self.bytes(v, key);
        if got.as_ref().is_some_and(|b| b.len() as u64 > max_bytes) {
            return Err(StoreError("too large".into()));
        }
        Ok(got)
    }

    async fn put(
        &self,
        v: Visibility,
        key: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<(), StoreError> {
        if *self.fail_put.lock().unwrap() {
            return Err(StoreError("storage down".into()));
        }
        if let Some(left) = self.puts_left.lock().unwrap().as_mut() {
            if *left == 0 {
                return Err(StoreError("storage down".into()));
            }
            *left -= 1;
        }
        self.seed(v, key, body, content_type);
        self.puts.lock().unwrap().push(key.to_owned());
        let gate = self
            .hold
            .lock()
            .unwrap()
            .take_if(|(end, _)| key.ends_with(*end));
        if let Some((_, gate)) = gate {
            gate.reached.notify_one();
            gate.open.notified().await;
        }
        let hook = self.on_put.lock().unwrap().take();
        if let Some((pool, id)) = hook {
            kit_db::sqlx::query("UPDATE media.media SET status = 'deleted' WHERE id = $1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        Ok(())
    }
}

/// Gives back what the test says, at the widths it says (no AVIF encoding).
struct FakeTranscoder {
    width: u32,
    height: u32,
    /// (format, width, byte length)
    out: Vec<(VariantFormat, u32, usize)>,
    result: Result<(), TranscodeError>,
}

impl ImageTranscoder for FakeTranscoder {
    fn transcode(&self, _: &[u8], _: &str, _: &[u32]) -> Result<Transcoded, TranscodeError> {
        self.result?;
        Ok(Transcoded {
            width: self.width,
            height: self.height,
            variants: self
                .out
                .iter()
                .map(|(f, w, n)| EncodedVariant {
                    format: *f,
                    width: *w,
                    height: *w / 2,
                    bytes: vec![7; *n],
                })
                .collect(),
        })
    }
}

fn fake(out: Vec<(VariantFormat, u32, usize)>) -> Arc<FakeTranscoder> {
    Arc::new(FakeTranscoder {
        width: 1000,
        height: 500,
        out,
        result: Ok(()),
    })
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
    async fn new(tc: Option<Arc<dyn ImageTranscoder>>) -> Env {
        kit_http::i18n::register(mod_media::MESSAGES);
        let t = TestDb::new(&[&mod_media::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let store = Arc::new(FakeStore::default());
        let mut state = Media::new(t.db().clone()).with_storage(config(), store.clone());
        if let Some(tc) = tc {
            state = state.with_transcoder(tc);
        }
        Env { t, state, store }
    }

    fn router(&self, p: Option<Principal>) -> Router {
        Api::<Media>::new()
            .module(mod_media::routes::<_, Purpose>())
            .router()
            .layer(middleware::from_fn(move |mut req: Request, next: Next| {
                let p = p.clone();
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
            permissions: perms.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }))
    }

    fn editor(&self) -> Router {
        self.as_user(EDITOR, &["cms.edit", "catalog.edit", "settings.manage"])
    }
    fn alice(&self) -> Router {
        self.as_user(ALICE, &[])
    }
    fn librarian(&self) -> Router {
        self.as_user(LIBRARIAN, &["media.manage"])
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

    async fn key_of(&self, id: &str) -> String {
        kit_db::sqlx::query_scalar("SELECT object_key FROM media.media WHERE id = $1")
            .bind(Uuid::parse_str(id).unwrap())
            .fetch_one(self.t.db().pool())
            .await
            .unwrap()
    }

    async fn state_of(&self, id: &str) -> Option<String> {
        kit_db::sqlx::query_scalar("SELECT variants_state FROM media.media WHERE id = $1")
            .bind(Uuid::parse_str(id).unwrap())
            .fetch_one(self.t.db().pool())
            .await
            .unwrap()
    }

    /// Requests a slot, puts `bytes` into storage, completes. Returns the media id.
    async fn upload(&self, app: &Router, purpose: &str, ct: &str, bytes: Vec<u8>) -> String {
        let (st, v, _) = call(
            app,
            "POST",
            "/api/v1/media/uploads",
            Some(
                json!({"purpose": purpose, "filename": "secret-name.png", "content_type": ct,
                        "size": bytes.len()}),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        let id = v["id"].as_str().unwrap().to_owned();
        let vis = if purpose == "ticket_attachment" {
            Visibility::Private
        } else {
            Visibility::Public
        };
        self.store.seed(vis, &self.key_of(&id).await, bytes, ct);
        let (st, v, _) = call(
            app,
            "POST",
            &format!("/api/v1/media/{id}/complete"),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        id
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value, axum::http::HeaderMap) {
    call_h(app, method, uri, body, &[]).await
}

async fn call_h(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    extra: &[(&str, &str)],
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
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

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

/// A noisy PNG (does not compress well, so renditions are smaller than the original).
fn noisy_png(w: u32, h: u32) -> Vec<u8> {
    let mut x: u32 = 12345;
    let img = image::RgbImage::from_fn(w, h, |_, _| {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let b = x.to_be_bytes();
        image::Rgb([b[0], b[1], b[2]])
    });
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn jobs_for(kind: &'static str) -> &'static str {
    match kind {
        "variants" => "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'media.variants'",
        _ => "SELECT 0::bigint",
    }
}

// ------------------------------------------------------------------ queueing

#[tokio::test]
async fn completing_a_public_site_image_queues_one_job_and_others_none() {
    let e = Env::new(Some(fake(vec![]))).await;
    let editor = e.editor();
    e.upload(&editor, "cms_image", "image/png", vec![1; 10])
        .await;
    e.upload(&editor, "catalog_image", "image/jpeg", vec![1; 10])
        .await;
    e.upload(&editor, "brand_image", "image/webp", vec![1; 10])
        .await;
    assert_eq!(e.count(jobs_for("variants")).await, 3);
    // Not decoded here (GIF, AVIF, ICO), not a site purpose (avatar), private.
    e.upload(&editor, "cms_image", "image/gif", vec![1; 10])
        .await;
    e.upload(&editor, "cms_image", "image/avif", vec![1; 10])
        .await;
    e.upload(&editor, "brand_image", "image/x-icon", vec![1; 10])
        .await;
    e.upload(&e.alice(), "avatar", "image/png", vec![1; 10])
        .await;
    e.upload(&e.alice(), "ticket_attachment", "image/png", vec![1; 10])
        .await;
    assert_eq!(e.count(jobs_for("variants")).await, 3);
    // Completing again does not queue it twice.
    let id: Uuid = kit_db::sqlx::query_scalar(
        "SELECT id FROM media.media WHERE purpose = 'cms_image' AND content_type = 'image/png'",
    )
    .fetch_one(e.t.db().pool())
    .await
    .unwrap();
    let (st, _, _) = call(
        &editor,
        "POST",
        &format!("/api/v1/media/{id}/complete"),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e.count(jobs_for("variants")).await, 3);
}

#[tokio::test]
async fn without_a_transcoder_nothing_is_queued_and_the_job_skips() {
    let e = Env::new(None).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 10])
        .await;
    assert_eq!(e.count(jobs_for("variants")).await, 0);
    assert!(!e.state.variants_enabled());
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Skipped
    );
    assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
}

// ------------------------------------------------------------------ the job

#[tokio::test]
async fn the_job_stores_renditions_next_to_the_original_and_the_views_list_them() {
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Avif, 480, 100),
        (VariantFormat::Webp, 480, 300),
        (VariantFormat::Avif, 1000, 400),
        (VariantFormat::Webp, 1000, 900),
    ])))
    .await;
    let editor = e.editor();
    let original = vec![9u8; 1000];
    let id = e
        .upload(&editor, "cms_image", "image/png", original.clone())
        .await;
    let key = e.key_of(&id).await;
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Done { kept: 4 }
    );
    // Original untouched, renditions at deterministic keys.
    assert_eq!(e.store.bytes(Visibility::Public, &key), Some(original));
    let base = key.strip_suffix(".png").unwrap();
    for k in ["_480w.avif", "_480w.webp", "_1000w.avif", "_1000w.webp"] {
        assert!(
            e.store.has(Visibility::Public, &format!("{base}{k}")),
            "{k}"
        );
    }
    assert_eq!(e.state_of(&id).await.as_deref(), Some("done"));
    // Confirming again answers what the file has by now.
    let path = format!("/api/v1/media/{id}/complete");
    let (st, v, _) = call(&editor, "POST", &path, Some(json!({}))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["variants"].as_array().map(Vec::len), Some(4), "{v}");

    // GET /media/{id}: signed-in readers see width/height and the list, smallest first.
    let (st, v, _) = call(&e.alice(), "GET", &format!("/api/v1/media/{id}"), None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["width"].as_u64(), v["height"].as_u64()),
        (Some(1000), Some(500))
    );
    let vs = v["variants"].as_array().unwrap();
    let got: Vec<(String, u64, u64)> = vs
        .iter()
        .map(|x| {
            (
                x["format"].as_str().unwrap().to_owned(),
                x["width"].as_u64().unwrap(),
                x["size"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("avif".to_owned(), 480, 100),
            ("webp".to_owned(), 480, 300),
            ("avif".to_owned(), 1000, 400),
            ("webp".to_owned(), 1000, 900),
        ]
    );
    assert_eq!(vs[0]["content_type"], "image/avif");
    assert_eq!(
        vs[0]["url"],
        format!("https://cdn.example.test/{base}_480w.avif")
    );
    // The staff library lists them too.
    let (_, v, _) = call(
        &e.librarian(),
        "GET",
        "/api/v1/admin/media?purpose=cms_image",
        None,
    )
    .await;
    assert_eq!(v["results"][0]["variants"].as_array().unwrap().len(), 4);
    // A second run does nothing.
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Skipped
    );
}

/// Width set of one format in `media.variants`.
async fn widths_of(e: &Env, id: &str, format: &str) -> Vec<i32> {
    kit_db::sqlx::query_scalar(
        "SELECT width FROM media.variants WHERE media_id = $1 AND format = $2 ORDER BY width",
    )
    .bind(Uuid::parse_str(id).unwrap())
    .bind(format)
    .fetch_all(e.t.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn every_rendition_is_kept_so_both_formats_have_the_same_widths() {
    // Rendition policy v2: a small, well-compressed original (100 bytes) is smaller than most of
    // its WebP renditions; they are kept anyway, at every width and at the native width.
    let mut out = Vec::new();
    for w in [128, 256, 512] {
        out.push((VariantFormat::Avif, w, 60));
        out.push((VariantFormat::Webp, w, 100 + w as usize)); // never smaller than the original
    }
    let e = Env::new(Some(fake(out))).await;
    let id = e
        .upload(&e.editor(), "catalog_image", "image/png", vec![1; 100])
        .await;
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Done { kept: 6 }
    );
    let avif = widths_of(&e, &id, "avif").await;
    assert_eq!(avif, vec![128, 256, 512]);
    assert_eq!(widths_of(&e, &id, "webp").await, avif);
    // The public view lists both formats at every width.
    let (_, v, _) = call(&e.alice(), "GET", &format!("/api/v1/media/{id}"), None).await;
    assert_eq!(v["variants"].as_array().unwrap().len(), 6, "{v}");

    // One rendition bigger than the original is still stored.
    let e2 = Env::new(Some(fake(vec![(VariantFormat::Webp, 1000, 5000)]))).await;
    let id2 = e2
        .upload(&e2.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    assert_eq!(
        e2.state.make_variants(id2.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
    let (_, v, _) = call(&e2.alice(), "GET", &format!("/api/v1/media/{id2}"), None).await;
    assert_eq!(v["width"], 1000);
}

#[tokio::test]
async fn migration_9_queues_every_processed_image_again() {
    let e = Env::new(Some(fake(vec![(VariantFormat::Webp, 128, 10)]))).await;
    let done = e
        .upload(&e.editor(), "catalog_image", "image/png", vec![1; 100])
        .await;
    e.state.make_variants(done.parse().unwrap()).await.unwrap();
    // Done with no rendition left (v1 could drop them all) is redone as well.
    let empty = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let skipped = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let pool = e.t.db().pool();
    for (id, state) in [(&empty, "done"), (&skipped, "skipped")] {
        kit_db::sqlx::query("UPDATE media.media SET variants_state = $2 WHERE id = $1")
            .bind(Uuid::parse_str(id).unwrap())
            .bind(state)
            .execute(pool)
            .await
            .unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    kit_db::sqlx::query("SET LOCAL search_path = media")
        .execute(&mut *tx)
        .await
        .unwrap();
    kit_db::sqlx::raw_sql(include_str!("../migrations/0009_rendition_policy_v2.sql"))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let state = |id: String| async move {
        kit_db::sqlx::query_scalar::<_, Option<String>>(
            "SELECT variants_state FROM media.media WHERE id = $1",
        )
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(state(done.clone()).await, None);
    assert_eq!(state(empty.clone()).await, None);
    assert_eq!(state(skipped.clone()).await.as_deref(), Some("skipped"));
}

#[tokio::test]
async fn an_undecodable_file_is_final_and_a_storage_failure_retries() {
    let bad = Arc::new(FakeTranscoder {
        width: 0,
        height: 0,
        out: vec![],
        result: Err(TranscodeError::Undecodable),
    });
    let e = Env::new(Some(bad)).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 10])
        .await;
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Failed
    );
    assert_eq!(e.state_of(&id).await.as_deref(), Some("failed"));
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Skipped
    );
    let (_, v, _) = call(&e.alice(), "GET", &format!("/api/v1/media/{id}"), None).await;
    assert!(v.get("variants").is_none() && v.get("width").is_none());

    // Storage refuses the write: an error (the worker retries), nothing recorded.
    let e = Env::new(Some(fake(vec![(VariantFormat::Avif, 1000, 5)]))).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    *e.store.fail_put.lock().unwrap() = true;
    assert!(e.state.make_variants(id.parse().unwrap()).await.is_err());
    assert_eq!(e.state_of(&id).await, None);
    assert_eq!(e.count("SELECT count(*) FROM media.variants").await, 0);
    *e.store.fail_put.lock().unwrap() = false;
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
}

#[tokio::test]
async fn a_file_deleted_while_the_job_works_leaves_no_renditions_behind() {
    let e = Env::new(Some(fake(vec![(VariantFormat::Avif, 1000, 5)]))).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    *e.store.on_put.lock().unwrap() = Some((e.t.db().pool().clone(), uuid));
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Gone
    );
    assert_eq!(e.count("SELECT count(*) FROM media.variants").await, 0);
    assert!(
        !e.store.keys().iter().any(|k| k.contains("_1000w")),
        "{:?}",
        e.store.keys()
    );
    // A row that is already gone, and an original missing in storage.
    assert_eq!(
        e.state.make_variants(Uuid::from_u128(77)).await.unwrap(),
        VariantsOutcome::Gone
    );
    let id2 = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let key2 = e.key_of(&id2).await;
    e.store.delete(Visibility::Public, &key2).await.unwrap();
    assert_eq!(
        e.state.make_variants(id2.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Gone
    );
}

#[tokio::test]
async fn renditions_that_cannot_be_removed_keep_the_job_and_the_purge_going() {
    let e = Env::new(Some(fake(vec![(VariantFormat::Avif, 1000, 5)]))).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    *e.store.on_put.lock().unwrap() = Some((e.t.db().pool().clone(), uuid));
    *e.store.fail_delete.lock().unwrap() = true;
    assert!(e.state.make_variants(uuid).await.is_err());
    // A purge that ended meanwhile closed the row.
    kit_db::sqlx::query("UPDATE media.media SET purged_at = now() WHERE id = $1")
        .bind(uuid)
        .execute(e.t.db().pool())
        .await
        .unwrap();
    *e.store.fail_delete.lock().unwrap() = false;
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Gone
    );
    e.state.cleanup_pending().await.unwrap();
    assert!(e.store.keys().is_empty(), "{:?}", e.store.keys());
}

#[tokio::test]
async fn purging_a_deleted_file_removes_its_renditions_too() {
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Avif, 480, 5),
        (VariantFormat::Avif, 1000, 6),
    ])))
    .await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    e.state.make_variants(uuid).await.unwrap();
    assert_eq!(e.store.keys().len(), 3);
    let (st, _, _) = call(
        &e.librarian(),
        "DELETE",
        &format!("/api/v1/admin/media/{id}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(e.state.purge(uuid).await.unwrap());
    assert!(e.store.keys().is_empty(), "{:?}", e.store.keys());
    assert_eq!(e.count("SELECT count(*) FROM media.variants").await, 0);
    // The deleted file is not served any more, with or without renditions.
    assert_eq!(
        call(
            &e.anon(),
            "GET",
            &format!("/api/v1/public/media/{id}"),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn renditions_written_before_a_failure_go_with_the_deleted_file() {
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Avif, 480, 5),
        (VariantFormat::Webp, 480, 5),
        (VariantFormat::Avif, 1000, 6),
    ])))
    .await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    *e.store.puts_left.lock().unwrap() = Some(2);
    assert!(e.state.make_variants(uuid).await.is_err());
    assert_eq!(e.store.keys().len(), 3, "the original and two renditions");
    let uri = format!("/api/v1/admin/media/{id}");
    let (st, _, _) = call(&e.librarian(), "DELETE", &uri, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(e.state.purge(uuid).await.unwrap());
    assert!(e.store.keys().is_empty(), "{:?}", e.store.keys());

    // A run that was still writing during the purge: its retry has the file purged again.
    let key = e.key_of(&id).await;
    let late = format!("{}_480w.webp", key.strip_suffix(".png").unwrap());
    e.store
        .seed(Visibility::Public, &late, vec![7; 5], "image/webp");
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Gone
    );
    e.state.cleanup_pending().await.unwrap();
    assert!(e.store.keys().is_empty(), "{:?}", e.store.keys());
}

#[tokio::test]
async fn renditions_of_a_failed_run_with_other_widths_are_replaced() {
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Avif, 480, 5),
        (VariantFormat::Webp, 480, 5),
    ])))
    .await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    *e.store.puts_left.lock().unwrap() = Some(1);
    assert!(e.state.make_variants(uuid).await.is_err());
    *e.store.puts_left.lock().unwrap() = None;
    let other = e
        .state
        .clone()
        .with_transcoder(fake(vec![(VariantFormat::Webp, 960, 5)]));
    assert_eq!(
        other.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
    assert_eq!(e.store.keys().len(), 2, "{:?}", e.store.keys());
    assert_eq!(
        e.count("SELECT count(*) FROM media.media WHERE rendition_keys IS NOT NULL")
            .await,
        0
    );
}

/// Old and new processes of a rolling deploy make the same image with different widths.
#[tokio::test]
async fn overlapping_runs_with_other_widths_never_list_a_removed_file() {
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Webp, 480, 5),
        (VariantFormat::Webp, 960, 5),
    ])))
    .await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    let gate = Arc::new(Gate::default());
    *e.store.hold.lock().unwrap() = Some(("_960w.webp", gate.clone()));
    let state = e.state.clone();
    let slow = tokio::spawn(async move { state.make_variants(uuid).await });
    gate.reached.notified().await;
    // The other run starts and ends while the first has written its files but not listed them.
    let other = e
        .state
        .clone()
        .with_transcoder(fake(vec![(VariantFormat::Webp, 480, 5)]));
    assert_eq!(
        other.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
    gate.open.notify_one();
    let first = slow.await.unwrap();
    let missing = async || -> Vec<String> {
        let listed: Vec<String> =
            kit_db::sqlx::query_scalar("SELECT object_key FROM media.variants")
                .fetch_all(e.t.db().pool())
                .await
                .unwrap();
        let there = e.store.keys();
        listed.into_iter().filter(|k| !there.contains(k)).collect()
    };
    assert_eq!(missing().await, Vec::<String>::new());
    assert!(first.is_err(), "the job must run again: {first:?}");
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Done { kept: 2 }
    );
    assert_eq!(missing().await, Vec::<String>::new());
    assert_eq!(widths_of(&e, &id, "webp").await, [480, 960]);
    assert_eq!(e.store.keys().len(), 3);
}

/// An image with renditions at 480 and 960, and a run of a process that makes only 960: it has listed its
/// own and hangs in the storage call that removes the other. `gone_first`: that call has done its work.
async fn hanging_removal(
    gone_first: bool,
) -> (
    Env,
    Uuid,
    Arc<Gate>,
    tokio::task::JoinHandle<Result<VariantsOutcome, mod_media::MediaJobError>>,
) {
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Webp, 480, 5),
        (VariantFormat::Webp, 960, 5),
    ])))
    .await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    e.state.make_variants(uuid).await.unwrap();
    e.want_again().await;
    let gate = Arc::new(Gate::default());
    *e.store.hold_delete.lock().unwrap() = Some(("_480w.webp", gone_first, gate.clone()));
    let other = e
        .state
        .clone()
        .with_transcoder(fake(vec![(VariantFormat::Webp, 960, 5)]));
    let run = tokio::spawn(async move { other.make_variants(uuid).await });
    gate.reached.notified().await;
    (e, uuid, gate, run)
}

impl Env {
    async fn want_again(&self) {
        sqlx::query("UPDATE media.media SET variants_state = NULL")
            .execute(self.t.db().pool())
            .await
            .unwrap();
    }

    /// Listed renditions that storage does not have.
    async fn missing(&self) -> Vec<String> {
        let listed: Vec<String> = sqlx::query_scalar("SELECT object_key FROM media.variants")
            .fetch_all(self.t.db().pool())
            .await
            .unwrap();
        let there = self.store.keys();
        listed.into_iter().filter(|k| !there.contains(k)).collect()
    }

    /// Whatever the runs before left, one more makes both widths and leaves nothing else.
    async fn settles(&self, id: Uuid) {
        assert_eq!(
            self.state.make_variants(id).await.unwrap(),
            VariantsOutcome::Done { kept: 2 }
        );
        assert_eq!(self.missing().await, Vec::<String>::new());
        assert_eq!(self.store.keys().len(), 3, "{:?}", self.store.keys());
        let pending = "SELECT count(*) FROM media.media
                        WHERE rendition_keys IS NOT NULL OR removing_keys IS NOT NULL";
        assert_eq!(self.count(pending).await, 0);
    }

    async fn delete_and_purge(&self, id: Uuid) {
        let uri = format!("/api/v1/admin/media/{id}");
        let (st, _, _) = call(&self.librarian(), "DELETE", &uri, None).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        assert!(self.state.purge(id).await.unwrap());
        assert!(self.store.keys().is_empty(), "{:?}", self.store.keys());
    }
}

#[tokio::test]
async fn no_lock_is_held_while_storage_removes_a_file() {
    let (e, id, gate, run) = hanging_removal(false).await;
    sqlx::query("SELECT 1 FROM media.media WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(id)
        .execute(e.t.db().pool())
        .await
        .expect("the row is free");
    let open = "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND state LIKE 'idle in transaction%'";
    assert_eq!(e.count(open).await, 0);
    gate.open.notify_one();
    assert_eq!(
        run.await.unwrap().unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
    assert_eq!(e.store.keys().len(), 2, "{:?}", e.store.keys());
    let pending = "SELECT count(*) FROM media.media WHERE removing_keys IS NOT NULL";
    assert_eq!(e.count(pending).await, 0);
}

#[tokio::test]
async fn a_removal_that_stops_half_way_is_taken_up_by_the_next_run_or_the_purge() {
    for purge in [false, true] {
        let (e, id, _gate, run) = hanging_removal(false).await;
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        assert_eq!(e.store.keys().len(), 3, "the file is still there");
        if purge {
            e.delete_and_purge(id).await;
            continue;
        }
        e.want_again().await;
        // Storage fails at first, too.
        *e.store.fail_delete.lock().unwrap() = true;
        let narrow = e
            .state
            .clone()
            .with_transcoder(fake(vec![(VariantFormat::Webp, 960, 5)]));
        narrow.make_variants(id).await.unwrap();
        *e.store.fail_delete.lock().unwrap() = false;
        e.want_again().await;
        narrow.make_variants(id).await.unwrap();
        assert_eq!(e.store.keys().len(), 2, "{:?}", e.store.keys());
    }
}

/// The release before purges without looking at `removing_keys`.
#[tokio::test]
async fn a_file_that_an_older_process_left_behind_is_purged_by_the_clean_up() {
    let (e, id, _gate, run) = hanging_removal(false).await;
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    let uri = format!("/api/v1/admin/media/{id}");
    let (st, _, _) = call(&e.librarian(), "DELETE", &uri, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    sqlx::query("UPDATE media.media SET purged_at = now()")
        .execute(e.t.db().pool())
        .await
        .unwrap();
    assert!(!e.store.keys().is_empty());
    e.state.cleanup_pending().await.unwrap();
    assert!(e.store.keys().is_empty(), "{:?}", e.store.keys());
    let left =
        "SELECT count(*) FROM media.media WHERE purged_at IS NULL OR removing_keys IS NOT NULL";
    assert_eq!(e.count(left).await, 0);
}

#[tokio::test]
async fn a_file_written_and_listed_while_it_is_removed_is_made_again() {
    for gone_first in [false, true] {
        let (e, id, gate, run) = hanging_removal(gone_first).await;
        e.want_again().await;
        assert_eq!(
            e.state.make_variants(id).await.unwrap(),
            VariantsOutcome::Done { kept: 2 }
        );
        let jobs = e.count(jobs_for("variants")).await;
        gate.open.notify_one();
        run.await.unwrap().unwrap();
        assert_eq!(e.missing().await, Vec::<String>::new());
        assert_eq!(e.count(jobs_for("variants")).await, jobs + 1);
        e.settles(id).await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RemovalEnds {
    /// The process dies; its last call still reaches storage.
    Dead,
    /// The file goes, but storage does not say so.
    WithoutAnswer,
    Well,
}

#[tokio::test]
async fn a_listed_file_taken_by_an_older_removal_is_made_again() {
    // With 1200 the run that lists the file has something of its own to remove, too.
    for (widths, end) in [
        ([480, 960], RemovalEnds::Dead),
        ([480, 1200], RemovalEnds::Dead),
        ([480, 960], RemovalEnds::WithoutAnswer),
        ([480, 1200], RemovalEnds::WithoutAnswer),
        ([480, 1200], RemovalEnds::Well),
    ] {
        a_removal_ends_after_the_file_was_listed(widths, end).await;
    }
}

async fn a_removal_ends_after_the_file_was_listed(widths: [u32; 2], end: RemovalEnds) {
    let (e, id, gate, run) = hanging_removal(false).await;
    e.want_again().await;
    let other = e
        .state
        .clone()
        .with_transcoder(fake(widths.map(|w| (VariantFormat::Webp, w, 5)).to_vec()));
    let made = VariantsOutcome::Done { kept: 2 };
    assert_eq!(other.make_variants(id).await.unwrap(), made);
    if end == RemovalEnds::Dead {
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        let mut objects = e.store.objects.lock().unwrap();
        objects.retain(|(_, key), _| !key.ends_with("_480w.webp"));
    } else {
        *e.store.fail_delete.lock().unwrap() = end == RemovalEnds::WithoutAnswer;
        gate.open.notify_one();
        run.await.unwrap().unwrap();
        *e.store.fail_delete.lock().unwrap() = false;
    }
    if end == RemovalEnds::Well {
        // It noticed, and has queued the job that makes the file again.
        assert_eq!(other.make_variants(id).await.unwrap(), made);
        assert_eq!(e.missing().await, Vec::<String>::new());
    } else {
        assert_eq!(e.missing().await.len(), 1, "{widths:?} {end:?}");
    }
    // Within the hour it might still be going on.
    assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
    sqlx::query("UPDATE media.media SET removing_since = removing_since - interval '2 hours'")
        .execute(e.t.db().pool())
        .await
        .unwrap();
    assert_eq!(
        e.state.variants_sweep().await.unwrap(),
        1,
        "{widths:?} {end:?}"
    );
    e.settles(id).await;
    let marked = "SELECT count(*) FROM media.media WHERE removing_since IS NOT NULL";
    assert_eq!(e.count(marked).await, 0);
}

#[tokio::test]
async fn a_file_written_but_not_listed_while_it_is_removed_is_not_lost() {
    for (gone_first, dies) in [(false, false), (true, false), (true, true)] {
        let (e, id, gate, run) = hanging_removal(gone_first).await;
        e.want_again().await;
        let written = Arc::new(Gate::default());
        *e.store.hold.lock().unwrap() = Some(("_960w.webp", written.clone()));
        let state = e.state.clone();
        let writer = tokio::spawn(async move { state.make_variants(id).await });
        written.reached.notified().await;
        gate.open.notify_one();
        run.await.unwrap().unwrap();
        if dies {
            writer.abort();
            assert!(writer.await.unwrap_err().is_cancelled());
            e.delete_and_purge(id).await;
            continue;
        }
        written.open.notify_one();
        let first = writer.await.unwrap();
        assert!(first.is_err(), "the job must run again: {first:?}");
        assert_eq!(e.missing().await, Vec::<String>::new());
        e.settles(id).await;
    }
}

/// Counts its runs and blocks until the test lets it go.
struct BlockingTranscoder {
    started: std::sync::atomic::AtomicUsize,
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl ImageTranscoder for BlockingTranscoder {
    fn transcode(&self, _: &[u8], _: &str, _: &[u32]) -> Result<Transcoded, TranscodeError> {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = self.go.lock().unwrap().recv();
        Err(TranscodeError::Undecodable)
    }
}

#[tokio::test]
async fn an_aborted_job_keeps_the_encode_slot_until_its_encode_ends() {
    let (go, wait) = std::sync::mpsc::channel();
    let tc = Arc::new(BlockingTranscoder {
        started: Default::default(),
        go: Mutex::new(wait),
    });
    let e = Env::new(Some(tc.clone())).await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let id = e
            .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
            .await;
        ids.push(id);
    }
    let run = |id: &str| {
        let (state, id) = (e.state.clone(), id.parse().unwrap());
        tokio::spawn(async move { state.make_variants(id).await })
    };
    let started = || tc.started.load(std::sync::atomic::Ordering::SeqCst);
    let first = run(&ids[0]);
    while started() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    // The second image does not wait in its place of the worker: its job comes back later, the later
    // the longer the image has waited.
    sqlx::query("UPDATE media.media SET ready_at = now() - interval '1 day' WHERE id = $1::uuid")
        .bind(&ids[1])
        .execute(e.t.db().pool())
        .await
        .unwrap();
    let second = run(&ids[1]).await.unwrap().unwrap();
    assert_eq!(second, VariantsOutcome::Deferred);
    assert_eq!(started(), 1, "two encodes at once");
    // The sweep adds no job for an image that waits.
    assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
    let deleted = uid(77);
    assert_eq!(
        run(&deleted.to_string()).await.unwrap().unwrap(),
        VariantsOutcome::Gone,
        "nothing to wait for"
    );
    let later = "SELECT count(*) FROM kit_jobs.jobs
                  WHERE kind = 'media.variants' AND run_at > now() + interval '4 minutes'";
    assert_eq!(e.count(later).await, 1);
    let tries: i32 =
        sqlx::query_scalar("SELECT variants_tries FROM media.media WHERE id = $1::uuid")
            .bind(&ids[1])
            .fetch_one(e.t.db().pool())
            .await
            .unwrap();
    assert_eq!(tries, 0, "waiting is no try");
    // Nor was its source loaded.
    let first_key = e.key_of(&ids[0]).await;
    assert_eq!(*e.store.gets.lock().unwrap(), [first_key]);
    go.send(()).unwrap();
    go.send(()).unwrap();
    // The slot is free once the aborted encode has ended. A run before that queues one more job.
    let mut waiting = 1;
    let last = loop {
        match run(&ids[1]).await.unwrap().unwrap() {
            VariantsOutcome::Deferred => {
                waiting += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            done => break done,
        }
    };
    assert_eq!(last, VariantsOutcome::Failed);
    assert_eq!(started(), 2);
    // A run that is put off just as the slot becomes free wakes one too.
    assert!(
        e.count(later).await < waiting,
        "the next one is due when one ends"
    );
}

#[tokio::test]
async fn an_image_that_cannot_be_encoded_is_failed_not_done() {
    let e = Env::new(Some(Arc::new(FakeTranscoder {
        width: 0,
        height: 0,
        out: vec![],
        result: Err(TranscodeError::Encode),
    })))
    .await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 10])
        .await;
    assert_eq!(
        e.state.make_variants(id.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Failed
    );
    assert_eq!(e.state_of(&id).await.as_deref(), Some("failed"));
}

// ------------------------------------------------------------------ the real encoder

#[tokio::test]
async fn real_avif_and_webp_files_come_out_of_a_real_upload() {
    let e = Env::new(Some(Arc::new(ImageCrateTranscoder))).await;
    let png = noisy_png(520, 100);
    // A CMS image: the default widths (product images get icon sizes).
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", png.clone())
        .await;
    let uuid: Uuid = id.parse().unwrap();
    let out = e.state.make_variants(uuid).await.unwrap();
    let VariantsOutcome::Done { kept } = out else {
        panic!("{out:?}");
    };
    assert!(kept >= 2, "{kept}");
    let key = e.key_of(&id).await;
    let base = key.strip_suffix(".png").unwrap();
    let avif = e
        .store
        .bytes(Visibility::Public, &format!("{base}_520w.avif"))
        .expect("full-size avif");
    assert_eq!(&avif[4..12], b"ftypavif");
    assert!(avif.len() < png.len());
    let small = e
        .store
        .bytes(Visibility::Public, &format!("{base}_480w.avif"))
        .expect("480 avif");
    assert!(small.len() < avif.len());
    let (_, v, _) = call(
        &e.anon(),
        "GET",
        &format!("/api/v1/public/media/{id}"),
        None,
    )
    .await;
    assert_eq!(
        (v["width"].as_u64(), v["height"].as_u64()),
        (Some(520), Some(100))
    );
    let widths: BTreeSet<u64> = v["variants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["width"].as_u64().unwrap())
        .collect();
    assert_eq!(widths, BTreeSet::from([480, 520]));
    // A file that only claims to be a PNG fails for good, without touching the others.
    let bad = e
        .upload(
            &e.editor(),
            "cms_image",
            "image/png",
            b"this is text".to_vec(),
        )
        .await;
    assert_eq!(
        e.state.make_variants(bad.parse().unwrap()).await.unwrap(),
        VariantsOutcome::Failed
    );
}

// ------------------------------------------------------------------ public endpoint

#[tokio::test]
async fn the_public_endpoint_serves_site_images_only_and_leaks_nothing_else() {
    let e = Env::new(Some(fake(vec![(VariantFormat::Avif, 1000, 5)]))).await;
    let editor = e.editor();
    let img = e
        .upload(&editor, "cms_image", "image/png", vec![1; 100])
        .await;
    e.state.make_variants(img.parse().unwrap()).await.unwrap();
    let (st, v, h) = call(
        &e.anon(),
        "GET",
        &format!("/api/v1/public/media/{img}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], img);
    assert_eq!(v["content_type"], "image/png");
    let key = e.key_of(&img).await;
    assert_eq!(v["url"], format!("https://cdn.example.test/{key}"));
    // Only these keys: no owner, filename, purpose or status.
    let keys: BTreeSet<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from(["id", "url", "content_type", "width", "height", "variants"])
    );
    assert!(!v.to_string().contains("secret-name") && !v.to_string().contains(&uid(3).to_string()));
    assert_eq!(
        h[header::CACHE_CONTROL],
        "public, max-age=60, stale-while-revalidate=300"
    );
    // ETag round trip.
    let tag = h[header::ETAG].to_str().unwrap().to_owned();
    let (st, _, _) = call_h(
        &e.anon(),
        "GET",
        &format!("/api/v1/public/media/{img}"),
        None,
        &[("if-none-match", &tag)],
    )
    .await;
    assert_eq!(st, StatusCode::NOT_MODIFIED);

    // Not served: avatar (public file, not site content), private attachment, unfinished
    // upload, unknown and malformed ids.
    let avatar = e
        .upload(&e.alice(), "avatar", "image/png", vec![1; 10])
        .await;
    let ticket = e
        .upload(&e.alice(), "ticket_attachment", "image/png", vec![1; 10])
        .await;
    let (_, pending, _) = call(
        &editor,
        "POST",
        "/api/v1/media/uploads",
        Some(json!({"purpose": "cms_image", "filename": "x.png", "content_type": "image/png", "size": 5})),
    )
    .await;
    let pending = pending["id"].as_str().unwrap().to_owned();
    for id in [
        avatar,
        ticket,
        pending,
        Uuid::from_u128(99).to_string(),
        "not-a-uuid".to_owned(),
    ] {
        let (st, v, _) = call(
            &e.anon(),
            "GET",
            &format!("/api/v1/public/media/{id}"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(code(&v), "not_found");
    }
}

#[tokio::test]
async fn the_public_endpoint_is_503_without_storage() {
    kit_http::i18n::register(mod_media::MESSAGES);
    let t = TestDb::new(&[&mod_media::MIGRATIONS]).await;
    let e = Env {
        state: Media::new(t.db().clone()),
        store: Arc::default(),
        t,
    };
    let (st, v, _) = call(
        &e.anon(),
        "GET",
        &format!("/api/v1/public/media/{}", Uuid::from_u128(1)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code(&v), "media_unavailable");
}

// ------------------------------------------------------------------ rebuild endpoint

#[tokio::test]
async fn rebuilding_needs_media_manage_and_replaces_the_renditions() {
    let e = Env::new(Some(fake(vec![(VariantFormat::Avif, 1000, 5)]))).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    e.state.make_variants(uuid).await.unwrap();
    let uri = format!("/api/v1/admin/media/{id}/variants");

    assert_eq!(
        call(&e.anon(), "POST", &uri, Some(json!({}))).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&e.editor(), "POST", &uri, Some(json!({}))).await.0,
        StatusCode::FORBIDDEN
    );
    let before = e.count(jobs_for("variants")).await;
    let (st, v, _) = call(&e.librarian(), "POST", &uri, Some(json!({}))).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["queued"], true);
    assert_eq!(e.count(jobs_for("variants")).await, before + 1);
    assert_eq!(
        e.state_of(&id).await,
        None,
        "state reset so the job runs again"
    );
    // Again right away: another job, not the finished one's key.
    let (st, _, _) = call(&e.librarian(), "POST", &uri, Some(json!({}))).await;
    assert_eq!(st, StatusCode::ACCEPTED);
    assert_eq!(e.count(jobs_for("variants")).await, before + 2);
    // Run it with different output: the stale rendition goes, the new ones come.
    let e2 = Env {
        state: e
            .state
            .clone()
            .with_transcoder(fake(vec![(VariantFormat::Webp, 500, 7)])),
        t: e.t,
        store: e.store.clone(),
    };
    let key = e2.key_of(&id).await;
    let base = key.strip_suffix(".png").unwrap().to_owned();
    assert_eq!(
        e2.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
    assert!(
        e2.store
            .has(Visibility::Public, &format!("{base}_500w.webp"))
    );
    assert!(
        !e2.store
            .has(Visibility::Public, &format!("{base}_1000w.avif"))
    );
    assert_eq!(e2.count("SELECT count(*) FROM media.variants").await, 1);
}

#[tokio::test]
async fn rebuild_refuses_what_gets_no_renditions() {
    let e = Env::new(Some(fake(vec![]))).await;
    let lib = e.librarian();
    let avatar = e
        .upload(&e.alice(), "avatar", "image/png", vec![1; 10])
        .await;
    let ticket = e
        .upload(&e.alice(), "ticket_attachment", "image/png", vec![1; 10])
        .await;
    let gif = e
        .upload(&e.editor(), "cms_image", "image/gif", vec![1; 10])
        .await;
    for id in [avatar, ticket, gif] {
        let (st, v, _) = call(
            &lib,
            "POST",
            &format!("/api/v1/admin/media/{id}/variants"),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        assert_eq!(code(&v), "media_variants_unavailable");
    }
    for id in [Uuid::from_u128(5).to_string(), "x".to_owned()] {
        let (st, _, _) = call(
            &lib,
            "POST",
            &format!("/api/v1/admin/media/{id}/variants"),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
    // No transcoder configured at all.
    let none = Env::new(None).await;
    let id = none
        .upload(&none.editor(), "cms_image", "image/png", vec![1; 10])
        .await;
    let (st, v, _) = call(
        &none.librarian(),
        "POST",
        &format!("/api/v1/admin/media/{id}/variants"),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(code(&v), "media_variants_unavailable");
}

// ------------------------------------------------------------------ sweep

#[tokio::test]
async fn the_sweep_queues_old_unprocessed_images_once() {
    let e = Env::new(Some(fake(vec![]))).await;
    let editor = e.editor();
    let old = e
        .upload(&editor, "cms_image", "image/png", vec![1; 10])
        .await;
    let fresh = e
        .upload(&editor, "cms_image", "image/png", vec![1; 10])
        .await;
    let ico = e
        .upload(&editor, "brand_image", "image/x-icon", vec![1; 10])
        .await;
    let done = e
        .upload(&editor, "cms_image", "image/png", vec![1; 10])
        .await;
    // The upload's own jobs are not what the sweep is about: forget them.
    kit_db::sqlx::query("DELETE FROM kit_jobs.jobs")
        .execute(e.t.db().pool())
        .await
        .unwrap();
    for id in [&old, &ico, &done] {
        kit_db::sqlx::query(
            "UPDATE media.media SET ready_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(Uuid::parse_str(id).unwrap())
        .execute(e.t.db().pool())
        .await
        .unwrap();
    }
    kit_db::sqlx::query("UPDATE media.media SET variants_state = 'done' WHERE id = $1")
        .bind(Uuid::parse_str(&done).unwrap())
        .execute(e.t.db().pool())
        .await
        .unwrap();
    assert_eq!(e.state.variants_sweep().await.unwrap(), 1);
    let queued: Vec<String> = kit_db::sqlx::query_scalar(
        "SELECT payload->>'media_id' FROM kit_jobs.jobs WHERE kind = 'media.variants'",
    )
    .fetch_all(e.t.db().pool())
    .await
    .unwrap();
    assert_eq!(queued, vec![old.clone()]);
    // The type that never gets renditions is marked so the sweep stops reading it.
    assert_eq!(e.state_of(&ico).await.as_deref(), Some("skipped"));
    assert_eq!(e.state_of(&fresh).await, None);
    // A second sweep adds no job while that one waits, and does not count it as queued.
    assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
    assert_eq!(e.count(jobs_for("variants")).await, 1);
}

#[tokio::test]
async fn a_finished_job_with_an_old_key_does_not_block_requeuing() {
    // Migration 0007 set product images back to NULL while their finished jobs
    // (key `media.variants:<id>`) were still in kit_jobs.jobs, and the sweep stalled.
    let e = Env::new(Some(fake(vec![]))).await;
    let id = e
        .upload(&e.editor(), "catalog_image", "image/png", vec![1; 10])
        .await;
    let uuid = Uuid::parse_str(&id).unwrap();
    let pool = e.t.db().pool();
    kit_db::sqlx::query("DELETE FROM kit_jobs.jobs")
        .execute(pool)
        .await
        .unwrap();
    kit_db::sqlx::query(
        "INSERT INTO kit_jobs.jobs (id, queue, kind, payload, run_at, max_attempts, dedupe_key, status)
         VALUES (gen_random_uuid(), 'default', 'media.variants', '{}', now(), 5, $1, 'done')",
    )
    .bind(format!("media.variants:{uuid}"))
    .execute(pool)
    .await
    .unwrap();
    // The v1 key (widths, no policy suffix) of the run before rendition policy v2.
    kit_db::sqlx::query(
        "INSERT INTO kit_jobs.jobs (id, queue, kind, payload, run_at, max_attempts, dedupe_key, status)
         VALUES (gen_random_uuid(), 'default', 'media.variants', '{}', now(), 5, $1, 'done')",
    )
    .bind(format!("media.variants:{uuid}:w128-256-512-1024"))
    .execute(pool)
    .await
    .unwrap();
    kit_db::sqlx::query(
        "UPDATE media.media SET ready_at = now() - interval '1 hour', variants_state = NULL
          WHERE id = $1",
    )
    .bind(uuid)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(e.state.variants_sweep().await.unwrap(), 1);
    let key: String = kit_db::sqlx::query_scalar(
        "SELECT dedupe_key FROM kit_jobs.jobs WHERE kind = 'media.variants' AND status <> 'done'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(key, format!("media.variants:{uuid}:w128-256-512-1024:v4"));
}

/// `n` ready images without renditions, ready since two days, the first one the longest.
async fn waiting_images(e: &Env, prefix: &str, n: i32, tries: i32) -> Vec<Uuid> {
    kit_db::sqlx::query_scalar(
        "INSERT INTO media.media (id, owner_id, purpose, visibility, object_key, content_type,
                                  filename, size, status, upload_expires_at, ready_at,
                                  variants_tries)
         SELECT gen_random_uuid(), $1, 'cms_image', 'public', $2 || g || '.png', 'image/png', 'a',
                1, 'ready', now(), now() - interval '2 days' + g * interval '1 second', $4
           FROM generate_series(1, $3) g
         RETURNING id",
    )
    .bind(uid(ALICE))
    .bind(prefix)
    .bind(n)
    .bind(tries)
    .fetch_all(e.t.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn images_whose_jobs_are_stuck_do_not_starve_the_sweep() {
    let e = Env::new(Some(fake(vec![]))).await;
    let pool = e.t.db().pool();
    // More than one sweep looks at, each with a dead job that holds the usual key.
    let stuck = waiting_images(&e, "stuck/", 120, 0).await;
    kit_db::sqlx::query(
        "INSERT INTO kit_jobs.jobs (id, kind, status, dedupe_key)
         SELECT gen_random_uuid(), 'media.variants', 'dead',
                'media.variants:' || id || ':w480-960-1600:' || $2
           FROM unnest($1::uuid[]) id",
    )
    .bind(&stuck)
    .bind(mod_media::RENDITION_POLICY)
    .execute(pool)
    .await
    .unwrap();
    let newer = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 10])
        .await;
    kit_db::sqlx::query("DELETE FROM kit_jobs.jobs WHERE payload->>'media_id' = $1")
        .bind(&newer)
        .execute(pool)
        .await
        .unwrap();
    kit_db::sqlx::query(
        "UPDATE media.media SET ready_at = now() - interval '1 hour' WHERE id = $1",
    )
    .bind(Uuid::parse_str(&newer).unwrap())
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
    assert_eq!(e.state.variants_sweep().await.unwrap(), 1);
    let queued: String = kit_db::sqlx::query_scalar(
        "SELECT payload->>'media_id' FROM kit_jobs.jobs WHERE status = 'queued'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(queued, newer);
    // An hour later the stuck ones get jobs of their own.
    kit_db::sqlx::query(
        "UPDATE media.media SET variants_checked_at = now() - interval '2 hours' WHERE id = ANY($1)",
    )
    .bind(&stuck)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(e.state.variants_sweep().await.unwrap(), 25);
}

#[tokio::test]
async fn an_image_gets_new_jobs_until_it_is_given_up() {
    let e = Env::new(Some(fake(vec![(VariantFormat::Avif, 480, 5)]))).await;
    let pool = e.t.db().pool();
    let id = e
        .upload(&e.editor(), "cms_image", "image/png", vec![1; 10])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    *e.store.fail_put.lock().unwrap() = true;
    let mut jobs = 0;
    while e.state_of(&id).await.is_none() {
        jobs += 1;
        assert!(jobs < 20, "never given up");
        for _ in 0..5 {
            assert!(e.state.make_variants(uuid).await.is_err());
        }
        kit_db::sqlx::query("UPDATE kit_jobs.jobs SET status = 'dead'")
            .execute(pool)
            .await
            .unwrap();
        // The job's own retries are left alone.
        assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
        kit_db::sqlx::query(
            "UPDATE media.media SET variants_checked_at = now() - interval '2 hours'",
        )
        .execute(pool)
        .await
        .unwrap();
        let queued = e.state.variants_sweep().await.unwrap();
        assert_eq!(queued == 1, e.state_of(&id).await.is_none());
    }
    assert_eq!(jobs, 5);
    assert_eq!(e.state_of(&id).await.as_deref(), Some("failed"));

    // The rebuild endpoint starts it over.
    *e.store.fail_put.lock().unwrap() = false;
    let uri = format!("/api/v1/admin/media/{id}/variants");
    let (st, _, _) = call(&e.librarian(), "POST", &uri, Some(json!({}))).await;
    assert_eq!(st, StatusCode::ACCEPTED);
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
}

#[tokio::test]
async fn an_image_missing_in_storage_is_final() {
    let e = Env::new(Some(fake(vec![]))).await;
    let id = waiting_images(&e, "lost/", 1, 0).await[0];
    assert_eq!(
        e.state.make_variants(id).await.unwrap(),
        VariantsOutcome::Gone
    );
    assert_eq!(e.state_of(&id.to_string()).await.as_deref(), Some("failed"));
}

// ------------------------------------------------------------------ lookup by URL

#[tokio::test]
async fn lookup_by_urls_returns_ready_public_objects_with_size_and_variants() {
    use ports::media::MediaLookupPort;
    let e = Env::new(Some(fake(vec![
        (VariantFormat::Avif, 480, 100),
        (VariantFormat::Webp, 480, 300),
    ])))
    .await;
    let editor = e.editor();
    let ready = e
        .upload(&editor, "catalog_image", "image/png", vec![9u8; 1000])
        .await;
    e.state.make_variants(ready.parse().unwrap()).await.unwrap();
    // Ready but not processed yet: no size, no renditions.
    let raw = e
        .upload(&editor, "catalog_image", "image/png", vec![9u8; 1000])
        .await;
    let private = e
        .upload(
            &e.alice(),
            "ticket_attachment",
            "image/png",
            vec![9u8; 1000],
        )
        .await;
    let deleted = e
        .upload(&editor, "catalog_image", "image/png", vec![9u8; 1000])
        .await;
    kit_db::sqlx::query("UPDATE media.media SET status = 'deleted' WHERE id = $1")
        .bind(Uuid::parse_str(&deleted).unwrap())
        .execute(e.t.db().pool())
        .await
        .unwrap();
    let (_, v, _) = call(
        &editor,
        "POST",
        "/api/v1/media/uploads",
        Some(
            json!({"purpose": "catalog_image", "filename": "p.png", "content_type": "image/png",
                    "size": 10}),
        ),
    )
    .await;
    let pending = v["id"].as_str().unwrap().to_owned();
    // A public file that is not site content.
    let avatar = e
        .upload(&e.alice(), "avatar", "image/png", vec![1; 10])
        .await;

    let mut urls = Vec::new();
    for id in [&ready, &raw, &private, &deleted, &pending, &avatar] {
        urls.push(format!("https://cdn.example.test/{}", e.key_of(id).await));
    }
    let external = "https://other.example.com/a.png".to_owned();
    let legacy = "/media/products/netflix.webp".to_owned();
    let with_query = format!("{}?v=1", urls[0]);
    let mut asked = vec![external.clone(), legacy.clone(), with_query.clone()];
    asked.extend(urls.iter().cloned());
    asked.push(urls[0].clone()); // duplicate

    let lookup = mod_media::MediaLookup::<Purpose>::new().with_config(config());
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    let found = lookup
        .public_media_by_urls(&mut conn, &asked)
        .await
        .unwrap();
    let mut keys: Vec<&String> = found.keys().collect();
    keys.sort();
    let mut want = vec![&urls[0], &urls[1]];
    want.sort();
    assert_eq!(keys, want, "{found:?}");

    let (id, m) = &found[&urls[0]];
    assert_eq!(id.to_string(), ready);
    assert_eq!(m.url, urls[0]);
    assert_eq!(m.content_type.as_deref(), Some("image/png"));
    assert_eq!((m.width, m.height), (Some(1000), Some(500)));
    let got: Vec<(&str, u32, i64)> = m
        .variants
        .iter()
        .map(|v| (v.format.as_str(), v.width, v.size))
        .collect();
    assert_eq!(got, vec![("avif", 480, 100), ("webp", 480, 300)]);
    let base = e.key_of(&ready).await;
    let base = base.strip_suffix(".png").unwrap();
    assert_eq!(
        m.variants[0].url,
        format!("https://cdn.example.test/{base}_480w.avif")
    );
    assert_eq!(m.variants[0].content_type, "image/avif");

    let (_, m) = &found[&urls[1]];
    assert_eq!((m.width, m.height), (None, None));
    assert!(m.variants.is_empty());

    // No storage configuration, or nothing asked: nothing found.
    let bare = mod_media::MediaLookup::<Purpose>::new();
    assert!(
        bare.public_media_by_urls(&mut conn, &asked)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        lookup
            .public_media_by_urls(&mut conn, &[])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_animated_image_loses_the_still_renditions_of_an_earlier_version() {
    let tc = fake(vec![(VariantFormat::Webp, 128, 10)]);
    let mut e = Env::new(Some(tc)).await;
    let id = e
        .upload(&e.editor(), "cms_image", "image/webp", vec![1; 100])
        .await;
    let uuid: Uuid = id.parse().unwrap();
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Done { kept: 1 }
    );
    let original = e.key_of(&id).await;
    assert_eq!(e.store.keys().len(), 2);

    // What the real transcoder answers for an animation.
    e.state = e.state.clone().with_transcoder(Arc::new(FakeTranscoder {
        width: 1,
        height: 1,
        out: Vec::new(),
        result: Err(TranscodeError::Unsupported),
    }));
    sqlx::query("UPDATE media.media SET variants_state = NULL")
        .execute(e.t.db().pool())
        .await
        .unwrap();
    assert_eq!(
        e.state.make_variants(uuid).await.unwrap(),
        VariantsOutcome::Skipped
    );
    assert_eq!(e.state_of(&id).await.as_deref(), Some("skipped"));
    assert_eq!(e.count("SELECT count(*) FROM media.variants").await, 0);
    assert_eq!(e.store.keys().into_iter().collect::<Vec<_>>(), [original]);
}

/// During a rolling deploy the older version meets purposes it does not know.
#[tokio::test]
async fn the_sweep_leaves_images_of_an_unknown_purpose_to_others() {
    let e = Env::new(Some(fake(vec![]))).await;
    let id = waiting_images(&e, "new", 1, 0).await[0].to_string();
    sqlx::query("UPDATE media.media SET purpose = 'from_the_next_version'")
        .execute(e.t.db().pool())
        .await
        .unwrap();
    assert_eq!(e.state.variants_sweep().await.unwrap(), 0);
    assert_eq!(e.state_of(&id).await, None);
}
