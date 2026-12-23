//! HTTP-level log of authenticated mutating calls.
//!
//! The middleware (in app-server, which knows the session types) builds one [`HttpRecord`] per
//! call and hands it to [`HttpLog::record`]. That is a bounded `try_send`: it never waits, never
//! fails the request and never touches the database. One background task drains the channel and
//! inserts in batches; while the database is briefly unreachable it retries and the queue buffers.
//! When the queue is full the record is dropped and counted. On shutdown,
//! [`HttpLog::shutdown`] stops new records and waits for the queued ones to be written.

use std::{
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use kit_db::{Db, Redacted, Uuid, sqlx};
use ports::audit::AuditCursor;
use tokio::{
    sync::{Notify, mpsc, mpsc::error::TrySendError},
    task::JoinHandle,
};

/// Records the queue holds before new ones are dropped.
pub const QUEUE_CAPACITY: usize = 4096;
/// Rows per insert statement.
pub const BATCH_SIZE: usize = 200;
/// Waits before a failed insert is tried again; after the last one the records are given up, so a
/// long outage costs records and never the memory of the process.
const RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];

/// One mutating call. Everything here is already minimised: a template, a status, a network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRecord {
    /// Primary key of the stored row, chosen by the producer; breaks ties between equal times.
    pub id: Uuid,
    /// Time of the call.
    pub at: DateTime<Utc>,
    /// The user, or for a token call the token's owner.
    pub principal_id: Uuid,
    /// `staff`, `customer` or `token`.
    pub principal_kind: &'static str,
    /// `POST`, `PUT`, `PATCH` or `DELETE`.
    pub method: &'static str,
    /// The matched route template, for example `/api/v1/admin/orders/{id}`.
    pub route: String,
    /// HTTP response status; the table accepts 100 to 599 only.
    pub status: u16,
    /// Time taken by the request, in milliseconds.
    pub duration_ms: u32,
    /// Correlation id of the request, at most 64 characters or the row is refused.
    pub request_id: String,
    /// IPv4 `a.b.c.0/24` or IPv6 `x:y:z::/48`; absent when the address is unknown.
    pub ip_prefix: Option<String>,
}

/// Masks an address to its network: IPv4 to `/24`, IPv6 to `/48` (an IPv4-mapped IPv6 address
/// counts as IPv4). `None` for anything that is not an address.
pub fn truncate_ip(raw: &str) -> Option<String> {
    let v4 = |a: std::net::Ipv4Addr| {
        let o = a.octets();
        format!("{}.{}.{}.0/24", o[0], o[1], o[2])
    };
    match raw.trim().parse::<IpAddr>().ok()? {
        IpAddr::V4(a) => Some(v4(a)),
        IpAddr::V6(a) => Some(match a.to_ipv4_mapped() {
            Some(m) => v4(m),
            None => {
                let s = a.segments();
                format!("{:x}:{:x}:{:x}::/48", s[0], s[1], s[2])
            }
        }),
    }
}

