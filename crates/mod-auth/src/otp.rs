//! OTP request / verify.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use serde_json::{Value, json};

use crate::{
    Auth, Identifier, OtpIdentifier, OtpRequested, OtpVerify, crypto, me, ratelimit, session,
};

fn parse(id: &OtpIdentifier) -> Result<Identifier, ApiError> {
    match id {
        OtpIdentifier::Phone { phone } => crate::normalize_phone(phone)
            .map(Identifier::Phone)
            .ok_or_else(|| invalid("phone")),
        OtpIdentifier::Email { email } => crate::normalize_email(email)
            .map(Identifier::Email)
            .ok_or_else(|| invalid("email")),
    }
}

fn invalid(field: &str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "identifier_invalid",
        "Invalid identifier",
    )
    .field(field, "identifier_invalid")
}

/// Whether the OTP channel of `id` (`sms` for a phone, `email` for an address) is enabled.
pub fn channel_allowed(channels: &[String], id: &Identifier) -> bool {
    channels.iter().any(|c| c == id.channel())
}

fn channel_unavailable(id: &Identifier) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "channel_unavailable",
        "This sign-in channel is not available",
    )
    .field(id.kind(), "channel_unavailable")
}

/// Rate-limit keys never contain the identifier in clear.
fn subject(id: &Identifier) -> String {
    let h = crypto::sha256(format!("{}:{}", id.kind(), id.value()).as_bytes());
    h.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn code_hash(auth: &Auth, challenge: Uuid, code: &str) -> Vec<u8> {
    crypto::keyed_hash(
        &auth.config().server_key,
        &[b"otp", challenge.as_bytes(), code.as_bytes()],
    )
}

pub(crate) async fn request<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<OtpIdentifier>,
) -> Result<Json<OtpRequested>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let id = parse(&body)?;
    issue(&auth, &headers, &id, LOGIN).await.map(Json)
}

/// What a code was asked for; a code only completes the flow it was issued for.
pub(crate) const LOGIN: &str = "login";
pub(crate) const CONTACT_CHANGE: &str = "contact_change";
pub(crate) const ACCOUNT_DELETION: &str = "account_deletion";

/// Checks the channel and the rate limits, stores a fresh code for `id` and sends it. The
/// answer depends on the channel only, never on whether an account exists. Shared by sign-in
/// and the contact change (decisions §44.1).
pub(crate) async fn issue(
    auth: &Auth,
    headers: &HeaderMap,
    id: &Identifier,
    purpose: &'static str,
) -> Result<OtpRequested, ApiError> {
    if !channel_allowed(&auth.config().otp_channels, id) {
        return Err(channel_unavailable(id));
    }
    let p = auth.config().otp.clone();
    let ip = session::client_ip(auth, headers);
    let sub = subject(id);
    ratelimit::hit(auth.db(), &format!("otp-ip:{ip}"), 3600, p.per_ip_per_hour).await?;
    ratelimit::hit(auth.db(), &format!("otp-cool:{sub}"), p.cooldown_seconds, 1).await?;
    ratelimit::hit(
        auth.db(),
        &format!("otp-id:{sub}"),
        3600,
        p.per_identifier_per_hour,
    )
    .await?;

    let code = p
        .fixed_code
        .clone()
        .unwrap_or_else(|| crypto::numeric_code(p.length));
    let challenge = kit_db::new_id();
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    // Only the newest code of an identifier and purpose is valid.
    kit_db::sqlx::query(
        "UPDATE auth.otp_challenges SET consumed_at = now()
         WHERE kind = $1 AND value = $2 AND purpose = $3 AND consumed_at IS NULL",
    )
    .bind(id.kind())
    .bind(id.value())
    .bind(purpose)
    .execute(&mut *tx)
    .await
    .map_err(session::db_err)?;
    kit_db::sqlx::query(
        "INSERT INTO auth.otp_challenges (id, kind, value, code_hash, expires_at, purpose)
         VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5), $6)",
    )
    .bind(challenge)
    .bind(id.kind())
    .bind(id.value())
    .bind(code_hash(auth, challenge, &code))
    .bind(p.ttl_seconds as f64)
    .bind(purpose)
    .execute(&mut *tx)
    .await
    .map_err(session::db_err)?;
    tx.commit().await.map_err(session::db_err)?;

    if let Err(e) = auth.0.sender.send(id, &code).await {
        // Same answer either way (no enumeration); delivery problems are alerted from logs.
        tracing::error!(channel = id.channel(), error = %e, "otp delivery failed");
    }
    Ok(OtpRequested {
        cooldown_seconds: p.cooldown_seconds,
        expires_in: p.ttl_seconds,
        length: p.length,
        channel: id.channel().into(),
    })
}

