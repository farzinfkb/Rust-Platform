//! OTP request / verify.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use kit_db::{Uuid, sqlx::PgConnection};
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
pub(crate) fn channel_allowed(channels: &[String], id: &Identifier) -> bool {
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

/// The identifier in a rate-limit key: a keyed hash, so the table does not reveal phone numbers.
pub(crate) fn subject(auth: &Auth, id: &Identifier) -> String {
    crypto::keyed_tag(
        &auth.config().server_key,
        &[
            b"rate-identifier",
            id.kind().as_bytes(),
            id.value().as_bytes(),
        ],
    )
}

pub(crate) fn code_hash(auth: &Auth, challenge: Uuid, code: &str) -> Vec<u8> {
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
    issue(&auth, &headers, &id, LOGIN, None).await.map(Json)
}

/// Open codes of one identifier that a check looks at, newest first. The hourly request limit keeps
/// the real number far lower.
const MAX_OPEN: i64 = 20;

/// Code requests for one identifier per hour over all networks, as a multiple of
/// [`OtpPolicy::per_identifier_per_hour`](crate::OtpPolicy::per_identifier_per_hour).
const CEILING_FACTOR: i64 = 3;

/// Window of the limit on wrong codes.
const GUESS_WINDOW: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Comparisons of a wrong code with an open one, for one identifier in a window over all unknown
/// networks: a guess at three open codes counts three times. With six digits that is a chance of one
/// in 10,000 a day, however many codes are open; without it every new code brings new guesses.
const GUESS_LIMIT: u32 = 100;
/// Wrong codes for one identifier from one unknown network in a window. Far below [`GUESS_LIMIT`], so
/// that a single stranger cannot use that one up and lock the others out. Somebody with three networks
/// can, within minutes: for the rest of the window codes then work only from networks the account was
/// used from. That is the price of the bound on guessing above.
const NETWORK_GUESS_LIMIT: u32 = 10;

/// What a code was asked for; a code only completes the flow it was issued for.
pub(crate) const LOGIN: &str = "login";
pub(crate) const CONTACT_CHANGE: &str = "contact_change";
pub(crate) const ACCOUNT_DELETION: &str = "account_deletion";
pub(crate) const STAFF_LOGIN: &str = "staff_login";

/// Checks the channel and the rate limits, stores a fresh code for `id` and sends it. The
/// answer depends on the channel and the limits, not on whether an account exists, with one exception:
/// a client in a network the account was used from is let through when strangers have used up the limit
/// over all networks. Shared by sign-in and the contact change. `user` is the signed-in user who asked, `None` for a sign-in; only the
/// same user can use the code.
///
/// Codes sent earlier stay valid until they expire: a request needs no proof of anything, so
/// cancelling them would let anyone who knows a phone number keep its owner from signing in.
pub(crate) async fn issue(
    auth: &Auth,
    headers: &HeaderMap,
    id: &Identifier,
    purpose: &'static str,
    user: Option<Uuid>,
) -> Result<OtpRequested, ApiError> {
    if !channel_allowed(&auth.config().otp_channels, id) {
        return Err(channel_unavailable(id));
    }
    let network = limit_requests(auth, headers, id).await?;
    let p = &auth.config().otp;
    let code = new_code(auth);
    let challenge = kit_db::new_id();
    let row = NewCode {
        challenge,
        hash: code_hash(auth, challenge, &code),
        ttl_seconds: p.ttl_seconds,
        purpose,
        user,
        network: &network,
    };
    let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
    store(&mut conn, id, row).await?;
    // Nobody waits for this connection while the code is on its way.
    drop(conn);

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

/// Counts a request for a code to `id`, whatever the code is for, and refuses it over a limit. Returns the tag of the
/// client's network, which goes with the code.
pub(crate) async fn limit_requests(
    auth: &Auth,
    headers: &HeaderMap,
    id: &Identifier,
) -> Result<String, ApiError> {
    let p = &auth.config().otp;
    let network = ratelimit::network_tag(auth, headers);
    let sub = subject(auth, id);
    ratelimit::hit_client(auth, headers, "otp", 3600, p.per_ip_per_hour).await?;
    // Per network first: what these refuse does not count towards the ceiling, so one stranger who
    // knows a phone number cannot use up its owner's requests.
    let from = format!("{sub}:{network}");
    ratelimit::hit(
        auth.db(),
        &format!("otp-cool:{from}"),
        p.cooldown_seconds,
        1,
    )
    .await?;
    ratelimit::hit(
        auth.db(),
        &format!("otp-id:{from}"),
        3600,
        p.per_identifier_per_hour,
    )
    .await?;
    let known = {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        ratelimit::known_network(auth, &mut conn, headers, id.kind(), id.value()).await?
    };
    if !known {
        ratelimit::hit(
            auth.db(),
            &format!("otp-id:{sub}"),
            3600,
            p.per_identifier_per_hour.saturating_mul(CEILING_FACTOR),
        )
        .await?;
    }

    Ok(network)
}

/// A fresh code by the policy.
pub(crate) fn new_code(auth: &Auth) -> String {
    let p = &auth.config().otp;
    p.fixed_code
        .clone()
        .unwrap_or_else(|| crypto::numeric_code(p.length))
}

/// A code to store.
pub(crate) struct NewCode<'a> {
    pub challenge: Uuid,
    pub hash: Vec<u8>,
    pub ttl_seconds: i64,
    pub purpose: &'static str,
    /// The signed-in user who asked; `None` for a sign-in.
    pub user: Option<Uuid>,
    /// Tag of the network that asked.
    pub network: &'a str,
}

pub(crate) async fn store(
    conn: &mut PgConnection,
    id: &Identifier,
    code: NewCode<'_>,
) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "INSERT INTO auth.otp_challenges (id, kind, value, code_hash, expires_at, purpose, user_id, network)
         VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5), $6, $7, $8)",
    )
    .bind(code.challenge)
    .bind(id.kind())
    .bind(id.value())
    .bind(code.hash)
    .bind(code.ttl_seconds as f64)
    .bind(code.purpose)
    .bind(code.user)
    .bind(code.network)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(session::db_err)
}

