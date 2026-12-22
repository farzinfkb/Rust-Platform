//! `POST /admin/users/{id}/contact`: staff replace a customer's phone or e-mail (decisions §64).
//!
//! The customer's own change needs a code sent to the new contact and is refused at KYC level 2
//! (`kyc_locked`, §44.1); this is the way support does it for them. It can hand an account to
//! whoever holds the new contact (sign-in is by code to the contact), so it is its own
//! permission, never part of `users.manage`:
//! - `users.contact.manage`, a mandatory reason, at most [`PER_HOUR`] changes per staff member
//!   and hour (every attempt that passes validation counts, also the refused ones, so the
//!   uniqueness answer cannot be used to probe contacts);
//! - customers only (a staff account's e-mail also lives in `staff_credentials`), never one's own
//!   account, the new value must belong to nobody else;
//! - the customer's sessions, API tokens and pending staff sign-ins end in the same transaction;
//! - the audit row (`user.contact_change`) holds the kind, the reason and the old and new value
//!   MASKED; the full values never leave the identities table;
//! - the OLD e-mail (or, after a phone change, the e-mail on file) gets a notice and the customer
//!   an in-app item, both queued in the same transaction through `auth.contact_changed_by_staff`
//!   (the event carries a notice id only; the address waits in `auth.contact_notices` until the
//!   mail is handled).
//!
//! The KYC lock is deliberately **not** consulted: it exists to stop the customer from changing
//! the contact of a verified identity on their own. The level at the time is recorded in the audit.

use axum::{
    Json,
    extract::{FromRef, Path, State},
};
use kit_db::Uuid;
use kit_db::sqlx::Connection as _;
use kit_http::{ApiError, JsonBody};
use serde_json::json;

use super::{
    Caller, ContactChangeBody, ContactChanged, audit, conflict, parse_id, self_denied,
    users::lock_target,
};
use crate::{Auth, Identifier, ratelimit, session::db_err};

/// Outbox event: a staff member changed a customer's contact. Payload `{notice_id, user_id,
/// kind}` (`kind` is `phone` or `email`; never a value).
pub const CONTACT_CHANGED_BY_STAFF: &str = "auth.contact_changed_by_staff";
/// The permission that allows the change.
pub(crate) const CONTACT_MANAGE: &str = "users.contact.manage";
/// Changes one staff member may make per hour.
pub(crate) const PER_HOUR: i64 = 5;
const MAX_REASON: usize = 500;

fn in_use() -> ApiError {
    conflict(
        "identifier_in_use",
        "Another account already uses this contact",
    )
}

/// The checked request: kind, normalized value, reason.
struct Valid {
    new: Identifier,
    reason: String,
}

fn validate(body: ContactChangeBody) -> Result<Valid, ApiError> {
    let mut e = ApiError::validation();
    let mut bad = false;
    let reason = body.reason.trim().to_owned();
    if reason.is_empty() {
        e = e.field("reason", "field_required");
        bad = true;
    } else if reason.chars().count() > MAX_REASON {
        e = e.field("reason", "field_too_long");
        bad = true;
    }
    let new = match (body.phone.as_deref(), body.email.as_deref()) {
        (Some(p), None) => crate::normalize_phone(p)
            .map(Identifier::Phone)
            .ok_or("phone"),
        (None, Some(m)) => crate::normalize_email(m)
            .map(Identifier::Email)
            .ok_or("email"),
        // Both or neither: exactly one contact per request.
        (Some(_), Some(_)) => Err("phone"),
        (None, None) => Err("phone"),
    };
    let new = match new {
        Ok(n) => Some(n),
        Err(field) => {
            if body.phone.is_none() && body.email.is_none() {
                e = e
                    .field("phone", "field_required")
                    .field("email", "field_required");
            } else if body.phone.is_some() && body.email.is_some() {
                e = e
                    .field("phone", "field_invalid")
                    .field("email", "field_invalid");
            } else {
                e = e.field(field, "identifier_invalid");
            }
            bad = true;
            None
        }
    };
    match new {
        Some(new) if !bad => Ok(Valid { new, reason }),
        _ => Err(e),
    }
}

