#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! `SqlSource` against a real table: the filters agree with the rows, and neither the actor list
//! nor a filtered page reads the whole table.

use std::sync::Arc;

use async_trait::async_trait;
use kit_db::{sqlx, testing::TestDb};
use ports::activity::{ActivityCount, AuditActivity, StaffActivityPort, metric};
use ports::audit::{
    AuditCursor, AuditEntry, AuditFilter, AuditSource, MAX_ENTRIES, SqlSource, run_all,
};
use ports::{PgConnection, PortError, Uuid};

static SOURCE: SqlSource = SqlSource {
    source: "trail",
    inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'trail.' || action AS action, 'thing' AS object_kind, object_id, '{}'::jsonb AS meta FROM trail",
    summarize: |_, _| String::new(),
    kinds: &["thing"],
};

const ROWS: i64 = 20_000;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Rows 1..=20,000, one second apart; actors 1 to 4 and, on every fifth row, nobody.
async fn trail() -> TestDb {
    let db = TestDb::new(&[]).await;
    for sql in [
        "CREATE TABLE trail (id uuid PRIMARY KEY, created_at timestamptz NOT NULL, actor_id uuid,
                             action text NOT NULL, object_id uuid NOT NULL)",
        "INSERT INTO trail
         SELECT lpad(to_hex(n), 32, '0')::uuid, '2026-01-01Z'::timestamptz + n * interval '1 s',
                CASE WHEN n % 5 > 0 THEN lpad(to_hex(n % 5), 32, '0')::uuid END,
                CASE WHEN n % 2 = 0 THEN 'edit' ELSE 'add' END, lpad(to_hex(n), 32, '0')::uuid
           FROM generate_series(1, 20000) n",
        "CREATE INDEX trail_at_idx ON trail (created_at DESC, id DESC)",
        "CREATE INDEX trail_actor_idx ON trail (actor_id, created_at DESC, id DESC)",
        "ANALYZE trail",
    ] {
        sqlx::query(sql).execute(db.db().pool()).await.unwrap();
    }
    db
}

