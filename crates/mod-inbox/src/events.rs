//! Outbox event handlers: turn domain events into notifications.
//!
//! Events are `kit_jobs` jobs. The app-server registers [`handle_event`] for each kind in
//! [`EVENT_KINDS`]. Inserts use `ON CONFLICT (dedupe_key) DO NOTHING`, so a replay (retry or
//! re-enqueue) never creates a second notification. Irrelevant or malformed payloads are a no-op.

use kit_db::Uuid;
use ports::orders::ExpiryReminder;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::model::NotificationKind;
use crate::stream::{self, Signal};

pub const INVOICE_PAID_EVENT: &str = "orders.invoice_paid";
pub const ORDER_STATUS_CHANGED_EVENT: &str = "orders.order_status_changed";
pub const DELIVERY_UPDATED_EVENT: &str = "orders.delivery_updated";
pub const ORDER_REFUNDED_EVENT: &str = "orders.order_refunded";
/// Not in [`EVENT_KINDS`]: the customer is also e-mailed, and the order must be re-read before
/// either (decisions §58), so the app-server owns the handler.
pub const ORDER_EXPIRY_REMINDER_EVENT: &str = "orders.expiry_reminder";
pub const PAYMENT_SUCCEEDED_EVENT: &str = "payments.succeeded";

pub const FX_PAID_EVENT: &str = "fx.request.paid";
pub const FX_DONE_EVENT: &str = "fx.request.done";
pub const FX_FAILED_EVENT: &str = "fx.request.failed";

/// The FX request events (payload `{request_id, user_id}`, decisions §54). Not in [`EVENT_KINDS`]:
/// the customer is also e-mailed about them (kit-jobs keeps one handler per kind), so the
/// app-server registers one handler per kind that calls [`handle_event`] and then the mailer.
pub const FX_EVENT_KINDS: [&str; 3] = [FX_PAID_EVENT, FX_DONE_EVENT, FX_FAILED_EVENT];

/// Staff replaced a customer's phone or e-mail (payload `{notice_id, user_id, kind}`, decisions
/// §64). Not in [`EVENT_KINDS`]: the old contact is also e-mailed (kit-jobs keeps one handler per
/// kind), so the app-server registers one handler that calls [`handle_event`] and then the mailer.
pub const CONTACT_CHANGED_BY_STAFF_EVENT: &str = "auth.contact_changed_by_staff";

pub const REFERRAL_REWARDED_EVENT: &str = "referral.rewarded";
/// A proposal was applied, failed, rejected by someone else or expired (payload `{proposal_id,
/// user_id (the proposer), status, proposal_kind}`, decisions §107).
pub const PROPOSAL_DECIDED_EVENT: &str = "proposals.decided";

pub const WELCOME_GRANTED_EVENT: &str = "vouchers.welcome_granted";

/// Support staff answered a ticket. Not in [`EVENT_KINDS`]: the event has other consumers (staff
/// alerts for customer replies), so the app-server owns the handler and calls [`handle_event`]
/// from it. Only `by = "staff"` produces a notification.
pub const TICKET_REPLIED_EVENT: &str = "tickets.replied";

/// The HR outbox events (decisions §101). Their recipients are resolved by `mod_hr` (who holds
/// `hr.manage`, who is staff), so the app-server owns the handlers and calls [`plan_hr`].
pub const HR_LEAVE_REQUESTED_EVENT: &str = "hr.leave_requested";
pub const HR_LEAVE_CANCELLED_EVENT: &str = "hr.leave_cancelled";
pub const HR_LEAVE_DECIDED_EVENT: &str = "hr.leave_decided";
pub const HR_ANNOUNCEMENT_POSTED_EVENT: &str = "hr.announcement_posted";

/// Event kinds whose handler the app-server registers for the inbox alone.
pub const EVENT_KINDS: [&str; 7] = [
    PROPOSAL_DECIDED_EVENT,
    WELCOME_GRANTED_EVENT,
    INVOICE_PAID_EVENT,
    ORDER_STATUS_CHANGED_EVENT,
    DELIVERY_UPDATED_EVENT,
    ORDER_REFUNDED_EVENT,
    PAYMENT_SUCCEEDED_EVENT,
];

/// Order statuses a customer is told about. `unpaid` and `awaiting_review` come from payment
/// (covered by `invoice_paid`) and `refunded` has its own event. `expired` (a completed order
/// past its expiry, by the sweep or by staff) is told too since decisions §58; the reminders
/// before it are a separate event.
const NOTIFIED_STATUSES: [&str; 5] = [
    "in_progress",
    "awaiting_customer",
    "completed",
    "expired",
    "rejected",
];