pub(crate) async fn change<S>(
    State(s): State<S>,
    caller: Caller,
    Path(raw_id): Path<String>,
    JsonBody(body): JsonBody<ContactChangeBody>,
) -> Result<Json<ContactChanged>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    // The route is `Access::Perm`; checked again so a mis-wired route can never open it.
    if !caller.has(CONTACT_MANAGE) {
        return Err(super::denied());
    }
    let target = parse_id(&raw_id)?;
    if target == caller.user {
        return Err(self_denied());
    }
    let Valid { new, reason } = validate(body)?;
    ratelimit::hit(
        auth.db(),
        &format!("staff-contact:{}", caller.user),
        3600,
        PER_HOUR,
    )
    .await?;

    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let t = lock_target(&mut tx, target).await?;
    if t.is_staff {
        return Err(conflict(
            "not_customer_user",
            "Staff accounts are not changed here",
        ));
    }
    if t.status == "deleted" {
        return Err(conflict("invalid_state", "The account is deleted"));
    }
    let kind = new.kind();

    // The value now held (a verified one first); `None` when the customer has none of this kind.
    let old: Option<String> = kit_db::sqlx::query_scalar(
        "SELECT value FROM auth.identities WHERE user_id = $1 AND kind = $2
          ORDER BY (verified_at IS NULL), created_at LIMIT 1",
    )
    .bind(target)
    .bind(kind)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let owner: Option<Uuid> = kit_db::sqlx::query_scalar(
        "SELECT user_id FROM auth.identities WHERE kind = $1 AND value = $2",
    )
    .bind(kind)
    .bind(new.value())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    match owner {
        Some(o) if o == target => {
            return Err(conflict(
                "contact_unchanged",
                "The customer already has this contact",
            ));
        }
        Some(_) => return Err(in_use()),
        None => {}
    }

    kit_db::sqlx::query("DELETE FROM auth.identities WHERE user_id = $1 AND kind = $2")
        .bind(target)
        .bind(kind)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let inserted = kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, $3, $4, now())",
    )
    .bind(kit_db::new_id())
    .bind(target)
    .bind(kind)
    .bind(new.value())
    .execute(&mut *tx)
    .await;
    if let Err(e) = inserted {
        // A concurrent claim of the same value hits the UNIQUE (kind, value).
        if super::is_unique_violation(&e) {
            return Err(in_use());
        }
        return Err(db_err(e));
    }

    // Whoever held the account's sessions held the old contact: all of them end (also API
    // tokens and pending staff sign-ins, as for a block).
    let revoked = super::end_sessions(&mut tx, target).await?;

    // Who is told. After an e-mail change: the old e-mail. After a phone change the old phone
    // cannot be reached yet (SMS comes later), so the e-mail on file is told, if there is one.
    let notify_email: Option<String> = if kind == "email" {
        old.clone()
    } else {
        kit_db::sqlx::query_scalar(
            "SELECT value FROM auth.identities
              WHERE user_id = $1 AND kind = 'email' AND verified_at IS NOT NULL
              ORDER BY created_at LIMIT 1",
        )
        .bind(target)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
    };
    let notice = kit_db::new_id();
    kit_db::sqlx::query(
        "INSERT INTO auth.contact_notices (id, user_id, kind, email) VALUES ($1, $2, $3, $4)",
    )
    .bind(notice)
    .bind(target)
    .bind(kind)
    .bind(&notify_email)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    kit_jobs::enqueue(
        &mut *tx,
        kit_jobs::Job::new(
            CONTACT_CHANGED_BY_STAFF,
            json!({"notice_id": notice, "user_id": target, "kind": kind}),
        )
        .dedupe_key(format!("{CONTACT_CHANGED_BY_STAFF}:{notice}")),
    )
    .await
    .map_err(db_err)?;

    let masked_old = old.as_deref().map(|v| masked(kind, v));
    let masked_new = new.masked();
    // The KYC level is only recorded (never gating here); a port failure just leaves it out.
    let level = match auth.0.kyc.as_deref() {
        Some(k) => {
            // In a savepoint: a failed statement would otherwise abort this whole transaction.
            let mut sp = tx.begin().await.map_err(db_err)?;
            let level = k.level(&mut sp, target).await.ok();
            if level.is_some() {
                sp.commit().await.map_err(db_err)?;
            } else {
                sp.rollback().await.map_err(db_err)?;
            }
            level
        }
        None => None,
    };
    let mut detail = json!({
        "kind": kind,
        "from": masked_old,
        "to": masked_new,
        "reason": reason,
        "sessions_revoked": revoked,
        "notice_email": notify_email.is_some(),
    });
    if let Some(l) = level {
        detail["kyc_level"] = json!(l);
    }
    audit(
        &mut tx,
        caller.user,
        "user.contact_change",
        "user",
        target,
        detail,
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    // Ids and the kind only: never a value, never the reason.
    tracing::info!(actor = %caller.user, user_id = %target, kind, "contact changed by staff");
    Ok(Json(ContactChanged {
        kind: kind.to_owned(),
        previous_masked: masked_old,
        current_masked: masked_new,
        sessions_revoked: revoked,
    }))
}

/// Masked form of a stored value of `kind`.
fn masked(kind: &str, value: &str) -> String {
    match kind {
        "phone" => Identifier::Phone(value.to_owned()).masked(),
        _ => Identifier::Email(value.to_owned()).masked(),
    }
}

/// [`ports::users::ContactNoticePort`]: the mailer reads the address of a pending notice and
/// erases it once the mail is handled.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContactNotices;

#[async_trait::async_trait]
impl ports::users::ContactNoticePort for ContactNotices {
    async fn pending(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        notice_id: Uuid,
        user: Uuid,
    ) -> Result<Option<ports::users::ContactNotice>, ports::PortError> {
        let row: Option<(Uuid, String, Option<String>)> = kit_db::sqlx::query_as(
            "SELECT user_id, kind, email FROM auth.contact_notices
              WHERE id = $1 AND user_id = $2 AND done_at IS NULL",
        )
        .bind(notice_id)
        .bind(user)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(
            row.map(|(user_id, kind, email)| ports::users::ContactNotice {
                user_id,
                kind,
                email,
            }),
        )
    }

    async fn complete(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        notice_id: Uuid,
    ) -> Result<(), ports::PortError> {
        kit_db::sqlx::query(
            "UPDATE auth.contact_notices SET email = NULL, done_at = COALESCE(done_at, now())
              WHERE id = $1",
        )
        .bind(notice_id)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}
