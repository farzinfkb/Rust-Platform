//! Fixed-window rate limits in Postgres (works across server instances).

use std::net::IpAddr;
use std::time::Duration;

use axum::http::HeaderMap;
use kit_db::{Db, sqlx::PgConnection};
use kit_http::ApiError;

use crate::{Auth, crypto, session};

/// The table behind every limit of this module.
pub(crate) const TABLE: &str = "auth.rate_limits";

fn tag(auth: &Auth, what: &[u8], value: &str) -> String {
    crypto::keyed_tag(&auth.config().server_key, &[what, value.as_bytes()])
}

/// The client's address in a rate-limit key, as a keyed hash: the table never holds an address.
/// IPv6 counts per `/64`, because one subscriber can use every address of theirs.
pub(crate) fn client_tag(auth: &Auth, headers: &HeaderMap) -> String {
    tag(
        auth,
        b"rate-client",
        &client_subject(&session::client_ip(auth, headers)),
    )
}

/// The client's network (`/24` or `/48`) in a rate-limit key, hashed the same way.
pub(crate) fn network_tag(auth: &Auth, headers: &HeaderMap) -> String {
    let ip = session::client_ip(auth, headers);
    tag(
        auth,
        b"rate-network",
        &crate::devices::mask_ip(&ip).unwrap_or(ip),
    )
}

/// The client's IPv6 `/48` in a rate-limit key; `None` for IPv4, where one address is one client.
fn ipv6_network_tag(auth: &Auth, headers: &HeaderMap) -> Option<String> {
    session::client_ip(auth, headers)
        .parse::<IpAddr>()
        .is_ok_and(|a| matches!(a, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none()))
        .then(|| network_tag(auth, headers))
}

/// Requests from one IPv6 `/48`, as a multiple of what one client may send: one holder has 65,536 `/64`
/// networks, each a client of its own. Wide, because a mobile operator may put many customers behind
/// one `/48`.
const NETWORK_FACTOR: i64 = 20;

/// Counts a request that anybody may send, per client and, for IPv6, per `/48`.
pub(crate) async fn hit_client(
    auth: &Auth,
    headers: &HeaderMap,
    name: &str,
    window: i64,
    limit: i64,
) -> Result<(), ApiError> {
    let client = client_tag(auth, headers);
    hit(auth.db(), &format!("{name}-ip:{client}"), window, limit).await?;
    if let Some(net) = ipv6_network_tag(auth, headers) {
        let limit = limit.saturating_mul(NETWORK_FACTOR);
        hit(auth.db(), &format!("{name}-net:{net}"), window, limit).await?;
    }
    Ok(())
}

/// Whether a stored session of the account that owns this identity, open or ended, was last used from
/// the client's network. The limits that count over all networks skip such a client: strangers fill those, and its owner
/// must still get in.
pub(crate) async fn known_network(
    auth: &Auth,
    conn: &mut PgConnection,
    headers: &HeaderMap,
    kind: &str,
    value: &str,
) -> Result<bool, ApiError> {
    let Some(prefix) = crate::devices::mask_ip(&session::client_ip(auth, headers)) else {
        return Ok(false);
    };
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.identities i JOIN auth.sessions s ON s.user_id = i.user_id
                         WHERE i.kind = $1 AND i.value = $2 AND s.ip_prefix = $3)",
    )
    .bind(kind)
    .bind(value)
    .bind(prefix)
    .fetch_one(&mut *conn)
    .await
    .map_err(session::db_err)
}

