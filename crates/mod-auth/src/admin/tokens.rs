//! API tokens of another staff account: list and revoke (`staff.manage` + `guard_staff`).
//!
//! Same rules as every action on a staff account: the caller also needs every permission the
//! target holds, and cannot act on themselves (they use `/me/api-tokens`). Never returns a
//! secret; revoking writes an `auth.admin_audit` row (token id only) in the same transaction.

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use kit_http::{ApiError, Path};
use serde_json::json;

use super::users::{Target, guard_staff, lock_target};
use super::{Caller, STAFF_MANAGE, audit, parse_id, self_denied};
use crate::api_tokens::{ApiTokenList, list_for, revoke_one};
use crate::{Auth, session::db_err};

pub(crate) async fn list<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<ApiTokenList>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    let is_staff: Option<bool> = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = u.id)
           FROM auth.users u WHERE u.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let t = Target {
        status: String::new(),
        is_staff: is_staff.ok_or_else(ApiError::not_found)?,
    };
    guard_staff(&auth, &mut conn, &caller, id, &t).await?;
    Ok(Json(list_for(&mut conn, id).await?))
}

pub(crate) async fn revoke<S>(
    State(s): State<S>,
    caller: Caller,
    Path((id, token_id)): Path<(String, String)>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    let token_id = parse_id(&token_id)?;
    if id == caller.user {
        return Err(self_denied());
    }
    let (mut tx, caller) = caller.begin(&auth, STAFF_MANAGE, Some(id)).await?;
    let t = lock_target(&mut tx, id).await?;
    guard_staff(&auth, &mut tx, &caller, id, &t).await?;
    match revoke_one(&mut tx, id, token_id).await? {
        None => return Err(ApiError::not_found()),
        Some(true) => {
            let kind = if t.is_staff { "staff" } else { "user" };
            audit(
                &mut tx,
                caller.user,
                "api_token.revoke",
                kind,
                id,
                json!({"token_id": token_id}),
            )
            .await?;
        }
        Some(false) => {}
    }
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