pub(crate) fn otp_error(code: &'static str) -> ApiError {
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
    limit_checks(&auth, &headers).await?;

    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    crate::account::lock_owner(&mut tx, id.kind(), id.value()).await?;
    let mut tx = consume(&auth, &headers, tx, &id, &body.code, LOGIN, None).await?;

    // Find or create the user for this identity. Blocked or deleted accounts get the same
    // answer as a wrong code.
    let Some((user_id, _)) =
        crate::account::find_or_create_customer(&mut tx, id.kind(), id.value(), None).await?
    else {
        return Err(otp_error("otp_invalid"));
    };
    let token = session::create(&mut tx, &auth, user_id, "customer", &headers).await?;
    let me = me::read(&auth, &mut tx, user_id, "customer").await?;
    tx.commit().await.map_err(session::db_err)?;
    let me = me.with_avatar(&auth).await;
    Ok((
        session::session_cookies(&auth, &token, "customer"),
        Json(me),
    )
        .into_response())
}

/// Every check of a code counts against the client's address, whatever the code is for.
pub(crate) async fn limit_checks(auth: &Auth, headers: &HeaderMap) -> Result<(), ApiError> {
    let limit = auth.config().otp.per_ip_per_hour.saturating_mul(4);
    ratelimit::hit_client(auth, headers, "otp-verify", 3600, limit).await
}