/// A notification to insert.
#[derive(Debug, Clone, PartialEq)]
pub struct NewNotification {
    pub user_id: Uuid,
    pub kind: NotificationKind,
    pub params: Value,
    pub link: Option<String>,
    pub dedupe_key: String,
}

/// The one place links are built: always a panel-relative path, never absolute. Ids are parsed
/// UUIDs, so no segment can carry a slash or a scheme.
fn panel_link(segments: &[&str]) -> String {
    format!("/panel/{}", segments.join("/"))
}

/// The link a notification of `kind` points to. `invoice_id` doubles as the ticket id for
/// [`NotificationKind::TicketReplied`].
pub fn link_for(
    kind: NotificationKind,
    invoice_id: Option<Uuid>,
    order_number: Option<&str>,
) -> Option<String> {
    match kind {
        NotificationKind::InvoicePaid => {
            invoice_id.map(|i| panel_link(&["invoices", &i.to_string()]))
        }
        NotificationKind::OrderStatusChanged
        | NotificationKind::OrderExpiryReminder
        | NotificationKind::OrderDelivered
        | NotificationKind::OrderRefunded => {
            // The panel opens orders by their short number; only plain alphanumerics may form a
            // path segment, so a malformed payload yields no link rather than an odd one.
            order_number
                .filter(|n| {
                    !n.is_empty() && n.len() <= 32 && n.bytes().all(|b| b.is_ascii_alphanumeric())
                })
                .map(|n| panel_link(&["orders", n]))
        }
        NotificationKind::WalletTopupSucceeded => Some(panel_link(&["wallet"])),
        NotificationKind::TicketReplied => {
            invoice_id.map(|i| panel_link(&["tickets", &i.to_string()]))
        }
        // The profile page of the panel, where the contact data is shown.
        NotificationKind::ContactChangedByStaff => Some(panel_link(&["profile"])),
        NotificationKind::ReferralInviterRewarded => Some(panel_link(&["referral"])),
        NotificationKind::ReferralRefereeRewarded => Some(panel_link(&["wallet"])),
        // The vouchers page of the panel (FrontEnd to add; decisions §55).
        NotificationKind::WelcomeVoucher => Some(panel_link(&["vouchers"])),
        // `invoice_id` is the FX request id (an FX request is its own payable).
        NotificationKind::FxPaid | NotificationKind::FxDone | NotificationKind::FxFailed => {
            invoice_id.map(|i| panel_link(&["fx", "requests", &i.to_string()]))
        }
        // Broadcast links are written by staff and validated on write.
        NotificationKind::Broadcast | NotificationKind::StaffMessage => None,
        // Staff-panel items: the panel maps the kind to its HR screen (decisions §101).
        NotificationKind::HrLeaveRequested
        | NotificationKind::HrLeaveCancelled
        | NotificationKind::HrLeaveDecided
        | NotificationKind::HrAnnouncement => None,
        // The panel maps the kind to its proposals screen (decisions §107).
        NotificationKind::ProposalDecided => None,
    }
}

fn uuid(p: &Value, key: &str) -> Option<Uuid> {
    p.get(key)?.as_str().and_then(|s| Uuid::parse_str(s).ok())
}

fn string(p: &Value, key: &str) -> Option<String> {
    p.get(key)?.as_str().map(str::to_owned)
}

/// Everything an event produces (`referral.rewarded` tells two people, every other event at most
/// one). Pure.
pub fn plan_all(event_kind: &str, job_id: Uuid, payload: &Value) -> Vec<NewNotification> {
    if event_kind != REFERRAL_REWARDED_EVENT {
        return plan(event_kind, job_id, payload).into_iter().collect();
    }
    // Ids only; the dedupe key is per referee, so a replay (retry or re-enqueue) adds nothing.
    let (Some(referee), Some(inviter)) = (uuid(payload, "referee_id"), uuid(payload, "inviter_id"))
    else {
        return Vec::new();
    };
    [
        (
            inviter,
            NotificationKind::ReferralInviterRewarded,
            "inviter",
        ),
        (
            referee,
            NotificationKind::ReferralRefereeRewarded,
            "referee",
        ),
    ]
    .into_iter()
    .map(|(user_id, kind, side)| NewNotification {
        user_id,
        kind,
        params: json!({"referee_id": referee}),
        link: link_for(kind, None, None),
        dedupe_key: format!("{event_kind}:{referee}:{side}"),
    })
    .collect()
}

