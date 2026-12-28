//! Wrong passwords of an address: per client, and over all of them.

use std::time::Duration;

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, PgConnection};
use kit_http::ApiError;

use crate::{Auth, crypto, ratelimit, session::db_err, staff};

const WINDOW: Duration = Duration::from_secs(900);
/// Wrong passwords for an address from one client in a window.
const CLIENT_LIMIT: u32 = 10;
/// Wrong passwords for an address in a window from one network it was used from before, and from all others together.
const SHARED_LIMIT: u32 = 100;
/// Sign-ins from one client in an hour, right or wrong: each costs a password hash. Wide, because a whole office may
/// share an address.
const REQUESTS: i64 = 300;

/// The counter of an address; the one of a client adds `:` and the client's tag. A keyed hash, no address.
fn address_key(auth: &Auth, email: &str) -> String {
    let key = &auth.config().server_key;
    let tag = crypto::keyed_tag(key, &[b"rate-member-email", email.as_bytes()]);
    format!("member:{tag}")
}

/// Counts an attempt before its password is looked at, and returns the counters it is held against. One that is
/// refused is not counted.
pub(super) async fn reserve(
    auth: &Auth,
    headers: &HeaderMap,
    email: &str,
) -> Result<Vec<String>, ApiError> {
    ratelimit::hit_client(auth, headers, "member", 3600, REQUESTS).await?;
    let address = address_key(auth, email);
    let client = format!("{address}:{}", ratelimit::client_tag(auth, headers));
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    // Strangers can fill the counter of the address; its owner, where they signed in from before, gets in.
    let known = ratelimit::known_network(auth, &mut conn, headers, "email", email).await?;
    // The clients of a known network share a counter too: one IPv6 network holds thousands of them.
    let shared = if known {
        format!("{address}:{}", ratelimit::network_tag(auth, headers))
    } else {
        address
    };
    let counters = [(client, CLIENT_LIMIT), (shared, SHARED_LIMIT)];
    let mut counted = Vec::with_capacity(counters.len());
    for (key, limit) in counters {
        let hit = ratelimit::hit_in(&mut conn, &key, WINDOW, limit).await;
        counted.push(key);
        if let Err(refused) = hit {
            give_back(&mut conn, &counted, None).await?;
            return Err(refused);
        }
    }
    Ok(counted)
}

/// Takes an attempt back from its counters, except from a window that began after `since`.
pub(super) async fn give_back(
    conn: &mut PgConnection,
    keys: &[String],
    since: Option<DateTime<Utc>>,
) -> Result<(), ApiError> {
    sqlx::query(
        "UPDATE auth.rate_limits SET count = count - 1
          WHERE key = ANY($1) AND count > 0 AND window_start <= COALESCE($2, now())",
    )
    .bind(keys)
    .bind(since)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(db_err)
}

/// Forgets the wrong passwords of an address, whichever clients sent them.
pub(super) async fn clear(
    auth: &Auth,
    conn: &mut PgConnection,
    email: &str,
) -> Result<(), ApiError> {
    staff::clear_keys(conn, &address_key(auth, email))
        .await
        .map_err(db_err)
}
