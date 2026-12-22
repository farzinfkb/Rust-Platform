//! No notification for an erased account, however late its event is handled.
//!
//! The erasure leaves the user's id in `inbox.erased_users`, and every insert asks that table first.
//! An insert and the erasure of one of its recipients wait for each other (an advisory lock), so the
//! insert either ends before the erasure deletes the user's rows or sees the id.

use std::collections::BTreeSet;

use kit_db::Uuid;
use sqlx::PgConnection;

/// First key of the advisory locks ("inbx"); the second is the user's bucket.
const LOCK_CLASS: i32 = 0x696e_6278;
/// Users share this many locks: an insert for thousands of users must not fill the lock table.
const BUCKETS: u128 = 64;

/// Ids end in random bits, so users spread evenly.
fn bucket(user: Uuid) -> i32 {
    i32::try_from(user.as_u128() % BUCKETS).unwrap_or_default()
}

/// The users among `users` whose accounts were erased. None of the others can be erased until the
/// caller's transaction ends.
pub(crate) async fn erased_among(
    conn: &mut PgConnection,
    users: &[Uuid],
) -> Result<BTreeSet<Uuid>, sqlx::Error> {
    let buckets: BTreeSet<i32> = users.iter().copied().map(bucket).collect();
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1, b) FROM unnest($2::int4[]) AS b")
        .bind(LOCK_CLASS)
        .bind(buckets.into_iter().collect::<Vec<_>>())
        .execute(&mut *conn)
        .await?;
    // A statement of its own: it must see an erasure that the locks waited for.
    let erased: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM inbox.erased_users WHERE user_id = ANY($1)")
            .bind(users)
            .fetch_all(&mut *conn)
            .await?;
    Ok(erased.into_iter().collect())
}

/// Marks the user as erased, after the inserts in progress for them have ended. The caller deletes
/// the user's rows afterwards, in the same transaction.
pub(crate) async fn mark(conn: &mut PgConnection, user: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(LOCK_CLASS)
        .bind(bucket(user))
        .execute(&mut *conn)
        .await?;
    sqlx::query("INSERT INTO inbox.erased_users (user_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(user)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
