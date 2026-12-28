//! Deleting files that no record needs, against records that are being written.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::response::IntoResponse;
use kit_db::{Uuid, sqlx, testing::TestDb};
use kit_files::{MemoryStore, body_of};
use kit_http::ApiError;
use mod_media::{Candidate, FileError, MAX_DELETION, MediaLookup, MediaPurpose, NewFile};
use ports::account::AccountDataPort;
use ports::media::{MediaHolder, MediaLookupPort, MediaReferencePort};
use ports::{PgConnection, PortError};

#[path = "support/purpose.rs"]
mod purpose;
use purpose::Purpose;

type Media = mod_media::Media<Purpose>;

const PERSON: Uuid = Uuid::from_u128(1);
const TEAM: Uuid = Uuid::from_u128(2);
const TALK: Uuid = Uuid::from_u128(3);
const OTHER_TALK: Uuid = Uuid::from_u128(4);

/// Messages of an app: each holds a file for its conversation, or for good.
struct Messages;

#[async_trait]
impl MediaReferencePort for Messages {
    async fn holders(
        &self,
        conn: &mut PgConnection,
        media_ids: &[Uuid],
    ) -> Result<Vec<MediaHolder>, PortError> {
        let rows: Vec<(Uuid, Option<Uuid>)> =
            sqlx::query_as("SELECT media_id, talk FROM public.messages WHERE media_id = ANY($1)")
                .bind(media_ids)
                .fetch_all(conn)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(media_id, group)| MediaHolder { media_id, group })
            .collect())
    }
}

struct Env {
    t: TestDb,
    media: Media,
    store: Arc<MemoryStore>,
}