/// The write side: a cheap handle to clone into the middleware.
#[derive(Clone)]
pub struct HttpLog {
    tx: mpsc::Sender<HttpRecord>,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
    ip_header: Arc<str>,
    stop: Arc<Notify>,
    writer: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl HttpLog {
    /// A handle and the receiving end, for [`HttpLog::spawn_writer`] (or a test).
    pub fn channel(capacity: usize, ip_header: &str) -> (Self, mpsc::Receiver<HttpRecord>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            HttpLog {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                failed: Arc::new(AtomicU64::new(0)),
                ip_header: Arc::from(ip_header),
                stop: Arc::new(Notify::new()),
                writer: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    /// Creates the channel and starts the batch writer on the current Tokio runtime.
    pub fn start(db: Db, ip_header: &str) -> Self {
        let (log, rx) = Self::channel(QUEUE_CAPACITY, ip_header);
        log.spawn_writer(db, rx);
        log
    }

    /// Starts the task that drains `rx` into `audit.http_log` until every handle is dropped or
    /// [`HttpLog::shutdown`] is called.
    pub fn spawn_writer(&self, db: Db, rx: mpsc::Receiver<HttpRecord>) {
        let mut writer = Writer {
            db,
            stop: self.stop.clone(),
            stopping: false,
        };
        let mut open = Unwritten {
            rx,
            batch: Vec::with_capacity(BATCH_SIZE),
            failed: self.failed.clone(),
        };
        let task = tokio::spawn(async move {
            while !writer.stopping {
                tokio::select! {
                    // `recv_many` is cancel safe: a record is either in `batch` or still queued.
                    n = open.rx.recv_many(&mut open.batch, BATCH_SIZE) => {
                        if n == 0 {
                            return;
                        }
                        writer.write(&mut open).await;
                    }
                    () = writer.stop.notified() => writer.stopping = true,
                }
            }
            // Shutdown: refuse new records, then write everything already queued.
            open.rx.close();
            while open.rx.recv_many(&mut open.batch, BATCH_SIZE).await > 0 {
                writer.write(&mut open).await;
            }
        });
        *self.writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    /// Stops accepting records and waits, at most `timeout`, until the records queued so far are
    /// written; what is not written by then is lost and counted in [`HttpLog::failed`]. Call once at
    /// process shutdown, after the server stopped taking requests. Records offered afterwards are
    /// dropped and counted. Without a writer (see [`HttpLog::channel`]) it returns at once.
    pub async fn shutdown(&self, timeout: Duration) {
        let task = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(mut task) = task else {
            return;
        };
        self.stop.notify_one();
        match tokio::time::timeout(timeout, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "http log writer failed"),
            Err(_) => {
                task.abort();
                // The task counts what it leaves behind when it is dropped: wait for that.
                let _ = task.await;
                tracing::warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "http log not flushed before the shutdown timeout"
                );
            }
        }
    }

    /// Queues a record. Never blocks and never fails: a full queue drops the record and counts it.
    pub fn record(&self, rec: HttpRecord) {
        if let Err(e) = self.tx.try_send(rec) {
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if matches!(e, TrySendError::Closed(_)) {
                // After shutdown: counted, not logged per record.
                return;
            }
            // First drop, then every thousandth: a flood must not become a log flood.
            if n == 1 || n.is_multiple_of(1000) {
                tracing::warn!(dropped_total = n, "http log queue full; record dropped");
            }
        }
    }

    /// Records not taken: the queue was full, or they came after [`HttpLog::shutdown`]. Requests that
    /// end during a normal shutdown count here too.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Records lost because the table refused them, the database stayed unreachable through every
    /// retry, or the time given to [`HttpLog::shutdown`] ran out. The batch being written at that
    /// moment counts as lost, though the database may still store it.
    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }

    /// Name of the request header that carries the client address (`x-real-ip`).
    pub fn ip_header(&self) -> &str {
        &self.ip_header
    }

    /// Prometheus text for the two loss counters.
    pub fn metrics_text(&self) -> String {
        format!(
            "# HELP app_http_log_records_lost_total HTTP log records not stored, by reason.\n\
             # TYPE app_http_log_records_lost_total counter\n\
             app_http_log_records_lost_total{{reason=\"overflow\"}} {}\n\
             app_http_log_records_lost_total{{reason=\"write_error\"}} {}\n",
            self.dropped(),
            self.failed()
        )
    }
}

/// Why records were not stored.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The database could not be reached or was busy: the same insert may work later.
    Transient,
    /// The table refuses a value in one of the records.
    Refused,
    /// Anything else (no such table, no privilege): no record will fare better.
    Other,
}

fn classify(e: &sqlx::Error) -> Failure {
    match e {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::WorkerCrashed => Failure::Transient,
        // A read-only server: a standby that is about to be promoted.
        sqlx::Error::Database(d) if d.code().as_deref() == Some("25006") => Failure::Transient,
        sqlx::Error::Database(d) => match d.code().as_deref().and_then(|c| c.get(..2)) {
            // Connection, transaction rollback, resources, lock or state, operator, system.
            Some("08" | "40" | "53" | "55" | "57" | "58") => Failure::Transient,
            // Data exception, integrity constraint.
            Some("22" | "23") => Failure::Refused,
            _ => Failure::Other,
        },
        _ => Failure::Other,
    }
}

