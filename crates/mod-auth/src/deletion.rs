//! Account deletion request and data export (decisions §79, AUTH-31).
//!
//! * The customer files a request with a fresh one-time code (purpose `account_deletion`, sent to
//!   one of their own verified contacts; a login or contact-change code cannot complete it). The
//!   request is refused while another module reports a blocker (open orders, unpaid invoices, a
//!   wallet balance, a reseller credit debt), each with its own error code. Nothing happens to
//!   the account until staff approve.
//! * Staff with `users.delete.manage` approve or reject (`admin::deletion`). Approval runs every
//!   module's [`AccountDataPort::anonymise`] and this module's own erasure in **one transaction**,
//!   then marks the user `deleted`. The user row stays as a tombstone: orders, invoices and ledger
//!   rows keep the same id (decisions §7).
//! * `GET /me/export` hands the customer a JSON copy of their own data, assembled from this module
//!   and every port, at most once an hour.
//!
//! Logs carry ids and codes only: never a name, a contact, a code or a reason.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{FromRef, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::{ApiError, JsonBody};
use ports::account::{AccountDataPort, DeletionBlocker};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Auth, Identifier, OtpRequested, SessionInfo, otp, ratelimit, session};

/// Wrong-or-right attempts at confirming a deletion, per customer and hour.
const CONFIRM_PER_HOUR: i64 = 10;
/// One export per customer and hour.
const EXPORT_WINDOW_SECS: i64 = 3600;
/// Version of the export document layout.
pub const EXPORT_VERSION: u32 = 1;

// ---- bodies ---------------------------------------------------------------------------------

/// `POST /me/deletion-request`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeletionRequestCreate {
    /// The one-time code sent by `POST /me/deletion-request/otp`.
    pub code: String,
}

/// The caller's deletion request as the customer sees it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DeletionRequestStatus {
    /// `none` (nothing open: never asked, or cancelled), `pending` (waiting for staff) or
    /// `rejected` (staff said no; `reason` says why). An approved request ends the account, so
    /// nobody can read that state.
    pub status: String,
    #[serde(default)]
    pub id: Option<Uuid>,
    #[serde(default)]
    pub requested_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub decided_at: Option<DateTime<Utc>>,
    /// The staff member's reason, only for `rejected`.
    #[serde(default)]
    pub reason: Option<String>,
}

pub(crate) fn status_example() -> Value {
    json!({"status": "pending", "id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11",
           "requested_at": "2026-12-15T09:30:00Z", "decided_at": null, "reason": null})
}

/// The export document. Besides these keys it carries one key per module section (`orders`,
/// `invoices`, `wallet`, `tickets`, `kyc`, `cards`); each module lists only the caller's rows.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AccountExport {
    /// Layout version of this document.
    pub version: u32,
    pub generated_at: DateTime<Utc>,
    pub user_id: Uuid,
    pub profile: ExportProfile,
    /// Module sections by key.
    #[serde(flatten)]
    pub sections: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ExportProfile {
    pub display_name: Option<String>,
    pub locale: Option<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub identities: Vec<ExportIdentity>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ExportIdentity {
    /// `phone`, `email`, `google` or `telegram`.
    pub kind: String,
    pub value: String,
    pub verified_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

pub(crate) fn export_example() -> Value {
    json!({
        "version": 1,
        "generated_at": "2026-12-15T09:30:00Z",
        "user_id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11",
        "profile": {"display_name": "Sara", "locale": "fa", "status": "active",
                    "created_at": "2026-01-02T10:00:00Z",
                    "identities": [{"kind": "phone", "value": "+989121234567",
                                    "verified_at": "2026-01-02T10:00:00Z",
                                    "created_at": "2026-01-02T10:00:00Z"}]},
        "orders": {"rows": [], "truncated": false},
        "invoices": {"rows": [], "truncated": false},
        "wallet": {"rows": [], "balances": [], "truncated": false},
        "tickets": {"rows": [], "truncated": false},
        "kyc": {"status": "none", "level": 0},
        "cards": []
    })
}

// ---- errors ---------------------------------------------------------------------------------

pub(crate) fn blocker_error(b: DeletionBlocker) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, b.code(), b.code())
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "deletion_unavailable",
        "deletion_unavailable",
    )
    .retry_after(60)
}

fn staff_account() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "deletion_staff_account",
        "deletion_staff_account",
    )
}

fn already_requested() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "deletion_already_requested",
        "deletion_already_requested",
    )
}

/// The caller's customer session (a staff session or an API token is refused).
fn customer_session(req: &Request) -> Result<SessionInfo, ApiError> {
    let s = req
        .extensions()
        .get::<SessionInfo>()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })?;
    if s.kind != "customer" {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "customer_session_required",
            "customer_session_required",
        ));
    }
    Ok(s)
}