/// Decides what (if anything) a single-recipient event produces. Pure, so it is unit-testable.
pub fn plan(event_kind: &str, job_id: Uuid, payload: &Value) -> Option<NewNotification> {
    let user_id = uuid(payload, "user_id")?;
    match event_kind {
        INVOICE_PAID_EVENT => {
            let invoice_id = uuid(payload, "invoice_id")?;
            let kind = NotificationKind::InvoicePaid;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({
                    "invoice_id": invoice_id,
                    "number": string(payload, "number"),
                    "total": string(payload, "total"),
                }),
                link: link_for(kind, Some(invoice_id), None),
                dedupe_key: format!("{event_kind}:{invoice_id}"),
            })
        }
        ORDER_STATUS_CHANGED_EVENT => {
            let order_id = uuid(payload, "order_id")?;
            let to = string(payload, "to")?;
            if !NOTIFIED_STATUSES.contains(&to.as_str()) {
                return None;
            }
            let kind = NotificationKind::OrderStatusChanged;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({
                    "order_id": order_id,
                    "number": string(payload, "number"),
                    "status": to,
                }),
                link: link_for(kind, None, string(payload, "number").as_deref()),
                dedupe_key: format!("{event_kind}:{job_id}"),
            })
        }
        DELIVERY_UPDATED_EVENT => {
            let order_id = uuid(payload, "order_id")?;
            let kind = NotificationKind::OrderDelivered;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({"order_id": order_id, "number": string(payload, "number")}),
                link: link_for(kind, None, string(payload, "number").as_deref()),
                dedupe_key: format!("{event_kind}:{job_id}"),
            })
        }
        ORDER_REFUNDED_EVENT => {
            let order_id = uuid(payload, "order_id")?;
            let kind = NotificationKind::OrderRefunded;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({
                    "order_id": order_id,
                    "number": string(payload, "number"),
                    "amount": string(payload, "amount"),
                }),
                link: link_for(kind, None, string(payload, "number").as_deref()),
                dedupe_key: format!("{event_kind}:{order_id}"),
            })
        }
        PAYMENT_SUCCEEDED_EVENT => {
            // Invoice payments are covered by `invoice_paid`.
            if payload.get("purpose").and_then(Value::as_str) != Some("topup") {
                return None;
            }
            let payment_id = uuid(payload, "payment_id")?;
            let kind = NotificationKind::WalletTopupSucceeded;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({"amount": string(payload, "amount")}),
                link: link_for(kind, None, None),
                dedupe_key: format!("{event_kind}:{payment_id}"),
            })
        }
        TICKET_REPLIED_EVENT => {
            if payload.get("by").and_then(Value::as_str) != Some("staff") {
                return None;
            }
            let ticket_id = uuid(payload, "ticket_id")?;
            let kind = NotificationKind::TicketReplied;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({"ticket_id": ticket_id, "number": string(payload, "number")}),
                link: link_for(kind, Some(ticket_id), None),
                dedupe_key: format!("{event_kind}:{job_id}"),
            })
        }
        FX_PAID_EVENT | FX_DONE_EVENT | FX_FAILED_EVENT => {
            let request_id = uuid(payload, "request_id")?;
            let kind = match event_kind {
                FX_PAID_EVENT => NotificationKind::FxPaid,
                FX_DONE_EVENT => NotificationKind::FxDone,
                _ => NotificationKind::FxFailed,
            };
            // The outbox dedupe key is per event (a retried request can fail twice), the inbox
            // one per job, so a job replay never doubles an item.
            let dedupe_key = match kind {
                NotificationKind::FxPaid => format!("{event_kind}:{request_id}"),
                _ => format!("{event_kind}:{job_id}"),
            };
            Some(NewNotification {
                user_id,
                kind,
                params: json!({"request_id": request_id}),
                link: link_for(kind, Some(request_id), None),
                dedupe_key,
            })
        }
        CONTACT_CHANGED_BY_STAFF_EVENT => {
            let notice_id = uuid(payload, "notice_id")?;
            let kind = NotificationKind::ContactChangedByStaff;
            // `phone` or `email` only; anything else is dropped rather than shown.
            let what =
                string(payload, "kind").filter(|k| matches!(k.as_str(), "phone" | "email"))?;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({"kind": what}),
                link: link_for(kind, None, None),
                dedupe_key: format!("{event_kind}:{notice_id}"),
            })
        }
        PROPOSAL_DECIDED_EVENT => {
            let proposal_id = uuid(payload, "proposal_id")?;
            let status = string(payload, "status")
                .filter(|s| matches!(s.as_str(), "applied" | "failed" | "rejected" | "expired"))?;
            // A token (lowercase letters, digits, `_` and `.`), never free text.
            let proposal_kind = string(payload, "proposal_kind").filter(|k| {
                !k.is_empty()
                    && k.len() <= 64
                    && k.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.".contains(&b))
            })?;
            let kind = NotificationKind::ProposalDecided;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({
                    "proposal_id": proposal_id,
                    "status": status,
                    "proposal_kind": proposal_kind,
                }),
                link: link_for(kind, None, None),
                dedupe_key: format!("{event_kind}:{proposal_id}"),
            })
        }
        WELCOME_GRANTED_EVENT => {
            let voucher_id = uuid(payload, "voucher_id")?;
            let kind = NotificationKind::WelcomeVoucher;
            Some(NewNotification {
                user_id,
                kind,
                params: json!({"voucher_id": voucher_id}),
                link: link_for(kind, None, None),
                // One welcome voucher per user, ever.
                dedupe_key: format!("{event_kind}:{user_id}"),
            })
        }
        _ => None,
    }
}