/// The records nobody has stored or given up yet. Whatever ends the writer early (the shutdown
/// timeout, a panic, the end of the runtime) drops this, which counts them as lost.
struct Unwritten {
    rx: mpsc::Receiver<HttpRecord>,
    batch: Vec<HttpRecord>,
    failed: Arc<AtomicU64>,
}

impl Drop for Unwritten {
    fn drop(&mut self) {
        // Closed first: a record offered from here on is refused and counted as dropped.
        self.rx.close();
        let lost = (self.batch.len() + self.rx.len()) as u64;
        if lost > 0 {
            self.failed.fetch_add(lost, Ordering::Relaxed);
            tracing::error!(
                rows = lost,
                "http log writer ended before its queue was empty"
            );
        }
    }
}

/// The background task's side: where batches go and whether shutdown was asked for.
struct Writer {
    db: Db,
    stop: Arc<Notify>,
    stopping: bool,
}

impl Writer {
    /// Stores the batch and empties it, counting what could not be stored.
    async fn write(&mut self, open: &mut Unwritten) {
        if let Err((mut why, e)) = self.store(&open.batch).await {
            let mut lost = open.batch.len() as u64;
            // One record the table refuses must not take the other 199 with it.
            if why == Failure::Refused && open.batch.len() > 1 {
                lost = 0;
                // Each leaves the batch once it is settled, so an abort counts only the rest.
                while let Some(r) = open.batch.last() {
                    // Once the database is gone, retrying each record would take minutes.
                    let stored = why != Failure::Transient
                        && match self.store(std::slice::from_ref(r)).await {
                            Ok(()) => true,
                            Err((w, _)) => {
                                why = w;
                                false
                            }
                        };
                    open.batch.pop();
                    if !stored {
                        open.failed.fetch_add(1, Ordering::Relaxed);
                        lost += 1;
                    }
                }
            } else {
                open.failed.fetch_add(lost, Ordering::Relaxed);
            }
            tracing::error!(error = %Redacted(&e), rows = lost, "http log records not written");
        }
        open.batch.clear();
    }

    /// One insert, repeated after each of [`RETRY_DELAYS`] while the failure is transient. A
    /// shutdown cuts the wait short and leaves one last try.
    async fn store(&mut self, rows: &[HttpRecord]) -> Result<(), (Failure, sqlx::Error)> {
        let mut delays = RETRY_DELAYS.iter();
        loop {
            let last = self.stopping;
            let Err(e) = insert(&self.db, rows).await else {
                return Ok(());
            };
            let why = classify(&e);
            let delay = delays.next().filter(|_| why == Failure::Transient && !last);
            let Some(delay) = delay else {
                return Err((why, e));
            };
            tracing::warn!(error = %Redacted(&e), rows = rows.len(), "http log insert failed; retrying");
            tokio::select! {
                () = tokio::time::sleep(*delay) => {}
                () = self.stop.notified() => self.stopping = true,
            }
        }
    }
}

async fn insert(db: &Db, rows: &[HttpRecord]) -> Result<(), sqlx::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO audit.http_log
             (id, at, principal_id, principal_kind, method, route, status, duration_ms,
              request_id, ip_prefix)
         SELECT * FROM UNNEST($1::uuid[], $2::timestamptz[], $3::uuid[], $4::text[], $5::text[],
                              $6::text[], $7::int2[], $8::int4[], $9::text[], $10::text[])
         -- A retry after a lost answer: the rows may be there already.
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(rows.iter().map(|r| r.id).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.at).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.principal_id).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.principal_kind).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.method).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.route.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.status as i16).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|r| i32::try_from(r.duration_ms).unwrap_or(i32::MAX))
            .collect::<Vec<_>>(),
    )
    .bind(
        rows.iter()
            .map(|r| r.request_id.as_str())
            .collect::<Vec<_>>(),
    )
    .bind(
        rows.iter()
            .map(|r| r.ip_prefix.as_deref())
            .collect::<Vec<_>>(),
    )
    .execute(db.pool())
    .await?;
    Ok(())
}

