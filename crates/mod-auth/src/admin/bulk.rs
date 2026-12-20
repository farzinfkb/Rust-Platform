//! Bulk customer edits (CRM-09, decisions §114): block and unblock for up to 100 accounts.
//!
//! Every account runs in its own transaction through `change_status_in_tx`, the code of the
//! single block / unblock routes (same checks, session revocation and audit rows), so one failure
//! never rolls back another. Staff accounts are never touched here.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};

use super::users::{Change, Outcome, StatusEdit, change_status_in_tx, clean_reason};
use super::{
    Caller, CustomerBulkAction, CustomerBulkItem, CustomerBulkRequest, CustomerBulkResult,
    CustomerBulkStatus, USERS_MANAGE, denied,
};
use crate::Auth;
use crate::session::db_err;

/// Most ids in one call.
pub(crate) const BULK_MAX: usize = 100;

/// The permission the single route of the action requires.
fn permission(action: CustomerBulkAction) -> &'static str {
    match action {
        CustomerBulkAction::Block | CustomerBulkAction::Unblock => USERS_MANAGE,
    }
}

fn validate(body: &CustomerBulkRequest) -> Result<Option<String>, ApiError> {
    if body.ids.is_empty() {
        return Err(ApiError::validation().field("ids", "field_required"));
    }
    if body.ids.len() > BULK_MAX {
        return Err(ApiError::validation().field("ids", "bulk_too_many_customers"));
    }
    let mut seen = BTreeSet::new();
    if !body.ids.iter().all(|id| seen.insert(*id)) {
        return Err(ApiError::validation().field("ids", "bulk_duplicate_ids"));
    }
    match body.action {
        CustomerBulkAction::Block => clean_reason(body.reason.clone()),
        CustomerBulkAction::Unblock if body.reason.is_some() => {
            Err(ApiError::validation().field("reason", "field_invalid"))
        }
        CustomerBulkAction::Unblock => Ok(None),
    }
}

async fn run_one(
    auth: &Auth,
    caller: &Caller,
    id: Uuid,
    action: CustomerBulkAction,
    reason: &Option<String>,
) -> Result<Outcome, ApiError> {
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let edit = StatusEdit {
        change: match action {
            CustomerBulkAction::Block => Change::Block,
            CustomerBulkAction::Unblock => Change::Unblock,
        },
        staff_endpoint: false,
        customers_only: true,
        reason: reason.clone(),
    };
    let out = change_status_in_tx(auth, &mut tx, caller, id, &edit).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(out)
}

pub(crate) async fn bulk<S>(
    State(s): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<CustomerBulkRequest>,
) -> Result<Json<CustomerBulkResult>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    // The action's own permission, checked before anything runs (the route gate is the common one).
    if !caller.has(permission(body.action)) {
        return Err(denied());
    }
    let reason = validate(&body)?;
    let mut results = Vec::with_capacity(body.ids.len());
    for id in body.ids {
        let (status, code) = match run_one(&auth, &caller, id, body.action, &reason).await {
            Ok(Outcome::Changed) => (CustomerBulkStatus::Ok, None),
            Ok(Outcome::Unchanged) => (CustomerBulkStatus::Unchanged, None),
            Err(e) if e.status == StatusCode::NOT_FOUND => (CustomerBulkStatus::NotFound, None),
            Err(e) => (
                CustomerBulkStatus::Invalid,
                Some(if e.status == StatusCode::INTERNAL_SERVER_ERROR {
                    "internal".to_owned()
                } else {
                    e.code.to_owned()
                }),
            ),
        };
        results.push(CustomerBulkItem { id, status, code });
    }
    Ok(Json(CustomerBulkResult { results }))
}
