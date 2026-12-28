//! Files that the server stores itself, and quotas for them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use futures_util::{StreamExt, stream};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, sqlx, testing::TestDb};
use kit_files::{
    ByteRange, ByteStream, FileBody, FileKey, FileStore, MemoryStore, StoreError, Stored, body_of,
    download,
};
use kit_http::ApiError;
use mod_media::{FileError, FileInfo, NewFile};
use serde_json::Value;
use tower::ServiceExt;

#[path = "support/purpose.rs"]
mod purpose;
use purpose::Purpose;

type Media = mod_media::Media<Purpose>;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n0123456789";

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// A store in memory that can be told to fail.
#[derive(Default)]
struct Store {
    files: MemoryStore,
    /// `put` stores the file and then says that it failed.
    lost_answer: AtomicBool,
    stuck: AtomicBool,
    tidied: AtomicBool,
}

fn down() -> StoreError {
    StoreError::Backend(io::Error::other("down"))
}

#[async_trait]
impl FileStore for Store {
    async fn put(&self, key: &FileKey, body: ByteStream, max: u64) -> Result<Stored, StoreError> {
        let stored = self.files.put(key, body, max).await?;
        if self.lost_answer.load(Ordering::SeqCst) {
            return Err(down());
        }
        Ok(stored)
    }
    async fn get(
        &self,
        key: &FileKey,
        range: Option<ByteRange>,
    ) -> Result<Option<FileBody>, StoreError> {
        self.files.get(key, range).await
    }
    async fn size(&self, key: &FileKey) -> Result<Option<u64>, StoreError> {
        self.files.size(key).await
    }
    async fn delete(&self, key: &FileKey) -> Result<(), StoreError> {
        if self.stuck.load(Ordering::SeqCst) {
            return Err(down());
        }
        self.files.delete(key).await
    }
    async fn remove_leftovers(&self, older_than: Duration) -> Result<u64, StoreError> {
        assert_eq!(older_than, Duration::from_secs(24 * 3600));
        self.tidied.store(true, Ordering::SeqCst);
        Err(down())
    }
}

struct Env {
    t: TestDb,
    media: Media,
    store: Arc<Store>,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_media::MESSAGES);
        let t = TestDb::new(&[&mod_media::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let store = Arc::new(Store::default());
        let media = Media::new(t.db().clone()).with_files(store.clone());
        Env { t, media, store }
    }

    async fn put(
        &self,
        new: NewFile<Purpose>,
        size: usize,
    ) -> Result<FileInfo<Purpose>, FileError> {
        self.media.put_file(new, body_of(png(size))).await
    }

    async fn used(&self, owner: Uuid) -> u64 {
        let mut conn = self.t.db().pool().acquire().await.unwrap();
        self.media.usage(&mut conn, owner).await.unwrap().used_bytes
    }

    async fn limit(&self, owner: Uuid, bytes: Option<u64>) {
        let mut conn = self.t.db().pool().acquire().await.unwrap();
        self.media.set_quota(&mut conn, owner, bytes).await.unwrap();
    }

    async fn run(&self, sql: &'static str) {
        sqlx::raw_sql(sql)
            .execute(self.t.db().pool())
            .await
            .unwrap();
    }

    async fn statuses(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM media.media ORDER BY created_at, id")
            .fetch_all(self.t.db().pool())
            .await
            .unwrap()
    }

    async fn call(
        &self,
        user: u128,
        perms: &[&str],
        method: &str,
        uri: &str,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(Principal {
            user_id: Some(uid(user).to_string()),
            permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        });
        let router = Api::<Media>::new()
            .module(mod_media::routes::<_, Purpose>())
            .router()
            .with_state(self.media.clone());
        let answer = router.oneshot(req).await.unwrap();
        let status = answer.status();
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }
}

/// `size` bytes that begin like a PNG.
fn png(size: usize) -> Vec<u8> {
    let mut bytes = PNG.to_vec();
    bytes.resize(size, 7);
    bytes
}

fn ticket(filename: &str, content_type: &str) -> NewFile<Purpose> {
    NewFile::new(uid(1), Purpose::TicketAttachment, filename, content_type)
}

fn of_team(team: Uuid) -> NewFile<Purpose> {
    ticket("a.png", "image/png").quota_owner(team)
}

