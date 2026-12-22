//! HTTP-level log of authenticated mutating calls (decisions §102, CRM-05).
//!
//! The middleware (in app-server, which knows the session types) builds one [`HttpRecord`] per
//! call and hands it to [`HttpLog::record`]. That is a bounded `try_send`: it never waits, never
//! fails the request and never touches the database. One background task drains the channel and
//! inserts in batches. When the queue is full the record is dropped and counted. On shutdown,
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
use kit_db::{Db, Uuid, sqlx};
use ports::audit::AuditCursor;
use tokio::{
    sync::{Notify, mpsc, mpsc::error::TrySendError},
    task::JoinHandle,
};

/// Records the queue holds before new ones are dropped.
pub const QUEUE_CAPACITY: usize = 4096;
/// Rows per insert statement.
pub const BATCH_SIZE: usize = 200;

/// One mutating call. Everything here is already minimised: a template, a status, a network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRecord {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub principal_id: Uuid,
    /// `staff`, `customer` or `token`.
    pub principal_kind: &'static str,
    /// `POST`, `PUT`, `PATCH` or `DELETE`.
    pub method: &'static str,
    /// The matched route template, for example `/api/v1/admin/orders/{id}`.
    pub route: String,
    pub status: u16,
    pub duration_ms: u32,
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
    pub fn spawn_writer(&self, db: Db, mut rx: mpsc::Receiver<HttpRecord>) {
        let failed = self.failed.clone();
        let stop = self.stop.clone();
        let task = tokio::spawn(async move {
            let mut batch = Vec::with_capacity(BATCH_SIZE);
            let write = async |batch: &mut Vec<HttpRecord>| {
                if let Err(e) = insert(&db, batch).await {
                    // One record the table refuses must not take the other 199 with it.
                    let refused = e
                        .as_database_error()
                        .is_some_and(|d| d.kind() != sqlx::error::ErrorKind::Other);
                    let n = if refused && batch.len() > 1 {
                        let mut lost = 0;
                        for r in batch.iter() {
                            if insert(&db, std::slice::from_ref(r)).await.is_err() {
                                lost += 1;
                            }
                        }
                        lost
                    } else {
                        batch.len() as u64
                    };
                    failed.fetch_add(n, Ordering::Relaxed);
                    tracing::error!(error = %e, rows = n, "http log records not written");
                }
                batch.clear();
            };
            loop {
                tokio::select! {
                    // `recv_many` is cancel safe: a record is either in `batch` or still queued.
                    n = rx.recv_many(&mut batch, BATCH_SIZE) => {
                        if n == 0 {
                            return;
                        }
                        write(&mut batch).await;
                    }
                    () = stop.notified() => break,
                }
            }
            // Shutdown: refuse new records, then write everything already queued.
            rx.close();
            while rx.recv_many(&mut batch, BATCH_SIZE).await > 0 {
                write(&mut batch).await;
            }
        });
        *self.writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    /// Stops accepting records and waits, at most `timeout`, until the records queued so far are
    /// written. Call once at process shutdown, after the server stopped taking requests. Records
    /// offered afterwards are dropped and counted. Without a writer (see [`HttpLog::channel`]) it
    /// returns at once.
    pub async fn shutdown(&self, timeout: Duration) {
        let task = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(task) = task else {
            return;
        };
        self.stop.notify_one();
        match tokio::time::timeout(timeout, task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "http log writer failed"),
            Err(_) => tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "http log not flushed before the shutdown timeout"
            ),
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

    /// Records dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Records lost because a batch insert failed.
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

async fn insert(db: &Db, rows: &[HttpRecord]) -> Result<(), sqlx::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO audit.http_log
             (id, at, principal_id, principal_kind, method, route, status, duration_ms,
              request_id, ip_prefix)
         SELECT * FROM UNNEST($1::uuid[], $2::timestamptz[], $3::uuid[], $4::text[], $5::text[],
                              $6::text[], $7::int2[], $8::int4[], $9::text[], $10::text[])",
    )
    .bind(rows.iter().map(|r| r.id).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.at).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.principal_id).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|r| r.principal_kind.to_owned())
            .collect::<Vec<_>>(),
    )
    .bind(rows.iter().map(|r| r.method.to_owned()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.route.clone()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.status as i16).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|r| i32::try_from(r.duration_ms).unwrap_or(i32::MAX))
            .collect::<Vec<_>>(),
    )
    .bind(
        rows.iter()
            .map(|r| r.request_id.clone())
            .collect::<Vec<_>>(),
    )
    .bind(rows.iter().map(|r| r.ip_prefix.clone()).collect::<Vec<_>>())
    .execute(db.pool())
    .await?;
    Ok(())
}

/// Filters of the reader.
#[derive(Debug, Clone, Default)]
pub struct HttpFilter {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub principal: Option<Uuid>,
    pub kind: Option<String>,
    /// Route template prefix.
    pub route: Option<String>,
    pub method: Option<String>,
    /// Inclusive status range.
    pub status: Option<(i16, i16)>,
}

/// One stored row.
#[derive(Debug, Clone)]
pub struct HttpRow {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub principal_id: Uuid,
    pub principal_kind: String,
    pub method: String,
    pub route: String,
    pub status: i16,
    pub duration_ms: i32,
    pub request_id: String,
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

/// `limit + 1` rows strictly after `after`, newest first (time, then id).
pub(crate) async fn page(
    db: &Db,
    f: &HttpFilter,
    after: Option<&AuditCursor>,
    limit: i64,
) -> Result<Vec<HttpRow>, sqlx::Error> {
    let rows: Vec<Raw> = sqlx::query_as(
        "SELECT id, at, principal_id, principal_kind, method, route, status, duration_ms,
                request_id, ip_prefix
           FROM audit.http_log
          WHERE ($1::timestamptz IS NULL OR at >= $1)
            AND ($2::timestamptz IS NULL OR at < $2)
            AND ($3::uuid IS NULL OR principal_id = $3)
            AND ($4::text IS NULL OR principal_kind = $4)
            AND ($5::text IS NULL OR starts_with(route, $5))
            AND ($6::text IS NULL OR method = $6)
            AND ($7::int2 IS NULL OR status >= $7)
            AND ($8::int2 IS NULL OR status <= $8)
            AND ($9::timestamptz IS NULL OR (at, id) < ($9, $10::uuid))
          ORDER BY at DESC, id DESC
          LIMIT $11",
    )
    .bind(f.from)
    .bind(f.to)
    .bind(f.principal)
    .bind(f.kind.as_deref())
    .bind(f.route.as_deref())
    .bind(f.method.as_deref())
    .bind(f.status.map(|s| s.0))
    .bind(f.status.map(|s| s.1))
    .bind(after.map(|c| c.at))
    .bind(after.map(|c| c.id))
    .bind(limit)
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
}
