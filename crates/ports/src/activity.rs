//! Per-staff activity counts. A module that owns operator
//! work (tickets, orders, the audit tables) answers "how much did each staff member do between
//! `from` and `to`" from its own schema; `mod-hr` combines the answers into the operator
//! performance report.
//!
//! Counts only: a metric is a dotted name and an integer. Nothing that identifies a customer
//! (no ticket text, order number, contact data or object id) crosses this port.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::audit::AuditSource;
use crate::{PgConnection, PortError, Uuid};

/// Metric names the report knows. A port may return others; the report ignores them.
pub mod metric {
    /// Public replies written by the staff member (internal notes do not count).
    pub const TICKET_REPLIES: &str = "tickets.replies";
    /// Replies that were the first answer to a customer message that had waited for staff.
    pub const TICKET_FIRST_REPLIES: &str = "tickets.first_replies";
    /// First replies that came after the SLA target of the ticket's priority.
    pub const TICKET_LATE_FIRST_REPLIES: &str = "tickets.late_first_replies";
    /// Whole minutes between the waiting customer message and the first reply, summed.
    pub const TICKET_FIRST_REPLY_MINUTES: &str = "tickets.first_reply_minutes";
    /// Tickets the staff member moved to `closed`.
    pub const TICKET_CLOSED: &str = "tickets.closed";
    /// Open tickets assigned to the staff member that are past their SLA target right now
    /// (a snapshot: it does not depend on the range).
    pub const TICKET_BREACHED_NOW: &str = "tickets.assigned_breached_now";
    /// Changes the staff member made to orders and staff invoices (opening is not a change).
    pub const ORDER_ACTIONS: &str = "orders.actions";
    /// Times the staff member opened an order in the desk.
    pub const ORDER_OPENED: &str = "orders.opened";
    /// Rows the staff member wrote in every audit table together.
    pub const AUDIT_ACTIONS: &str = "audit.actions";
    /// Prefix of the per-module audit counts: `audit.source.<module>`.
    pub const AUDIT_SOURCE_PREFIX: &str = "audit.source.";
}

/// One count for one staff member. Rows with a zero count may be left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityCount {
    /// The user who did the work. Sources may also report non-staff actors (see
    /// [`StaffActivityPort::counts`]).
    pub staff_id: Uuid,
    /// Dotted metric name, normally one of [`metric`].
    pub metric: String,
    /// Number of events, or the summed quantity the metric names (e.g. minutes).
    pub count: i64,
}

impl ActivityCount {
    /// A count of `metric` for `staff_id`.
    pub fn new(staff_id: Uuid, metric: impl Into<String>, count: i64) -> Self {
        ActivityCount {
            staff_id,
            metric: metric.into(),
            count,
        }
    }
}

/// A module's per-person work counts, read from its own schema.
#[async_trait]
pub trait StaffActivityPort: Send + Sync {
    /// Short stable module name (`tickets`, `orders`, `audit`).
    fn source(&self) -> &'static str;

    /// Counts per staff member for work done in `[from, to)`, optionally for one person only.
    /// Actors that are customers or the system may be present; the caller keeps staff ids only.
    async fn counts(
        &self,
        conn: &mut PgConnection,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        staff: Option<Uuid>,
    ) -> Result<Vec<ActivityCount>, PortError>;
}

/// The audit feed as an activity source: every module's audit rows by actor, built on
/// [`AuditSource::sql_sources`], so a new audit source is counted without a change here.
pub struct AuditActivity {
    sources: Vec<Arc<dyn AuditSource>>,
}

impl AuditActivity {
    /// Counts over `sources`, one [`metric::AUDIT_SOURCE_PREFIX`] metric per source plus the
    /// [`metric::AUDIT_ACTIONS`] total. Only sources that expose [`AuditSource::sql_sources`]
    /// contribute.
    pub fn new(sources: Vec<Arc<dyn AuditSource>>) -> Self {
        AuditActivity { sources }
    }
}

#[async_trait]
impl StaffActivityPort for AuditActivity {
    fn source(&self) -> &'static str {
        "audit"
    }

    async fn counts(
        &self,
        conn: &mut PgConnection,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        staff: Option<Uuid>,
    ) -> Result<Vec<ActivityCount>, PortError> {
        let mut total: std::collections::BTreeMap<Uuid, i64> = std::collections::BTreeMap::new();
        let mut out = Vec::new();
        for source in &self.sources {
            let mut per: std::collections::BTreeMap<Uuid, i64> = std::collections::BTreeMap::new();
            for q in source.sql_sources() {
                for (actor, n) in q.counts_by_actor(conn, from, to, staff).await? {
                    *per.entry(actor).or_default() += n;
                }
            }
            for (actor, n) in per {
                *total.entry(actor).or_default() += n;
                out.push(ActivityCount::new(
                    actor,
                    format!("{}{}", metric::AUDIT_SOURCE_PREFIX, source.source()),
                    n,
                ));
            }
        }
        out.extend(
            total
                .into_iter()
                .map(|(actor, n)| ActivityCount::new(actor, metric::AUDIT_ACTIONS, n)),
        );
        Ok(out)
    }
}
