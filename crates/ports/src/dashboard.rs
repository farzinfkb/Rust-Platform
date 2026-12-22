//! Numbers for the staff dashboard. The module that owns the data
//! computes its own KPIs from its own schema; `app-server` puts the sections together and
//! decides, per caller, which ones may be shown.
//!
//! Counts, minutes and staff names only: nothing that identifies a customer (a ticket, request,
//! number, text or contact) can cross these ports, the types have no room for one.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;

use crate::{PgConnection, PortError, Uuid};

/// One staff member's share of the ticket queue, a snapshot of now.
#[derive(Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct OperatorLoad {
    /// Id of the staff member.
    pub staff_id: Uuid,
    /// Display name, else the work e-mail (the staff-directory rule). Absent when the person is
    /// not active staff with the reply permission any more but still holds tickets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Assigned tickets that are not closed.
    pub active: i64,
    /// Of those, the ones waiting for a staff answer (status `open`).
    pub waiting: i64,
    /// Of those, the ones past their SLA target.
    pub breached: i64,
}

/// Without the name, which may be a work e-mail.
impl std::fmt::Debug for OperatorLoad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperatorLoad")
            .field("staff_id", &self.staff_id)
            .field("active", &self.active)
            .field("waiting", &self.waiting)
            .field("breached", &self.breached)
            .finish_non_exhaustive()
    }
}

/// The ticket queue now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TicketKpis {
    /// Tickets waiting for a staff answer (status `open`).
    pub open: i64,
    /// Tickets that are not closed.
    pub active: i64,
    /// Waiting tickets past the SLA target of their priority.
    pub overdue: i64,
    /// Waiting tickets with a quarter of the target left or less, not yet overdue.
    pub at_risk: i64,
    /// Not closed and without an assignee.
    pub unassigned: i64,
    /// Since when the longest-waiting ticket has waited; absent when none waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_waiting_since: Option<DateTime<Utc>>,
    /// Whole minutes of that wait, by the database clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_waiting_minutes: Option<i64>,
    /// Assigned tickets per staff member, most active first; people with none are left out.
    pub load: Vec<OperatorLoad>,
}

/// FX requests paid today in one currency.
///
/// The two amounts are plain JSON numbers, unlike money everywhere else in the API: a consumer reads
/// them that way today. They become money objects with the next breaking release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FxPaidToday {
    /// Currency code (`USD`).
    pub currency: String,
    /// Requests paid today and not refunded.
    pub count: i64,
    /// Foreign amount in hundredths of a unit.
    pub amount_h: i64,
    /// What customers paid, in rials.
    pub total_irr: i64,
}

/// FX requests now and today.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FxKpis {
    /// Paid and not yet picked up by anyone (status `pending`).
    pub pending: i64,
    /// Being worked on (status `in_progress`).
    pub in_progress: i64,
    /// Start of today in Asia/Tehran, the lower bound of `paid_today`.
    pub day_start: DateTime<Utc>,
    /// Per currency, largest count first.
    pub paid_today: Vec<FxPaidToday>,
}

/// The ticket figures of the staff dashboard.
#[async_trait]
pub trait TicketKpiPort: Send + Sync {
    /// The state of the ticket queue now.
    async fn ticket_kpis(&self, conn: &mut PgConnection) -> Result<TicketKpis, PortError>;
}

/// The foreign-currency request figures of the staff dashboard.
#[async_trait]
pub trait FxKpiPort: Send + Sync {
    /// The open requests now and those paid today.
    async fn fx_kpis(&self, conn: &mut PgConnection) -> Result<FxKpis, PortError>;
}