/// Filters of the reader.
#[derive(Debug, Clone, Default)]
pub struct HttpFilter {
    /// Rows at or after this instant. A `None` field, here and below, does not filter.
    pub from: Option<DateTime<Utc>>,
    /// Rows before this instant (exclusive).
    pub to: Option<DateTime<Utc>>,
    /// Exact `principal_id`.
    pub principal: Option<Uuid>,
    /// Exact `principal_kind`: `staff`, `customer` or `token`.
    pub kind: Option<String>,
    /// Route template prefix.
    pub route: Option<String>,
    /// Exact method, in upper case.
    pub method: Option<String>,
    /// Inclusive status range.
    pub status: Option<(i16, i16)>,
}

/// One stored row.
#[derive(Debug, Clone)]
pub struct HttpRow {
    /// Row id, the second half of the keyset cursor.
    pub id: Uuid,
    /// Time of the call.
    pub at: DateTime<Utc>,
    /// The user, or for a token call the token's owner.
    pub principal_id: Uuid,
    /// `staff`, `customer` or `token`.
    pub principal_kind: String,
    /// `POST`, `PUT`, `PATCH` or `DELETE`.
    pub method: String,
    /// Matched route template, never the raw path.
    pub route: String,
    /// HTTP response status, 100 to 599.
    pub status: i16,
    /// Milliseconds, never negative; larger values than the column holds were stored as its
    /// maximum.
    pub duration_ms: i32,
    /// Correlation id of the request.
    pub request_id: String,
    /// Caller network (see [`truncate_ip`]); `None` if the address was unknown.
    pub ip_prefix: Option<String>,
}

type Raw = (
    Uuid,
    DateTime<Utc>,
    Uuid,
    String,
    String,
    String,
    i16,
    i32,
    String,
    Option<String>,
);

/// The query of [`page`].
fn page_query(
    f: &HttpFilter,
    after: Option<&AuditCursor>,
    limit: i64,
) -> sqlx::QueryBuilder<sqlx::Postgres> {
    // Only the filters in use reach the SQL, so the planner can pick the matching index.
    let mut q = sqlx::QueryBuilder::<sqlx::Postgres>::new(
        "SELECT id, at, principal_id, principal_kind, method, route, status, duration_ms,
                request_id, ip_prefix
           FROM audit.http_log WHERE true",
    );
    if let Some(v) = f.from {
        q.push(" AND at >= ").push_bind(v);
    }
    if let Some(v) = f.to {
        q.push(" AND at < ").push_bind(v);
    }
    if let Some(v) = f.principal {
        q.push(" AND principal_id = ").push_bind(v);
    }
    if let Some(v) = &f.kind {
        q.push(" AND principal_kind = ").push_bind(v.clone());
    }
    if let Some(v) = &f.route {
        q.push(" AND starts_with(route, ")
            .push_bind(v.clone())
            .push(")");
    }
    if let Some(v) = &f.method {
        q.push(" AND method = ").push_bind(v.clone());
    }
    if let Some((lo, hi)) = f.status {
        q.push(" AND status BETWEEN ")
            .push_bind(lo)
            .push(" AND ")
            .push_bind(hi);
    }
    if let Some(c) = after {
        q.push(" AND (at, id) < (")
            .push_bind(c.at)
            .push(", ")
            .push_bind(c.id)
            .push(")");
    }
    q.push(" ORDER BY at DESC, id DESC LIMIT ").push_bind(limit);
    q
}