#[tokio::test]
async fn a_stored_file_is_read_back_whole_or_in_part() {
    let e = Env::new().await;
    // In small pieces, more than are looked at to find the type.
    let bytes = png(5000);
    let pieces: Vec<_> = bytes.chunks(7).map(|c| Ok(c.to_vec().into())).collect();
    let stored = e
        .media
        .put_file(
            ticket("../کارت.png", "Image/PNG; x=y"),
            Box::pin(stream::iter(pieces)),
        )
        .await
        .unwrap();
    let file = e.media.file(stored.id).await.unwrap().unwrap();
    assert_eq!((file.size, file.owner), (5000, uid(1)));
    assert_eq!(file.filename, ".._کارت.png");
    assert_eq!(file.content_type, "image/png");
    assert_eq!(file.purpose, Purpose::TicketAttachment);
    assert_eq!(file.sha256, stored.sha256);
    assert_eq!(file.created_at, stored.created_at);

    let whole = e.media.read_file(&file, None).await.unwrap().unwrap();
    assert_eq!(whole.read(9999).await.unwrap(), bytes);
    let answer = download(&file.as_download(), Some("bytes=1-3"));
    assert_eq!(answer.status, 206);
    let part = e.media.read_file(&file, answer.range).await.unwrap();
    assert_eq!(part.unwrap().read(9).await.unwrap(), "PNG");
    // Neither shows the name.
    assert!(!format!("{file:?}{:?}", ticket("secret", "image/png")).contains("secret"));
    assert!(!format!("{file:?}").contains("کارت"));
    assert!(e.media.file(uid(9)).await.unwrap().is_none());
}

#[tokio::test]
async fn a_refused_file_leaves_nothing() {
    let e = Env::new().await;
    let png_name = || ticket("a.png", "image/png");
    let broken = || -> ByteStream {
        Box::pin(stream::iter([
            Ok(png(2000).into()),
            Err(io::Error::other("gone")),
        ]))
    };
    let early: ByteStream = Box::pin(stream::iter([Err(io::Error::other("gone"))]));
    let public = NewFile::new(uid(1), Purpose::CmsImage, "a.png", "image/png");
    let cases = [
        (ticket("a.svg", "image/svg+xml"), body_of(png(20)), 422),
        (png_name(), body_of("<html>"), 422),
        (png_name(), body_of(""), 422),
        (png_name().max_bytes(19), body_of(png(20)), 413),
        (png_name(), body_of(png(10 * 1024 * 1024 + 1)), 413),
        (png_name(), broken(), 400),
        (png_name(), early, 400),
        (public, body_of(png(20)), 500),
    ];
    for (new, body, status) in cases {
        let what = format!("{new:?}");
        let refused = e.media.put_file(new, body).await.unwrap_err();
        let answer = ApiError::from(refused).into_response();
        assert_eq!(answer.status(), status, "{what}");
    }
    assert!(e.statuses().await.is_empty());
    assert_eq!(e.store.files.count(), 0);
    // The limit itself is allowed.
    e.media
        .put_file(png_name().max_bytes(20), body_of(png(20)))
        .await
        .unwrap();
}