/// Table rows and index entries this connection has read from the trail, setup included: compare two
/// calls.
async fn read_so_far(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(pg_stat_get_xact_tuples_returned(oid))::bigint FROM pg_class
          WHERE relname IN ('trail', 'trail_at_idx', 'trail_actor_idx', 'trail_pkey')",
    )
    .fetch_one(conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn actors_are_distinct_limited_and_do_not_read_the_table() {
    let db = trail().await;
    let mut tx = db.db().pool().begin().await.unwrap();
    let before = read_so_far(&mut tx).await;
    let all = SOURCE.actors(&mut tx, 100).await.unwrap();
    assert_eq!(all, [uid(1), uid(2), uid(3), uid(4)]);
    let two = SOURCE.actors(&mut tx, 2).await.unwrap();
    assert_eq!(two, [uid(1), uid(2)]);
    let read = read_so_far(&mut tx).await - before;
    assert!(read < 100, "{read} of {ROWS} rows read");

    sqlx::query("TRUNCATE trail")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(SOURCE.actors(&mut tx, 100).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_filtered_page_uses_the_index_even_with_a_generic_plan() {
    let db = trail().await;
    // The ten oldest rows are all this actor has: walking the list by time reads everything.
    for sql in [
        "UPDATE trail SET actor_id = lpad('9', 32, '0')::uuid WHERE created_at <= '2026-01-01 00:00:10Z'",
        "VACUUM ANALYZE trail",
    ] {
        sqlx::query(sql).execute(db.db().pool()).await.unwrap();
    }
    let mut tx = db.db().pool().begin().await.unwrap();
    // What Postgres may settle on for a prepared statement that runs often.
    sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    let filter = AuditFilter {
        actor: Some(uid(9)),
        ..AuditFilter::default()
    };
    let before = read_so_far(&mut tx).await;
    let page = SOURCE.run(&mut tx, &filter, None, 10).await.unwrap();
    assert_eq!(page.len(), 10);
    assert!(page.iter().all(|e| e.actor_id == Some(uid(9))));
    let read = read_so_far(&mut tx).await - before;
    assert!(read < 200, "{read} of {ROWS} rows read");
}

#[tokio::test]
async fn every_filter_and_the_cursor_narrow_the_rows() {
    let db = trail().await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let at = |n: i64| {
        "2026-01-01T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
            + chrono::Duration::seconds(n)
    };
    let filter = AuditFilter {
        from: Some(at(11)),
        to: Some(at(21)),
        action_prefix: Some("trail.e".into()),
        object_kind: Some("thing".into()),
        ..AuditFilter::default()
    };
    let ids = |v: Vec<ports::audit::AuditEntry>| -> Vec<u128> {
        v.iter().map(|e| e.id.as_u128()).collect()
    };
    let page = SOURCE.run(&mut conn, &filter, None, 100).await.unwrap();
    assert_eq!(ids(page), [20, 18, 16, 14, 12]);
    let after = AuditCursor {
        at: at(16),
        id: uid(16),
    };
    let page = SOURCE
        .run(&mut conn, &filter, Some(&after), 1)
        .await
        .unwrap();
    assert_eq!(ids(page), [14]);
    let one = AuditFilter {
        object_id: Some(uid(7)),
        ..AuditFilter::default()
    };
    assert_eq!(
        ids(SOURCE.run(&mut conn, &one, None, 9).await.unwrap()),
        [7]
    );
    let none = AuditFilter {
        object_kind: Some("other".into()),
        ..AuditFilter::default()
    };
    assert!(
        SOURCE
            .run(&mut conn, &none, None, 9)
            .await
            .unwrap()
            .is_empty()
    );
    let all = AuditFilter::default();
    let most = SOURCE.run(&mut conn, &all, None, i64::MAX).await.unwrap();
    assert_eq!(i64::try_from(most.len()).unwrap(), MAX_ENTRIES);

    let mut counts = SOURCE
        .counts_by_actor(&mut conn, at(1), at(11), None)
        .await
        .unwrap();
    counts.sort_unstable();
    assert_eq!(counts, [1, 2, 3, 4].map(|n| (uid(n), 2)));
    let one = SOURCE
        .counts_by_actor(&mut conn, at(1), at(11), Some(uid(2)))
        .await
        .unwrap();
    assert_eq!(one, [(uid(2), 2)]);
}

/// The trail in two halves that do not overlap in time.
static HALVES: [SqlSource; 2] = [
    SqlSource {
        source: "trail",
        inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'trail.' || action AS action, 'thing' AS object_kind, object_id, '{}'::jsonb AS meta FROM trail WHERE created_at > '2026-01-01 00:01:40Z'",
        summarize: |_, _| String::new(),
        kinds: &["thing"],
    },
    SqlSource {
        source: "trail",
        inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'trail.' || action AS action, 'thing' AS object_kind, object_id, '{}'::jsonb AS meta FROM trail WHERE created_at <= '2026-01-01 00:01:40Z'",
        summarize: |_, _| String::new(),
        kinds: &["thing"],
    },
];

#[tokio::test]
async fn a_merged_list_has_no_gap_where_a_source_was_cut() {
    let db = trail().await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let all = AuditFilter::default();
    let page = run_all(&HALVES, &mut conn, &all, None, MAX_ENTRIES + 500)
        .await
        .unwrap();
    let ids: Vec<u128> = page.iter().map(|e| e.id.as_u128()).collect();
    let newest: Vec<u128> = (19_001..=20_000).rev().collect();
    assert_eq!(ids, newest);
    // A page that needs both.
    let after = AuditCursor {
        at: "2026-01-01T00:01:42Z".parse().unwrap(),
        id: uid(102),
    };
    let page = run_all(&HALVES, &mut conn, &all, Some(&after), 3)
        .await
        .unwrap();
    let ids: Vec<u128> = page.iter().map(|e| e.id.as_u128()).collect();
    assert_eq!(ids, [101, 100, 99]);
    for none in [0, -1] {
        let page = run_all(&HALVES, &mut conn, &all, None, none).await.unwrap();
        assert!(page.is_empty());
    }
}

/// An audit source over constant SELECTs; without any it is one that only answers `entries`.
struct Fixed(&'static str, &'static [SqlSource]);

#[async_trait]
impl AuditSource for Fixed {
    fn source(&self) -> &'static str {
        self.0
    }

    async fn entries(
        &self,
        _: &mut PgConnection,
        _: &AuditFilter,
        _: Option<&AuditCursor>,
        _: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        Ok(Vec::new())
    }

    fn sql_sources(&self) -> &'static [SqlSource] {
        self.1
    }
}

#[tokio::test]
async fn activity_counts_each_source_and_the_total() {
    let db = trail().await;
    let mut conn = db.db().pool().acquire().await.unwrap();
    let activity = AuditActivity::new(vec![
        Arc::new(Fixed("halves", &HALVES)),
        Arc::new(Fixed("whole", std::slice::from_ref(&SOURCE))),
        Arc::new(Fixed("opaque", &[])),
    ]);
    assert_eq!(activity.source(), "audit");
    // Rows 96 to 105: both halves, two rows for each of the actors 1 to 4 and two without one.
    let (from, to) = (
        "2026-01-01T00:01:36Z".parse().unwrap(),
        "2026-01-01T00:01:46Z".parse().unwrap(),
    );
    let sorted = |mut v: Vec<ActivityCount>| {
        v.sort_by(|a, b| (a.staff_id, &a.metric).cmp(&(b.staff_id, &b.metric)));
        v
    };
    let of = |n: u128| {
        [
            ActivityCount::new(uid(n), metric::AUDIT_ACTIONS, 4),
            ActivityCount::new(uid(n), "audit.source.halves", 2),
            ActivityCount::new(uid(n), "audit.source.whole", 2),
        ]
    };
    let all = activity.counts(&mut conn, from, to, None).await.unwrap();
    assert_eq!(sorted(all), [1, 2, 3, 4].map(of).concat());
    let one = activity
        .counts(&mut conn, from, to, Some(uid(3)))
        .await
        .unwrap();
    assert_eq!(sorted(one), of(3));
    let nobody = activity.counts(&mut conn, to, from, None).await.unwrap();
    assert!(nobody.is_empty());
}

#[test]
fn literal_kinds_are_the_values_and_nothing_else() {
    let kinds = |inner_sql: &'static str| {
        SqlSource {
            source: "s",
            inner_sql,
            summarize: |_, _| String::new(),
            kinds: &[],
        }
        .literal_kinds()
    };
    let simple =
        "SELECT id, CASE WHEN x THEN 'a.on' ELSE 'a.off' END AS action, 'thing' AS object_kind, y";
    assert_eq!(kinds(simple), ["thing"]);
    let case = "SELECT id, 'a.x' AS action,
                CASE WHEN t = 'x' THEN 'order'
                     WHEN t = 'y' THEN CASE WHEN u THEN 'item' ELSE 'part' END
                     ELSE 'ticket' END AS object_kind FROM t";
    assert_eq!(kinds(case), ["order", "item", "part", "ticket"]);
    assert_eq!(
        kinds("SELECT 'a.x' AS action, target_kind AS object_kind"),
        [""; 0]
    );
    assert_eq!(kinds("SELECT 1"), [""; 0]);
}