/// At most `limit` rows strictly after `after`, newest first (time, then id).
pub(crate) async fn page(
    db: &Db,
    f: &HttpFilter,
    after: Option<&AuditCursor>,
    limit: i64,
) -> Result<Vec<HttpRow>, sqlx::Error> {
    let rows: Vec<Raw> = page_query(f, after, limit)
        .build_query_as()
        .fetch_all(db.pool())
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| HttpRow {
            id: r.0,
            at: r.1,
            principal_id: r.2,
            principal_kind: r.3,
            method: r.4,
            route: r.5,
            status: r.6,
            duration_ms: r.7,
            request_id: r.8,
            ip_prefix: r.9,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_is_truncated() {
        assert_eq!(
            truncate_ip("203.0.113.77").as_deref(),
            Some("203.0.113.0/24")
        );
        assert_eq!(
            truncate_ip("2001:db8:abcd:12::99").as_deref(),
            Some("2001:db8:abcd::/48")
        );
        assert_eq!(
            truncate_ip("::ffff:198.51.100.9").as_deref(),
            Some("198.51.100.0/24")
        );
        assert_eq!(truncate_ip("unknown"), None);
        assert_eq!(truncate_ip(""), None);
    }

    /// The plan of the query the viewer runs for `f`.
    async fn plan(db: &Db, f: &HttpFilter) -> String {
        use sqlx::Execute;
        let mut q = page_query(f, None, 51);
        let mut query = q.build();
        let args = query.take_arguments().unwrap().unwrap();
        let sql = format!("EXPLAIN {}", query.sql().as_str());
        let lines: Vec<String> = sqlx::query_scalar_with(sqlx::AssertSqlSafe(sql), args)
            .fetch_all(db.pool())
            .await
            .unwrap();
        lines.join("\n")
    }

    #[tokio::test]
    async fn rare_rows_are_found_through_the_index_of_their_filter() {
        let t = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let rare = Uuid::from_u128(2);
        // Every filter below matches 5 rows of 20,005.
        sqlx::query(
            "INSERT INTO audit.http_log (id, at, principal_id, principal_kind, method, route,
                                         status, duration_ms, request_id)
             SELECT gen_random_uuid(), '2026-01-01T00:00:00Z'::timestamptz + n * interval '1 s',
                    CASE WHEN n <= 5 THEN $1 ELSE $2 END,
                    CASE WHEN n <= 5 THEN 'token' ELSE 'staff' END,
                    CASE WHEN n <= 5 THEN 'DELETE' ELSE 'POST' END,
                    CASE WHEN n <= 5 THEN '/rare/{id}' ELSE '/x' END,
                    CASE WHEN n <= 5 THEN 500 ELSE 200 END, 1, 'r'
               FROM generate_series(1, 20005) n",
        )
        .bind(rare)
        .bind(Uuid::from_u128(1))
        .execute(t.db().pool())
        .await
        .unwrap();
        sqlx::query("ANALYZE audit.http_log")
            .execute(t.db().pool())
            .await
            .unwrap();
        let none = HttpFilter::default;
        for (index, f) in [
            (
                "http_log_principal_idx",
                HttpFilter {
                    principal: Some(rare),
                    ..none()
                },
            ),
            (
                "http_log_kind_idx",
                HttpFilter {
                    kind: Some("token".into()),
                    ..none()
                },
            ),
            (
                "http_log_method_idx",
                HttpFilter {
                    method: Some("DELETE".into()),
                    ..none()
                },
            ),
            (
                "http_log_status_idx",
                HttpFilter {
                    status: Some((500, 500)),
                    ..none()
                },
            ),
            (
                "http_log_status_idx",
                HttpFilter {
                    status: Some((500, 599)),
                    ..none()
                },
            ),
            (
                "http_log_route_idx",
                HttpFilter {
                    route: Some("/rare".into()),
                    ..none()
                },
            ),
            ("http_log_at_idx", none()),
        ] {
            let plan = plan(t.db(), &f).await;
            assert!(plan.contains(index), "{index}: {plan}");
            assert_eq!(page(t.db(), &f, None, 5).await.unwrap().len(), 5);
        }
    }
}