/// One in-app item of an HR event for one staff member. `params` carries the id that makes the
/// item unique (`leave_id` or `announcement_id`) and the display texts (names, dates, title).
/// Pure.
pub fn plan_hr(event_kind: &str, user_id: Uuid, params: &Value) -> Option<NewNotification> {
    let (kind, id_key) = match event_kind {
        HR_LEAVE_REQUESTED_EVENT => (NotificationKind::HrLeaveRequested, "leave_id"),
        HR_LEAVE_CANCELLED_EVENT => (NotificationKind::HrLeaveCancelled, "leave_id"),
        HR_LEAVE_DECIDED_EVENT => (NotificationKind::HrLeaveDecided, "leave_id"),
        HR_ANNOUNCEMENT_POSTED_EVENT => (NotificationKind::HrAnnouncement, "announcement_id"),
        _ => return None,
    };
    let id = uuid(params, id_key)?;
    Some(NewNotification {
        user_id,
        kind,
        params: params.clone(),
        link: link_for(kind, None, None),
        // One item per (event, subject, recipient): a replay or re-enqueue adds nothing.
        dedupe_key: format!("{event_kind}:{id}:{user_id}"),
    })
}

/// Handles one event; `Ok(true)` when at least one notification was created, `Ok(false)` for a no-op or a
/// replay.
pub async fn handle_event(
    pool: &PgPool,
    event_kind: &str,
    job_id: Uuid,
    payload: &Value,
) -> Result<bool, sqlx::Error> {
    let plans = plan_all(event_kind, job_id, payload);
    if plans.is_empty() {
        return Ok(false);
    }
    insert_all(pool, plans).await
}

/// Inserts the notifications in one transaction; `Ok(true)` when at least one was new. The
/// dispatcher (app-server, decisions §77) filters [`plan_all`] by the user's in-app preferences
/// and inserts what is left through this.
pub async fn insert_plans(pool: &PgPool, plans: Vec<NewNotification>) -> Result<bool, sqlx::Error> {
    if plans.is_empty() {
        return Ok(false);
    }
    insert_all(pool, plans).await
}

async fn insert_all(pool: &PgPool, plans: Vec<NewNotification>) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut any = false;
    for n in plans {
        let res = sqlx::query(
            "INSERT INTO inbox.notifications (id, user_id, kind, params, link, dedupe_key)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (dedupe_key) DO NOTHING",
        )
        .bind(kit_db::new_id())
        .bind(n.user_id)
        .bind(n.kind.as_str())
        .bind(&n.params)
        .bind(&n.link)
        .bind(&n.dedupe_key)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 1 {
            any = true;
            stream::notify(&mut tx, Signal::User(n.user_id)).await?;
        }
    }
    tx.commit().await?;
    Ok(any)
}

/// The in-app item for an order expiry reminder (decisions §58). The dedupe key is the reminder's
/// own identity (order, threshold, expiry date), so a retried or replayed job never doubles it.
pub fn plan_expiry_reminder(
    user_id: Uuid,
    reminder: &ExpiryReminder,
    days_before: i32,
) -> NewNotification {
    let kind = NotificationKind::OrderExpiryReminder;
    NewNotification {
        user_id,
        kind,
        params: json!({
            "order_id": reminder.order_id,
            "number": reminder.number,
            "product": reminder.product,
            "expires_at": reminder.expires_at,
            "days_left": reminder.days_left,
        }),
        link: link_for(kind, None, Some(&reminder.number)),
        dedupe_key: format!(
            "{ORDER_EXPIRY_REMINDER_EVENT}:{}:{days_before}:{}",
            reminder.order_id,
            reminder.expires_at.timestamp()
        ),
    }
}