/// Checks `code` against the open challenges of `id` issued for `purpose` to `user`, and consumes
/// them all. Answers 422 `otp_invalid` for a wrong code and 422 `otp_expired` when none is open
/// (never asked, used, expired, or too many attempts); what `staff_code` makes of the two is one answer. Returns the transaction with the challenges
/// consumed; dropping it without commit leaves them open.
///
/// A wrong code counts (committed) on every open challenge, so several valid codes do not give more
/// guesses in total. Guesses from the network that asked for the code and guesses from all others
/// are counted apart, `max_attempts` each: a stranger's guesses cannot kill the owner's code, and
/// the owner may still move from Wi-Fi to mobile data in between.
///
/// Wrong codes also count per identifier over a day, for each network and for all together; past a
/// limit the answer is 429, for the right code too. A network a stored session of the account was last
/// used from has its own count and is not held up by the others.
pub(crate) async fn consume(
    auth: &Auth,
    headers: &HeaderMap,
    mut tx: kit_db::sqlx::Transaction<'static, kit_db::sqlx::Postgres>,
    id: &Identifier,
    code: &str,
    purpose: &'static str,
    user: Option<Uuid>,
) -> Result<kit_db::sqlx::Transaction<'static, kit_db::sqlx::Postgres>, ApiError> {
    let network = ratelimit::network_tag(auth, headers);
    let sub = subject(auth, id);
    let known = ratelimit::known_network(auth, &mut tx, headers, id.kind(), id.value()).await?;
    let (guesses, from_here) = if known {
        (format!("otp-guess:{sub}:{network}"), None)
    } else {
        let from_here = format!("otp-guess-net:{sub}:{network}");
        (format!("otp-guess:{sub}"), Some(from_here))
    };
    // A used code for staff still takes guesses, and matches none. Otherwise the limits would show when the owner of the
    // address has signed in, and so that there is an account.
    let open: Vec<(Uuid, Vec<u8>, bool)> = kit_db::sqlx::query_as(
        "SELECT id, code_hash, consumed_at IS NOT NULL FROM auth.otp_challenges
         WHERE kind = $1 AND value = $2 AND purpose = $3 AND user_id IS NOT DISTINCT FROM $4
           AND (consumed_at IS NULL OR $8) AND expires_at > now()
           AND CASE WHEN network = $7 THEN attempts ELSE other_attempts END < $5
         ORDER BY created_at DESC, id DESC LIMIT $6 FOR UPDATE",
    )
    .bind(id.kind())
    .bind(id.value())
    .bind(purpose)
    .bind(user)
    .bind(auth.config().otp.max_attempts)
    .bind(MAX_OPEN)
    .bind(&network)
    .bind(purpose == STAFF_LOGIN)
    .fetch_all(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if open.is_empty() {
        return Err(otp_error("otp_expired"));
    }
    // Read under the lock on the codes, so parallel guesses at them count one after the other.
    let limits = [
        (from_here.as_deref(), NETWORK_GUESS_LIMIT),
        (Some(guesses.as_str()), GUESS_LIMIT),
    ];
    for (key, limit) in limits {
        let Some(key) = key else { continue };
        if let Some(left) = ratelimit::spent(&mut tx, key, GUESS_WINDOW, limit).await? {
            tracing::warn!(kind = id.kind(), "too many wrong codes for one identifier");
            return Err(ratelimit::limited(left));
        }
    }
    let code = normalize_digits(code);
    // Every hash is compared, so the time does not tell which code was close.
    let hit = open.iter().fold(false, |hit, (challenge, hash, used)| {
        hit | (crypto::ct_eq(&code_hash(auth, *challenge, &code), hash) & !used)
    });
    let ids: Vec<Uuid> = open.into_iter().map(|(challenge, ..)| challenge).collect();
    if !hit {
        kit_db::sqlx::query(
            "UPDATE auth.otp_challenges
                SET attempts = attempts + CASE WHEN network = $2 THEN 1 ELSE 0 END,
                    other_attempts = other_attempts + CASE WHEN network = $2 THEN 0 ELSE 1 END
              WHERE id = ANY($1)",
        )
        .bind(&ids)
        .bind(&network)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
        if let Some(key) = &from_here {
            ratelimit::count(&mut tx, key, GUESS_WINDOW, 1).await?;
        }
        ratelimit::count(&mut tx, &guesses, GUESS_WINDOW, ids.len()).await?;
        tx.commit().await.map_err(session::db_err)?;
        return Err(otp_error("otp_invalid"));
    }
    kit_db::sqlx::query("UPDATE auth.otp_challenges SET consumed_at = now() WHERE id = ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    Ok(tx)
}

/// The digits of a typed code as ASCII: Persian and Arabic digits count, the rest is dropped.
pub(crate) fn normalize_digits(s: &str) -> String {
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