fn otp_error(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, code).field("code", code)
}

pub(crate) async fn verify<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<OtpVerify>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let id = parse(&body.identifier)?;
    let p = auth.config().otp.clone();
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(
        auth.db(),
        &format!("otp-verify-ip:{ip}"),
        3600,
        p.per_ip_per_hour * 4,
    )
    .await?;

    let tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let mut tx = consume(&auth, tx, &id, &body.code, LOGIN).await?;

    // Find or create the user for this identity. Blocked or deleted accounts get the same
    // answer as a wrong code.
    let Some(user_id) =
        crate::account::find_or_create_customer(&mut tx, id.kind(), id.value(), None).await?
    else {
        return Err(otp_error("otp_invalid"));
    };
    tx.commit().await.map_err(session::db_err)?;

    let token = session::create(&auth, user_id, "customer", &headers).await?;
    let me = me::build_me(&auth, user_id, "customer").await?;
    Ok((session::session_cookies(&auth, &token), Json(me)).into_response())
}

/// Checks `code` against the newest open challenge of `id` issued for `purpose` and consumes it. A wrong code counts
/// an attempt (committed) and answers 422 `otp_invalid`; none open, expired or too many attempts
/// answer 422 `otp_expired`. Returns the transaction with the challenge consumed; dropping it
/// without commit leaves the challenge open.
pub(crate) async fn consume(
    auth: &Auth,
    mut tx: kit_db::sqlx::Transaction<'static, kit_db::sqlx::Postgres>,
    id: &Identifier,
    code: &str,
    purpose: &'static str,
) -> Result<kit_db::sqlx::Transaction<'static, kit_db::sqlx::Postgres>, ApiError> {
    let p = auth.config().otp.clone();
    let row: Option<(Uuid, Vec<u8>, i32, DateTime<Utc>)> = kit_db::sqlx::query_as(
        "SELECT id, code_hash, attempts, expires_at FROM auth.otp_challenges
         WHERE kind = $1 AND value = $2 AND purpose = $3 AND consumed_at IS NULL
         ORDER BY created_at DESC LIMIT 1 FOR UPDATE",
    )
    .bind(id.kind())
    .bind(id.value())
    .bind(purpose)
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    let Some((challenge, hash, attempts, expires_at)) = row else {
        return Err(otp_error("otp_expired"));
    };
    if expires_at <= Utc::now() || attempts >= p.max_attempts {
        return Err(otp_error("otp_expired"));
    }
    let code = normalize_digits(code);
    if !crypto::ct_eq(&code_hash(auth, challenge, &code), &hash) {
        kit_db::sqlx::query("UPDATE auth.otp_challenges SET attempts = attempts + 1 WHERE id = $1")
            .bind(challenge)
            .execute(&mut *tx)
            .await
            .map_err(session::db_err)?;
        tx.commit().await.map_err(session::db_err)?;
        return Err(otp_error("otp_invalid"));
    }
    kit_db::sqlx::query("UPDATE auth.otp_challenges SET consumed_at = now() WHERE id = $1")
        .bind(challenge)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    Ok(tx)
}

/// Persian / Arabic-Indic digits to ASCII.
fn normalize_digits(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '0'..='9' => Some(c),
            '\u{06F0}'..='\u{06F9}' => char::from_u32(c as u32 - 0x06F0 + 0x30),
            '\u{0660}'..='\u{0669}' => char::from_u32(c as u32 - 0x0660 + 0x30),
            _ => None,
        })
        .collect()
}

pub(crate) fn requested_example() -> Value {
    json!({"cooldown_seconds": 60, "expires_in": 120, "length": 6, "channel": "sms"})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_policy_depends_on_the_channel_only() {
        let email_only = vec!["email".to_string()];
        let both = vec!["email".to_string(), "sms".to_string()];
        let phone = |n: &str| Identifier::Phone(n.into());
        let email = |n: &str| Identifier::Email(n.into());
        // Same verdict for any identifier of a channel (known or unknown account alike).
        assert!(!channel_allowed(&email_only, &phone("+989121234567")));
        assert!(!channel_allowed(&email_only, &phone("+989351112233")));
        assert!(channel_allowed(&email_only, &email("a@example.com")));
        assert!(channel_allowed(&email_only, &email("b@example.org")));
        assert!(channel_allowed(&both, &phone("+989121234567")));
        assert!(!channel_allowed(&[], &email("a@example.com")));
    }
}