/// Writes the expiry reminder item; `Ok(true)` when created, `Ok(false)` for a replay.
pub async fn handle_expiry_reminder(
    pool: &PgPool,
    user_id: Uuid,
    reminder: &ExpiryReminder,
    days_before: i32,
) -> Result<bool, sqlx::Error> {
    insert_all(
        pool,
        vec![plan_expiry_reminder(user_id, reminder, days_before)],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_order_numbers_give_no_link() {
        for bad in ["", "../admin", "a/b", "https://x.y", "12 34", "۱۲۳"] {
            assert_eq!(
                link_for(NotificationKind::OrderDelivered, None, Some(bad)),
                None,
                "{bad}"
            );
        }
        assert_eq!(
            link_for(NotificationKind::OrderRefunded, None, Some("27210695")).as_deref(),
            Some("/panel/orders/27210695")
        );
    }

    #[test]
    fn every_link_is_panel_relative() {
        let id = Uuid::from_u128(7);
        for kind in NotificationKind::ALL {
            if matches!(
                kind,
                NotificationKind::Broadcast
                    | NotificationKind::StaffMessage
                    | NotificationKind::HrLeaveRequested
                    | NotificationKind::HrLeaveCancelled
                    | NotificationKind::HrLeaveDecided
                    | NotificationKind::HrAnnouncement
                    | NotificationKind::ProposalDecided
            ) {
                continue; // staff-written or staff-panel items carry no link (decisions §90, §101)
            }
            let link = link_for(kind, Some(id), Some("12345678")).expect("link");
            assert!(link.starts_with("/panel/"), "{link}");
            assert!(!link.contains("//"), "{link}");
            assert!(!link.contains(':'), "{link}");
        }
    }

    #[test]
    fn proposal_decided_plans_one_item_per_proposal() {
        let (u, id) = (Uuid::from_u128(1), Uuid::from_u128(9));
        let ok = json!({"proposal_id": id, "user_id": u, "status": "applied",
            "proposal_kind": "catalog.product_text"});
        let n = plan(PROPOSAL_DECIDED_EVENT, Uuid::from_u128(5), &ok).expect("plan");
        assert_eq!(n.kind, NotificationKind::ProposalDecided);
        assert_eq!(n.user_id, u);
        assert_eq!(n.dedupe_key, format!("proposals.decided:{id}"));
        assert_eq!(n.params["status"], "applied");
        assert!(n.link.is_none());
        // Only the final statuses are told, and the kind is a token, never free text.
        for bad in [
            json!({"proposal_id": id, "user_id": u, "status": "pending", "proposal_kind": "a.b"}),
            json!({"proposal_id": id, "user_id": u, "status": "applied", "proposal_kind": "Hello world"}),
            json!({"proposal_id": id, "status": "applied", "proposal_kind": "a.b"}),
            json!({"user_id": u, "status": "applied", "proposal_kind": "a.b"}),
        ] {
            assert!(
                plan(PROPOSAL_DECIDED_EVENT, Uuid::from_u128(5), &bad).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn hr_plans_one_item_per_event_subject_and_recipient() {
        let (u, v, leave) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let p = json!({"leave_id": leave, "name": "Sara"});
        let a = plan_hr(HR_LEAVE_REQUESTED_EVENT, u, &p).expect("plan");
        let b = plan_hr(HR_LEAVE_REQUESTED_EVENT, v, &p).expect("plan");
        assert_eq!(a.kind, NotificationKind::HrLeaveRequested);
        assert_ne!(a.dedupe_key, b.dedupe_key);
        assert_eq!(a.dedupe_key, format!("hr.leave_requested:{leave}:{u}"));
        assert!(a.link.is_none());
        // Another event on the same leave never collides with the first.
        let d = plan_hr(HR_LEAVE_DECIDED_EVENT, u, &p).expect("plan");
        assert_ne!(a.dedupe_key, d.dedupe_key);
        // No subject id or an unknown event: nothing.
        assert!(plan_hr(HR_LEAVE_REQUESTED_EVENT, u, &json!({})).is_none());
        assert!(plan_hr(HR_ANNOUNCEMENT_POSTED_EVENT, u, &p).is_none());
        assert!(plan_hr("hr.task_assigned", u, &p).is_none());
    }

    #[test]
    fn plans_by_event() {
        let job = Uuid::from_u128(1);
        let u = Uuid::from_u128(2).to_string();
        let o = Uuid::from_u128(3).to_string();
        let p = json!({"user_id": u, "order_id": o, "number": "A1", "to": "completed"});
        assert!(plan(ORDER_STATUS_CHANGED_EVENT, job, &p).is_some());
        let p = json!({"user_id": u, "order_id": o, "number": "A1", "to": "refunded"});
        assert!(plan(ORDER_STATUS_CHANGED_EVENT, job, &p).is_none());
        let p = json!({"user_id": u, "order_id": o, "number": "A1", "to": "expired", "auto": true});
        let n = plan(ORDER_STATUS_CHANGED_EVENT, job, &p).expect("expired");
        assert_eq!(n.params["status"], "expired");
        assert_eq!(n.link.as_deref(), Some("/panel/orders/A1"));
        assert!(plan("orders.unknown", job, &p).is_none());
        let pay = json!({"user_id": u, "payment_id": o, "purpose": "invoice", "amount": "10"});
        assert!(plan(PAYMENT_SUCCEEDED_EVENT, job, &pay).is_none());
        assert!(plan(INVOICE_PAID_EVENT, job, &json!({})).is_none());
        // Ticket replies: only staff answers notify the customer.
        let t = Uuid::from_u128(4).to_string();
        let reply = |by: &str| json!({"user_id": u, "ticket_id": t, "number": "T-1001", "by": by});
        assert!(plan(TICKET_REPLIED_EVENT, job, &reply("customer")).is_none());
        let n = plan(TICKET_REPLIED_EVENT, job, &reply("staff")).expect("staff reply");
        assert_eq!(n.kind, NotificationKind::TicketReplied);
        assert_eq!(
            n.link.as_deref(),
            Some(format!("/panel/tickets/{t}").as_str())
        );
        assert_eq!(n.dedupe_key, format!("tickets.replied:{job}"));
        // FX requests: one item per event, linking the request.
        let r = Uuid::from_u128(5).to_string();
        let fx = json!({"user_id": u, "request_id": r});
        for (ev, kind) in [
            (FX_PAID_EVENT, NotificationKind::FxPaid),
            (FX_DONE_EVENT, NotificationKind::FxDone),
            (FX_FAILED_EVENT, NotificationKind::FxFailed),
        ] {
            let n = plan(ev, job, &fx).expect(ev);
            assert_eq!(n.kind, kind);
            assert_eq!(
                n.link.as_deref(),
                Some(format!("/panel/fx/requests/{r}").as_str())
            );
        }
        assert_eq!(
            plan(FX_PAID_EVENT, job, &fx).expect("paid").dedupe_key,
            format!("fx.request.paid:{r}")
        );
        assert_eq!(
            plan(FX_FAILED_EVENT, job, &fx).expect("failed").dedupe_key,
            format!("fx.request.failed:{job}")
        );
        assert!(
            plan(
                FX_DONE_EVENT,
                job,
                &json!({"user_id": u, "request_id": "../x"})
            )
            .is_none()
        );
        // A staff contact change: one item per notice, only the kind in the params.
        let n = Uuid::from_u128(6).to_string();
        let change = json!({"user_id": u, "notice_id": n, "kind": "email"});
        let item = plan(CONTACT_CHANGED_BY_STAFF_EVENT, job, &change).expect("contact change");
        assert_eq!(item.kind, NotificationKind::ContactChangedByStaff);
        assert_eq!(item.params, json!({"kind": "email"}));
        assert_eq!(item.link.as_deref(), Some("/panel/profile"));
        assert_eq!(
            item.dedupe_key,
            format!("auth.contact_changed_by_staff:{n}")
        );
        assert!(
            plan(
                CONTACT_CHANGED_BY_STAFF_EVENT,
                job,
                &json!({"user_id": u, "notice_id": n, "kind": "sms"})
            )
            .is_none()
        );
        assert!(plan(CONTACT_CHANGED_BY_STAFF_EVENT, job, &json!({"user_id": u})).is_none());
        let bad = json!({"user_id": u, "ticket_id": "../x", "number": "T-1", "by": "staff"});
        assert!(plan(TICKET_REPLIED_EVENT, job, &bad).is_none());
    }
}