#[tokio::test]
async fn of_two_files_at_once_only_what_fits_the_quota_is_kept() {
    let e = Env::new().await;
    let team = uid(50);
    e.limit(team, Some(10_000)).await;
    // Both are under way before either is counted.
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let body = || -> ByteStream {
        let gate = gate.clone();
        let last = stream::once(async move {
            gate.wait().await;
            Ok(vec![7; 4000].into())
        });
        Box::pin(stream::iter([Ok(png(2000).into())]).chain(last))
    };
    let (a, b) = tokio::join!(
        e.media.put_file(of_team(team), body()),
        e.media.put_file(of_team(team), body())
    );
    let refused = match (a, b) {
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => e,
        other => panic!("{other:?}"),
    };
    assert!(matches!(refused, FileError::QuotaExceeded), "{refused:?}");
    assert_eq!(e.used(team).await, 6000);
    assert_eq!(e.store.files.count(), 1);
    assert_eq!(e.statuses().await, ["ready"]);

    // What cannot fit is broken off; the last byte can be used, and then nothing is read any more.
    let refused = e.put(of_team(team), 4001).await.unwrap_err();
    assert!(matches!(refused, FileError::QuotaExceeded), "{refused:?}");
    e.put(of_team(team), 4000).await.unwrap();
    let unread: ByteStream = Box::pin(stream::once(async { panic!("was read") }));
    let refused = e.media.put_file(of_team(team), unread).await.unwrap_err();
    assert!(matches!(refused, FileError::QuotaExceeded), "{refused:?}");
    assert_eq!(
        ApiError::from(refused).into_response().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(e.used(team).await, 10_000);
    // Others have no limit, and no quota owner means that nothing is counted.
    e.put(of_team(uid(51)), 4000).await.unwrap();
    e.put(ticket("a.png", "image/png"), 4000).await.unwrap();
    assert_eq!(e.used(uid(51)).await, 4000);
    assert_eq!(e.used(uid(1)).await, 0);
    e.limit(team, None).await;
    e.put(of_team(team), 4000).await.unwrap();
}

#[tokio::test]
async fn bytes_are_given_back_once_and_only_after_the_file_is_gone() {
    let e = Env::new().await;
    let team = uid(50);
    let file = e.put(of_team(team), 100).await.unwrap();
    e.put(of_team(team), 30).await.unwrap();
    let uri = format!("/api/v1/admin/media/{}", file.id);
    let (status, _) = e.call(5, &["media.manage"], "DELETE", &uri).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(e.media.file(file.id).await.unwrap().is_none());

    e.store.stuck.store(true, Ordering::SeqCst);
    assert!(e.media.purge(file.id).await.is_err());
    assert_eq!(e.used(team).await, 130);
    e.store.stuck.store(false, Ordering::SeqCst);
    let (a, b) = tokio::join!(e.media.purge(file.id), e.media.purge(file.id));
    assert!(a.unwrap() | b.unwrap());
    assert_eq!(e.used(team).await, 30);
    assert_eq!(e.store.files.count(), 1);
    // Nothing can write it again, so there is no second purge.
    e.run(
        "UPDATE media.media SET purge_due_at = now() - interval '1 day' WHERE status = 'deleted'",
    )
    .await;
    assert!(!e.media.purge(file.id).await.unwrap());
    // Whoever looked it up before finds it gone.
    assert!(e.media.read_file(&file, None).await.unwrap().is_none());
}

#[tokio::test]
async fn a_file_deleted_while_it_arrives_is_not_kept() {
    let e = Env::new().await;
    let pool = e.t.db().pool().clone();
    let last = stream::once(async move {
        sqlx::query("UPDATE media.media SET status = 'deleted', deleted_at = now()")
            .execute(&pool)
            .await
            .unwrap();
        Ok("end".into())
    });
    let body = stream::iter([Ok(png(2000).into())]).chain(last);
    let refused = e
        .media
        .put_file(of_team(uid(50)), Box::pin(body))
        .await
        .unwrap_err();
    assert!(matches!(refused, FileError::Removed), "{refused:?}");
    assert_eq!(e.store.files.count(), 0);
    assert_eq!(e.used(uid(50)).await, 0);
    assert_eq!(e.statuses().await, ["deleted"]);
}

#[tokio::test]
async fn what_a_failure_leaves_behind_is_cleaned_up() {
    let e = Env::new().await;
    let purge_all = async || {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT (payload->>'media_id')::uuid FROM kit_jobs.jobs WHERE kind = 'media.purge'",
        )
        .fetch_all(e.t.db().pool())
        .await
        .unwrap();
        for id in ids {
            e.media.purge(id).await.unwrap();
        }
    };
    // The store has the file but could not say so.
    e.store.lost_answer.store(true, Ordering::SeqCst);
    let failed = e.put(of_team(uid(50)), 100).await.unwrap_err();
    assert!(matches!(failed, FileError::Store(_)), "{failed:?}");
    e.store.lost_answer.store(false, Ordering::SeqCst);
    assert_eq!(e.store.files.count(), 1);
    purge_all().await;
    assert_eq!(e.store.files.count(), 0);

    // The database fails when the file is counted.
    e.run(
        "CREATE FUNCTION media.fail() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE 'no'; END $$;
         CREATE TRIGGER fail BEFORE INSERT ON media.quotas FOR EACH ROW EXECUTE FUNCTION media.fail();",
    )
    .await;
    let failed = e.put(of_team(uid(50)), 100).await.unwrap_err();
    assert!(matches!(failed, FileError::Database(_)), "{failed:?}");
    e.run("DROP TRIGGER fail ON media.quotas").await;
    purge_all().await;
    assert_eq!(e.store.files.count(), 0);
    assert_eq!(e.used(uid(50)).await, 0);

    // A refused file that cannot be removed at once.
    e.limit(uid(50), Some(150)).await;
    e.store.stuck.store(true, Ordering::SeqCst);
    let pool = e.t.db().pool().clone();
    let last = stream::once(async move {
        sqlx::query("UPDATE media.quotas SET used_bytes = 100")
            .execute(&pool)
            .await
            .unwrap();
        Ok("end".into())
    });
    let body = stream::iter([Ok(png(100).into())]).chain(last);
    let new = of_team(uid(50));
    let refused = e.media.put_file(new, Box::pin(body)).await.unwrap_err();
    assert!(matches!(refused, FileError::QuotaExceeded), "{refused:?}");
    assert_eq!(e.store.files.count(), 1);
    e.store.stuck.store(false, Ordering::SeqCst);
    purge_all().await;
    assert_eq!(e.store.files.count(), 0);
    assert_eq!(e.used(uid(50)).await, 100, "it was never counted");
    assert!(e.statuses().await.iter().all(|s| s == "deleted"));
}