// ---- shared core ------------------------------------------------------------------------------

/// The first blocker any module reports. A failing port refuses (503): a deletion is never
/// approved on a guess.
pub(crate) async fn first_blocker(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Option<DeletionBlocker>, ApiError> {
    for port in &auth.0.account_data {
        match port.deletion_blocker(&mut *conn, user).await {
            Ok(Some(b)) => return Ok(Some(b)),
            Ok(None) => {}
            Err(e) => {
                tracing::error!(user_id = %user, error = %e, "deletion blocker check failed");
                return Err(unavailable());
            }
        }
    }
    Ok(None)
}

/// Whether the account has staff credentials or holds a staff role. Staff are never deleted here.
pub(crate) async fn is_staff(conn: &mut PgConnection, user: Uuid) -> Result<bool, ApiError> {
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id
                         WHERE ur.user_id = $1 AND r.staff)
             OR EXISTS (SELECT 1 FROM auth.staff_credentials sc WHERE sc.user_id = $1)",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(session::db_err)
}

/// The verified contact a deletion code goes to: the first of the configured OTP channels the
/// customer has a verified identity for (`sms` = phone, `email`). The same choice at request and
/// at confirmation, so the code and its check always meet.
async fn otp_target(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Identifier, ApiError> {
    let rows: Vec<(String, String)> = kit_db::sqlx::query_as(
        "SELECT kind, value FROM auth.identities
          WHERE user_id = $1 AND verified_at IS NOT NULL AND kind IN ('phone', 'email')
          ORDER BY created_at",
    )
    .bind(user)
    .fetch_all(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let find = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
    for channel in &auth.config().otp_channels {
        let id = match channel.as_str() {
            "sms" => find("phone").map(Identifier::Phone),
            "email" => find("email").map(Identifier::Email),
            _ => None,
        };
        if let Some(id) = id {
            return Ok(id);
        }
    }
    Err(ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "channel_unavailable",
        "No verified contact can receive a code",
    ))
}

/// Locks the user row and returns its status.
async fn lock_user(conn: &mut PgConnection, user: Uuid) -> Result<String, ApiError> {
    kit_db::sqlx::query_scalar("SELECT status FROM auth.users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .fetch_optional(&mut *conn)
        .await
        .map_err(session::db_err)?
        .ok_or_else(ApiError::not_found)
}

/// Erases this module's personal data of `user` and turns the row into a tombstone: identities
/// (phone, e-mail, Telegram, Google), sessions, tokens, pending sign-in state, roles, the
/// display name and the locale. The user row stays (status `deleted`).
pub(crate) async fn erase_user(conn: &mut PgConnection, user: Uuid) -> Result<(), ApiError> {
    // One-time codes addressed to the identities that are about to go.
    kit_db::sqlx::query(
        "DELETE FROM auth.otp_challenges
          WHERE (kind, value) IN (SELECT kind, value FROM auth.identities WHERE user_id = $1)",
    )
    .bind(user)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    // Outbox (decisions §112): tell the social channel the Telegram link is gone. Only when there
    // was one; the event holds the user id and nothing else.
    let had_telegram: Option<(i32,)> = kit_db::sqlx::query_as(
        "SELECT 1 FROM auth.identities WHERE user_id = $1 AND kind = 'telegram' LIMIT 1",
    )
    .bind(user)
    .fetch_optional(&mut *conn)
    .await
    .map_err(session::db_err)?;
    if had_telegram.is_some() {
        kit_jobs::enqueue(
            &mut *conn,
            kit_jobs::Job::new(
                crate::account::TELEGRAM_UNLINKED,
                serde_json::json!({"user_id": user}),
            )
            .dedupe_key(format!("{}:{user}", crate::account::TELEGRAM_UNLINKED)),
        )
        .await
        .map_err(session::db_err)?;
    }
    for sql in [
        "DELETE FROM auth.sessions WHERE user_id = $1",
        "DELETE FROM auth.api_tokens WHERE user_id = $1",
        "DELETE FROM auth.staff_challenges WHERE user_id = $1",
        "DELETE FROM auth.google_logins WHERE user_id = $1",
        "DELETE FROM auth.identities WHERE user_id = $1",
        "DELETE FROM auth.user_roles WHERE user_id = $1",
        // A staff-made contact change may still hold the old e-mail until its mail is handled.
        "UPDATE auth.contact_notices SET email = NULL, done_at = COALESCE(done_at, now())
          WHERE user_id = $1 AND done_at IS NULL",
    ] {
        kit_db::sqlx::query(sql)
            .bind(user)
            .execute(&mut *conn)
            .await
            .map_err(session::db_err)?;
    }
    kit_db::sqlx::query(
        "UPDATE auth.users SET display_name = NULL, locale = NULL, avatar_media_id = NULL, status = 'deleted',
                deleted_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(user)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok(())
}

/// Runs every module's anonymisation on the caller's transaction.
pub(crate) async fn anonymise_everywhere(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<(), ApiError> {
    for port in &auth.0.account_data {
        if let Err(e) = port.anonymise(&mut *conn, user).await {
            tracing::error!(user_id = %user, error = %e, "account anonymisation failed");
            return Err(unavailable());
        }
    }
    Ok(())
}

type RequestRow = (
    Uuid,
    String,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Option<String>,
);

fn view(row: Option<RequestRow>) -> DeletionRequestStatus {
    match row {
        // A cancelled request is as good as none.
        Some((id, status, requested_at, decided_at, reason))
            if status == "pending" || status == "rejected" =>
        {
            DeletionRequestStatus {
                status,
                id: Some(id),
                requested_at: Some(requested_at),
                decided_at,
                reason,
            }
        }
        _ => DeletionRequestStatus {
            status: "none".into(),
            id: None,
            requested_at: None,
            decided_at: None,
            reason: None,
        },
    }
}

async fn latest(conn: &mut PgConnection, user: Uuid) -> Result<DeletionRequestStatus, ApiError> {
    let row: Option<RequestRow> = kit_db::sqlx::query_as(
        "SELECT id, status, requested_at, decided_at, reason FROM auth.deletion_requests
          WHERE user_id = $1 ORDER BY requested_at DESC, id DESC LIMIT 1",
    )
    .bind(user)
    .fetch_optional(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok(view(row))
}

// ---- customer endpoints -----------------------------------------------------------------------

/// `POST /me/deletion-request/otp`: sends the confirmation code. Refused up front for staff
/// accounts, for a customer who already has an open request, and for any blocker.
pub(crate) async fn request_otp<S>(
    State(state): State<S>,
    headers: HeaderMap,
    req: Request,
) -> Result<Json<OtpRequested>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = customer_session(&req)?;
    let id = {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        if is_staff(&mut conn, me.user_id).await? {
            return Err(staff_account());
        }
        if latest(&mut conn, me.user_id).await?.status == "pending" {
            return Err(already_requested());
        }
        if let Some(b) = first_blocker(&auth, &mut conn, me.user_id).await? {
            return Err(blocker_error(b));
        }
        otp_target(&auth, &mut conn, me.user_id).await?
    };
    otp::issue(&auth, &headers, &id, otp::ACCOUNT_DELETION)
        .await
        .map(Json)
}

/// `POST /me/deletion-request`: checks the code and records the request.
pub(crate) async fn create<S>(
    State(state): State<S>,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::extract::FromRequest;
    let auth = Auth::from_ref(&state);
    let me = customer_session(&req)?;
    let JsonBody(body) = JsonBody::<DeletionRequestCreate>::from_request(req, &()).await?;
    let p = auth.config().otp.clone();
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(
        auth.db(),
        &format!("otp-verify-ip:{ip}"),
        3600,
        p.per_ip_per_hour * 4,
    )
    .await?;
    ratelimit::hit(
        auth.db(),
        &format!("deletion-confirm:{}", me.user_id),
        3600,
        CONFIRM_PER_HOUR,
    )
    .await?;

    let target = {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        otp_target(&auth, &mut conn, me.user_id).await?
    };
    let tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    // The code first: nothing about the account's state is revealed to a caller without it. A
    // refusal below drops the transaction, so the code is not used up.
    let mut tx = otp::consume(&auth, tx, &target, &body.code, otp::ACCOUNT_DELETION).await?;

    if lock_user(&mut tx, me.user_id).await? != "active" {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "account_blocked",
            "account_blocked",
        ));
    }
    if is_staff(&mut tx, me.user_id).await? {
        return Err(staff_account());
    }
    if latest(&mut tx, me.user_id).await?.status == "pending" {
        return Err(already_requested());
    }
    if let Some(b) = first_blocker(&auth, &mut tx, me.user_id).await? {
        tracing::info!(user_id = %me.user_id, code = b.code(), "deletion request refused");
        return Err(blocker_error(b));
    }
    let id = kit_db::new_id();
    let inserted =
        kit_db::sqlx::query("INSERT INTO auth.deletion_requests (id, user_id) VALUES ($1, $2)")
            .bind(id)
            .bind(me.user_id)
            .execute(&mut *tx)
            .await;
    if let Err(e) = inserted {
        if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505") {
            return Err(already_requested());
        }
        return Err(session::db_err(e));
    }
    let out = latest(&mut tx, me.user_id).await?;
    tx.commit().await.map_err(session::db_err)?;
    tracing::info!(user_id = %me.user_id, request_id = %id, "deletion requested");
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

/// `GET /me/deletion-request`.
pub(crate) async fn get<S>(
    State(state): State<S>,
    req: Request,
) -> Result<Json<DeletionRequestStatus>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = customer_session(&req)?;
    let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
    Ok(Json(latest(&mut conn, me.user_id).await?))
}

/// `DELETE /me/deletion-request`: cancels the open request. 404 when there is none (also when
/// staff decided it a moment earlier).
pub(crate) async fn cancel<S>(State(state): State<S>, req: Request) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = customer_session(&req)?;
    let done: Option<Uuid> = kit_db::sqlx::query_scalar(
        "UPDATE auth.deletion_requests SET status = 'cancelled', cancelled_at = now()
          WHERE user_id = $1 AND status = 'pending' RETURNING id",
    )
    .bind(me.user_id)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    match done {
        Some(id) => {
            tracing::info!(user_id = %me.user_id, request_id = %id, "deletion request cancelled");
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        None => Err(ApiError::not_found()),
    }
}

// ---- export -----------------------------------------------------------------------------------

/// `GET /me/export`: the caller's own data as a JSON download, once an hour. Everything is read
/// in one repeatable-read, read-only transaction, so the sections agree with each other.
pub(crate) async fn export<S>(State(state): State<S>, req: Request) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = customer_session(&req)?;
    // Counted before the work, so a failing export cannot be retried in a loop either.
    ratelimit::hit(
        auth.db(),
        &format!("me-export:{}", me.user_id),
        EXPORT_WINDOW_SECS,
        1,
    )
    .await?;

    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    kit_db::sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    let profile = profile_of(&mut tx, me.user_id).await?;
    let mut sections = BTreeMap::new();
    for port in &auth.0.account_data {
        let parts = port.export(&mut tx, me.user_id).await.map_err(|e| {
            tracing::error!(user_id = %me.user_id, error = %e, "export section failed");
            ApiError::internal()
        })?;
        for part in parts {
            if part.key == "profile" || sections.insert(part.key.to_owned(), part.data).is_some() {
                tracing::error!(key = part.key, "export section key collides");
                return Err(ApiError::internal());
            }
        }
    }
    // Nothing was written; the transaction only gave the reads one snapshot.
    tx.rollback().await.map_err(session::db_err)?;

    let doc = AccountExport {
        version: EXPORT_VERSION,
        generated_at: Utc::now(),
        user_id: me.user_id,
        profile,
        sections,
    };
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| {
        tracing::error!(error = %e, "export serialisation failed");
        ApiError::internal()
    })?;
    tracing::info!(user_id = %me.user_id, bytes = bytes.len(), "data export served");
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"account-export.json\""),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        bytes,
    )
        .into_response())
}