/// Whether `key` already has `limit` hits in its current window: the seconds left of it, or
/// `None` below the limit. Counts nothing.
pub(crate) async fn spent(
    conn: &mut PgConnection,
    key: &str,
    window: Duration,
    limit: u32,
) -> Result<Option<u64>, ApiError> {
    let row: Option<(i32, i64)> = kit_db::sqlx::query_as(
        "SELECT count,
                ceil(extract(epoch FROM window_start + $2 * interval '1 second' - now()))::bigint
           FROM auth.rate_limits
          WHERE key = $1 AND window_start > now() - $2 * interval '1 second'",
    )
    .bind(key)
    .bind(i64::try_from(window.as_secs()).unwrap_or(i64::MAX))
    .fetch_optional(conn)
    .await
    .map_err(session::db_err)?;
    Ok(row
        .filter(|(count, _)| u32::try_from(*count).unwrap_or(0) >= limit)
        .map(|(_, left)| u64::try_from(left).unwrap_or(1).max(1)))
}

/// Counts `times` hits on `key` without refusing anything; [`spent`] does that before.
pub(crate) async fn count(
    conn: &mut PgConnection,
    key: &str,
    window: Duration,
    times: usize,
) -> Result<(), ApiError> {
    kit_db::ratelimit::hit(&mut *conn, TABLE, key, window, u32::MAX)
        .await
        .map_err(session::db_err)?;
    let more = i32::try_from(times.saturating_sub(1)).unwrap_or(i32::MAX);
    if more > 0 {
        kit_db::sqlx::query(
            "UPDATE auth.rate_limits SET count = least(count::bigint + $2, 2147483647)::integer
              WHERE key = $1",
        )
        .bind(key)
        .bind(more)
        .execute(conn)
        .await
        .map_err(session::db_err)?;
    }
    Ok(())
}

fn client_subject(raw: &str) -> String {
    match raw.parse::<IpAddr>() {
        Ok(IpAddr::V6(a)) => match a.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => format!("{:x?}", &a.segments()[..4]),
        },
        Ok(v4) => v4.to_string(),
        Err(_) => raw.to_owned(),
    }
}

/// The 429 every limit of this module answers.
pub(crate) fn limited(retry_after_secs: u64) -> ApiError {
    ApiError::new(
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "Too many requests",
    )
    .retry_after(retry_after_secs)
}

/// Counts one hit on `key`; returns 429 with Retry-After when more than `limit` hits fall in the
/// current `window_secs` window. A window below one second is no limit.
///
/// # Errors
/// 429 `rate_limited` over the limit; 500 when the database fails.
pub async fn hit(db: &Db, key: &str, window_secs: i64, limit: i64) -> Result<(), ApiError> {
    let window = Duration::from_secs(u64::try_from(window_secs).unwrap_or(0));
    if window.is_zero() {
        return Ok(());
    }
    let limit = u32::try_from(limit.max(0)).unwrap_or(u32::MAX);
    let mut conn = db.pool().acquire().await.map_err(session::db_err)?;
    hit_in(&mut conn, key, window, limit).await
}

/// [`hit`] on the caller's connection: in a transaction, the hit counts only if that commits.
pub(crate) async fn hit_in(
    conn: &mut PgConnection,
    key: &str,
    window: Duration,
    limit: u32,
) -> Result<(), ApiError> {
    let d = kit_db::ratelimit::hit(conn, TABLE, key, window, limit)
        .await
        .map_err(session::db_err)?;
    if d.allowed {
        Ok(())
    } else {
        Err(limited(d.retry_after.as_secs()))
    }
}

#[cfg(test)]
mod tests {
    use super::client_subject;

    #[test]
    fn ipv6_counts_by_subscriber_and_ipv4_by_address() {
        assert_eq!(client_subject("203.0.113.7"), "203.0.113.7");
        assert_eq!(client_subject("::ffff:203.0.113.7"), "203.0.113.7");
        assert_eq!(
            client_subject("2001:db8:1:2:3:4:5:6"),
            client_subject("2001:db8:1:2::9")
        );
        assert_ne!(
            client_subject("2001:db8:1:2::9"),
            client_subject("2001:db8:1:3::9")
        );
        assert_eq!(client_subject("unknown"), "unknown");
    }
}