impl Env {
    async fn new() -> Env {
        let t = TestDb::new(&[&mod_media::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let store = Arc::new(MemoryStore::default());
        let media = Media::new(t.db().clone())
            .with_files(store.clone())
            .with_references(Arc::new(Messages));
        let e = Env { t, media, store };
        e.run("CREATE TABLE public.messages (media_id uuid NOT NULL, talk uuid)")
            .await;
        e
    }

    async fn run(&self, sql: &'static str) {
        sqlx::raw_sql(sql)
            .execute(self.t.db().pool())
            .await
            .unwrap();
    }

    /// A file of ten bytes, uploaded an hour ago.
    async fn file(&self) -> Uuid {
        let id = self.fresh_file().await;
        sqlx::query(
            "UPDATE media.media SET ready_at = now() - interval '1 hour',
                    created_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(id)
        .execute(self.t.db().pool())
        .await
        .unwrap();
        id
    }

    async fn fresh_file(&self) -> Uuid {
        let new =
            NewFile::new(PERSON, Purpose::TicketAttachment, "a.png", "image/png").quota_owner(TEAM);
        let body = body_of(b"\x89PNG\r\n\x1a\n01".to_vec());
        self.media.put_file(new, body).await.unwrap().id
    }

    async fn message(&self, media_id: Uuid, talk: Option<Uuid>) {
        let mut conn = self.t.db().pool().acquire().await.unwrap();
        write_message(&mut conn, media_id, talk).await;
    }

    async fn delete(&self, candidates: &[Candidate]) -> mod_media::Unused {
        let mut tx = self.t.db().pool().begin().await.unwrap();
        let done = self
            .media
            .delete_unused(&mut tx, candidates, Some(PERSON))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        done
    }

    async fn is_there(&self, id: Uuid) -> bool {
        self.media.file(id).await.unwrap().is_some()
    }

    /// Waits until a statement in the database waits for a lock.
    async fn until_one_waits(&self) {
        for _ in 0..500 {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(self.t.db().pool())
            .await
            .unwrap();
            if waits {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("nothing waits");
    }
}

async fn write_message(conn: &mut PgConnection, media_id: Uuid, talk: Option<Uuid>) {
    sqlx::query("INSERT INTO public.messages (media_id, talk) VALUES ($1, $2)")
        .bind(media_id)
        .bind(talk)
        .execute(conn)
        .await
        .unwrap();
}

fn in_talk(id: Uuid) -> Candidate {
    Candidate {
        id,
        group: Some(TALK),
    }
}

#[tokio::test]
async fn only_files_that_nothing_else_holds_are_deleted() {
    let e = Env::new().await;
    let (mine, shared, forever, unheld, fresh, gone) = (
        e.file().await,
        e.file().await,
        e.file().await,
        e.file().await,
        e.fresh_file().await,
        e.file().await,
    );
    e.message(mine, Some(TALK)).await;
    e.message(mine, Some(TALK)).await;
    e.message(shared, Some(TALK)).await;
    e.message(shared, Some(OTHER_TALK)).await;
    e.message(forever, None).await;
    assert_eq!(e.delete(&[in_talk(gone)]).await.ids, [gone]);

    let all = [mine, shared, forever, unheld, fresh, gone].map(in_talk);
    let done = e.delete(&all).await;
    let mut ids = done.ids.clone();
    ids.sort_unstable();
    let mut expected = [mine, unheld];
    expected.sort_unstable();
    assert_eq!(ids, expected);
    assert_eq!((done.bytes, done.kept), (20, 4));
    for (id, there) in [
        (mine, false),
        (shared, true),
        (forever, true),
        (unheld, false),
        (fresh, true),
    ] {
        assert_eq!(e.is_there(id).await, there);
    }

    // Files and quota follow with the jobs.
    let used = async || {
        let mut conn = e.t.db().pool().acquire().await.unwrap();
        e.media.usage(&mut conn, TEAM).await.unwrap().used_bytes
    };
    assert_eq!((e.store.count(), used().await), (6, 60));
    let jobs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT (payload->>'media_id')::uuid FROM kit_jobs.jobs WHERE kind = 'media.purge'",
    )
    .fetch_all(e.t.db().pool())
    .await
    .unwrap();
    assert_eq!(jobs.len(), 3);
    for id in jobs {
        assert!(e.media.purge(id).await.unwrap());
    }
    assert_eq!((e.store.count(), used().await), (3, 30));
}

#[tokio::test]
async fn a_candidate_without_a_group_goes_only_if_nothing_holds_it() {
    let e = Env::new().await;
    let (held, unheld, twice) = (e.file().await, e.file().await, e.file().await);
    e.message(held, Some(TALK)).await;
    e.message(twice, Some(TALK)).await;
    let candidates = [
        Candidate {
            id: held,
            group: None,
        },
        Candidate {
            id: unheld,
            group: None,
        },
        // Asked for by two groups, so neither may take it from the other.
        in_talk(twice),
        Candidate {
            id: twice,
            group: Some(OTHER_TALK),
        },
        in_talk(twice),
    ];
    let done = e.delete(&candidates).await;
    assert_eq!((done.ids, done.kept), (vec![unheld], 2));
    let nothing = e.delete(&[]).await;
    assert_eq!((nothing.ids.len(), nothing.kept), (0, 0));
}

#[tokio::test]
async fn what_is_beyond_the_limit_stays() {
    let e = Env::new().await;
    let last = e.file().await;
    let mut candidates: Vec<_> = (0..MAX_DELETION as u128)
        .map(|n| in_talk(Uuid::from_u128(1000 + n)))
        .collect();
    candidates.push(in_talk(last));
    let done = e.delete(&candidates).await;
    assert_eq!((done.ids.len(), done.kept), (0, MAX_DELETION + 1));
    assert!(e.is_there(last).await);
}

#[tokio::test]
async fn a_record_that_claims_a_file_first_keeps_it() {
    for with_the_port in [false, true] {
        let e = Env::new().await;
        let id = e.file().await;
        let mut writer = e.t.db().pool().begin().await.unwrap();
        if with_the_port {
            let purpose = Purpose::TicketAttachment.as_str();
            let found = MediaLookup::<Purpose>::new()
                .attachable(&mut writer, PERSON, purpose, &[id])
                .await;
            assert_eq!(found.unwrap(), [id]);
        } else {
            e.media.claim(&mut writer, &[id, id]).await.unwrap();
        }
        // The deletion begins before the message is there and must still see it.
        let write = async {
            e.until_one_waits().await;
            write_message(&mut writer, id, Some(OTHER_TALK)).await;
            writer.commit().await.unwrap();
        };
        let candidates = [in_talk(id)];
        let (done, ()) = tokio::join!(e.delete(&candidates), write);
        assert_eq!((done.ids.len(), done.kept), (0, 1));
        assert!(e.is_there(id).await);
    }
}

#[tokio::test]
async fn a_record_that_comes_after_the_deletion_is_refused() {
    let e = Env::new().await;
    let (id, other) = (e.file().await, e.file().await);
    let mut deleter = e.t.db().pool().begin().await.unwrap();
    let done = e
        .media
        .delete_unused(&mut deleter, &[in_talk(id)], None)
        .await
        .unwrap();
    assert_eq!(done.ids, [id]);
    let finish = async {
        e.until_one_waits().await;
        deleter.commit().await.unwrap();
    };
    let claim = async {
        let mut writer = e.t.db().pool().begin().await.unwrap();
        e.media.claim(&mut writer, &[other, id]).await.unwrap_err()
    };
    let (refused, ()) = tokio::join!(claim, finish);
    assert!(matches!(refused, FileError::Removed), "{refused:?}");
}

#[tokio::test]
async fn files_of_an_account_that_is_erased_are_locked_in_the_same_order() {
    let e = Env::new().await;
    let mut ids = [e.file().await, e.file().await];
    ids.sort_unstable();
    // So that the rows lie in the other order in the table.
    sqlx::query("UPDATE media.media SET width = 1 WHERE id = $1")
        .bind(ids[0])
        .execute(e.t.db().pool())
        .await
        .unwrap();
    let mut claim = e.t.db().pool().begin().await.unwrap();
    e.media.claim(&mut claim, &ids[..1]).await.unwrap();
    let erase = async {
        let mut tx = e.t.db().pool().begin().await.unwrap();
        mod_media::AccountDataService::<Purpose>::new()
            .anonymise(&mut tx, PERSON)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    let second = async {
        e.until_one_waits().await;
        // Would wait for ever if the erasure had it already.
        e.media.claim(&mut claim, &ids[1..]).await.unwrap();
        claim.commit().await.unwrap();
    };
    tokio::join!(erase, second);
}

#[tokio::test]
async fn a_file_in_a_store_that_the_host_does_not_have_stays() {
    let e = Env::new().await;
    let id = e.file().await;
    e.run("UPDATE media.media SET backend = 'object'").await;
    let done = e.delete(&[in_talk(id)]).await;
    assert_eq!((done.ids.len(), done.kept), (0, 1));
}

#[tokio::test]
async fn a_preview_is_confirmed_once_by_the_person_it_was_shown_to() {
    let e = Env::new().await;
    let (free, held) = (e.file().await, e.file().await);
    e.message(held, None).await;
    let candidates = [in_talk(free), in_talk(held)];
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    let conn = &mut *conn;
    let old = e
        .media
        .preview_deletion(conn, PERSON, &candidates)
        .await
        .unwrap();
    let shown = e
        .media
        .preview_deletion(conn, PERSON, &candidates)
        .await
        .unwrap();
    assert_eq!((&shown.unused.ids, shown.unused.kept), (&vec![free], 1));
    assert_eq!(shown.unused.bytes, 10);
    assert!(e.is_there(free).await, "nothing is deleted yet");

    let take = async |conn: &mut PgConnection, person, token| {
        e.media.take_preview(conn, person, token).await.unwrap()
    };
    assert_eq!(take(conn, PERSON, old.token).await, None, "replaced");
    assert_eq!(take(conn, TEAM, shown.token).await, None, "not theirs");
    assert_eq!(take(conn, PERSON, shown.token).await, Some(vec![free]));
    assert_eq!(take(conn, PERSON, shown.token).await, None, "used");

    let late = e
        .media
        .preview_deletion(conn, PERSON, &candidates)
        .await
        .unwrap();
    e.run("UPDATE media.delete_previews SET expires_at = now() - interval '1 second'")
        .await;
    assert_eq!(take(conn, PERSON, late.token).await, None, "too old");
    e.media.cleanup_pending().await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM media.delete_previews")
        .fetch_one(conn)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn nothing_is_deleted_when_the_records_cannot_be_asked() {
    let e = Env::new().await;
    let id = e.file().await;
    let mut conn = e.t.db().pool().acquire().await.unwrap();
    let deaf = Media::new(e.t.db().clone());
    let refused = deaf
        .delete_unused(&mut conn, &[in_talk(id)], None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FileError::NoReferences), "{refused:?}");
    e.run("DROP TABLE public.messages").await;
    let refused = e
        .media
        .delete_unused(&mut conn, &[in_talk(id)], None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FileError::Port(_)), "{refused:?}");
    assert_eq!(ApiError::from(refused).into_response().status(), 500);
    assert!(e.is_there(id).await);
}