/// kind, value, verified at, created at.
type IdentityRow = (String, String, Option<DateTime<Utc>>, DateTime<Utc>);

async fn profile_of(conn: &mut PgConnection, user: Uuid) -> Result<ExportProfile, ApiError> {
    let (display_name, locale, status, created_at): (
        Option<String>,
        Option<String>,
        String,
        DateTime<Utc>,
    ) = kit_db::sqlx::query_as(
        "SELECT display_name, locale, status, created_at FROM auth.users WHERE id = $1",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let rows: Vec<IdentityRow> = kit_db::sqlx::query_as(
        "SELECT kind, value, verified_at, created_at FROM auth.identities
              WHERE user_id = $1 ORDER BY created_at, id",
    )
    .bind(user)
    .fetch_all(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok(ExportProfile {
        display_name,
        locale,
        status,
        created_at,
        identities: rows
            .into_iter()
            .map(|(kind, value, verified_at, created_at)| ExportIdentity {
                kind,
                value,
                verified_at,
                created_at,
            })
            .collect(),
    })
}

impl Auth {
    /// Adds a module's [`AccountDataPort`] (deletion blockers, anonymisation, export section).
    /// Ports run in the order they were added; the first blocker wins. Without any port nothing
    /// blocks a deletion and the export holds the profile only (tests, development). Call while
    /// building the state, before cloning.
    pub fn with_account_data(mut self, port: std::sync::Arc<dyn AccountDataPort>) -> Self {
        if let Some(inner) = std::sync::Arc::get_mut(&mut self.0) {
            inner.account_data.push(port);
        }
        self
    }
}
