//! `PATCH /admin/staff/{id}`: another staff member's name and e-mail.

use std::time::Duration;

use axum::{
    Json,
    extract::{FromRef, State},
};
use kit_http::{ApiError, JsonBody, Path};
use serde_json::json;

use super::contact::{PER_HOUR, limit_key};
use super::staff::{staff_name, view};
use super::users::{guard_staff, lock_target};
use super::{AdminStaff, Caller, STAFF_MANAGE, StaffPatch, audit, conflict, parse_id, self_denied};
use crate::{Auth, normalize_email, ratelimit, session::db_err, staff_email};

/// Nobody edits themselves here: the name is `PATCH /me`, and an e-mail changed from a stolen session
/// would shut its owner out.
pub(crate) async fn update<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<StaffPatch>,
) -> Result<Json<AdminStaff>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    if id == caller.user {
        return Err(self_denied());
    }
    let new_email = body
        .email
        .map(|e| {
            normalize_email(&e)
                .ok_or_else(|| ApiError::validation().field("email", "email_invalid"))
        })
        .transpose()?;
    let new_name = body
        .display_name
        .map(|n| staff_name(n.as_deref()))
        .transpose()?;

    let (mut tx, caller) = caller.begin(&auth, STAFF_MANAGE, Some(id)).await?;
    let t = lock_target(&mut tx, id).await?;
    if !t.is_staff {
        return Err(ApiError::not_found());
    }
    guard_staff(&auth, &mut tx, &caller, id, &t).await?;
    if t.status == "deleted" {
        return Err(conflict("invalid_state", "The account is deleted"));
    }
    let (email, name): (String, Option<String>) = kit_db::sqlx::query_as(
        "SELECT c.email, u.display_name FROM auth.staff_credentials c
           JOIN auth.users u ON u.id = c.user_id WHERE u.id = $1 FOR UPDATE OF c",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;

    let mut detail = json!({});
    if let Some(new) = new_name.filter(|n| *n != name) {
        kit_db::sqlx::query(
            "UPDATE auth.users SET display_name = $2, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(new)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // Not the name itself: the audit log keeps no personal data it could never erase.
        detail["display_name_changed"] = json!(true);
    }
    if let Some(new) = new_email.filter(|e| *e != email) {
        // Whoever reads the new mailbox can sign in as this person on the customer side, so it has the
        // limit of a customer's contact.
        let limit = u32::try_from(PER_HOUR).unwrap_or(u32::MAX);
        let hour = Duration::from_secs(3600);
        ratelimit::hit_in(&mut tx, &limit_key(caller.user), hour, limit).await?;
        let revoked = staff_email::change(&auth, &mut tx, id, &email, &new).await?;
        detail["kind"] = json!("email");
        detail["from"] = json!(staff_email::masked(&email));
        detail["to"] = json!(staff_email::masked(&new));
        detail["sessions_revoked"] = json!(revoked);
    }
    if detail != json!({}) {
        audit(&mut tx, caller.user, "staff.update", "staff", id, detail).await?;
    }
    tx.commit().await.map_err(db_err)?;
    view(&auth, id).await.map(Json)
}