#[tokio::test]
async fn an_upload_that_was_dropped_is_cleaned_up_after_a_day() {
    let e = Env::new().await;
    let endless = stream::iter([Ok(png(2000).into())]).chain(stream::pending());
    let put = e
        .media
        .put_file(ticket("a.png", "image/png"), Box::pin(endless));
    let arrives = async {
        while e.statuses().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        done = put => panic!("{done:?}"),
        () = arrives => {}
    }
    assert_eq!(e.statuses().await, ["pending"]);
    let id: Uuid = sqlx::query_scalar("SELECT id FROM media.media")
        .fetch_one(e.t.db().pool())
        .await
        .unwrap();
    assert!(e.media.file(id).await.unwrap().is_none());
    assert_eq!(e.media.cleanup_pending().await.unwrap(), 0);
    e.run("UPDATE media.media SET created_at = created_at - interval '25 hours'")
        .await;
    assert_eq!(e.media.cleanup_pending().await.unwrap(), 1);
    assert_eq!(e.statuses().await, ["deleted"]);
    assert!(e.store.tidied.load(Ordering::SeqCst));
}

#[tokio::test]
async fn the_routes_show_a_server_file_without_a_url() {
    let e = Env::new().await;
    let file = e.put(ticket("a.png", "image/png"), 100).await.unwrap();
    let uri = format!("/api/v1/media/{}", file.id);
    let (status, view) = e.call(1, &[], "GET", &uri).await;
    assert_eq!((status, &view["url"]), (StatusCode::OK, &Value::Null));
    assert_eq!(view["size"], 100);
    let (status, _) = e.call(2, &[], "GET", &uri).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = e.call(2, &["tickets.view"], "GET", &uri).await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = e
        .call(5, &["media.manage"], "GET", "/api/v1/admin/media")
        .await;
    assert_eq!(list["results"][0]["url"], Value::Null);
    assert_eq!(list["count"], 1);
    // Browsers still cannot upload here.
    let (status, _) = e.call(1, &[], "POST", &format!("{uri}/complete")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_host_leaves_the_files_of_a_store_it_does_not_have_alone() {
    let e = Env::new().await;
    // As many as end a run of the clean-up when they fail, all older than the server's own file.
    e.run(
        "INSERT INTO media.media (id, owner_id, purpose, visibility, object_key, content_type,
                                  filename, size, status, upload_expires_at, created_at, deleted_at)
         SELECT gen_random_uuid(), gen_random_uuid(), 'avatar', 'public', 'k' || g, 'image/png', '',
                1, 'deleted', now() - interval '9 days', now() - interval '9 days',
                now() - interval '9 days'
           FROM generate_series(1, 6) g;
         INSERT INTO media.media (id, owner_id, purpose, visibility, object_key, content_type,
                                  filename, size, status, upload_expires_at)
         VALUES ('00000000-0000-0000-0000-000000000077', gen_random_uuid(), 'avatar', 'public',
                 'live', 'image/png', '', 1, 'ready', now())",
    )
    .await;
    let file = e.put(ticket("a.png", "image/png"), 100).await.unwrap();
    let librarian = ["media.manage"];
    let uri = format!("/api/v1/admin/media/{}", file.id);
    let (status, _) = e.call(5, &librarian, "DELETE", &uri).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    e.run("UPDATE media.media SET purge_due_at = now() WHERE purge_due_at IS NOT NULL")
        .await;
    e.media.cleanup_pending().await.unwrap();
    assert_eq!(e.store.files.count(), 0);
    let untouched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM media.media
          WHERE backend = 'object' AND purged_at IS NULL AND purge_due_at IS NULL",
    )
    .fetch_one(e.t.db().pool())
    .await
    .unwrap();
    assert_eq!(untouched, 7);
    // Deleting one would leave its object behind.
    let uri = format!("/api/v1/admin/media/{}", uid(0x77));
    let (status, _) = e.call(5, &librarian, "DELETE", &uri).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let without = Media::new(e.t.db().clone());
    let refused = without
        .put_file(ticket("a.png", "image/png"), body_of(png(20)))
        .await
        .unwrap_err();
    assert!(matches!(refused, FileError::NotConfigured), "{refused:?}");
}

#[test]
fn errors_tell_the_cause_but_no_values() {
    let full = StoreError::Backend(io::Error::from_raw_os_error(28));
    assert!(FileError::Store(full).to_string().contains("space"));
    let named = StoreError::Backend(io::Error::other("cannot write a/secret.png"));
    let named = FileError::Store(named);
    assert!(!format!("{named} {named:?}").contains("secret"));
}

#[test]
fn every_error_code_has_its_texts() {
    let codes: Vec<&str> = mod_media::MESSAGES.iter().map(|m| m.code).collect();
    for code in [
        "media_empty",
        "media_too_large",
        "media_type_mismatch",
        "upload_quota_exceeded",
        "upload_interrupted",
        "file_removed",
    ] {
        assert!(codes.contains(&code), "{code}");
    }
}
