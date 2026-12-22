//! The write path for the app's notifications: the app plans them from its own events and
//! inserts them through [`insert_plans`]. Inserts use `ON CONFLICT (dedupe_key) DO NOTHING`, so a
//! replay (retry or re-enqueue) never creates a second notification.

use std::collections::BTreeSet;

use kit_db::Uuid;
use serde_json::Value;
use sqlx::PgPool;

use crate::catalog::{InboxCatalog, valid_link};
use crate::erased::erased_among;
use crate::stream;

/// A notification to insert.
#[derive(Clone, PartialEq)]
pub struct NewNotification<K> {
    /// Recipient.
    pub user_id: Uuid,
    /// Stored as [`InboxCatalog::kind_key`].
    pub kind: K,
    /// Event data stored with the row and passed to [`InboxCatalog::render`] on every read; also
    /// returned to the recipient as `params`, so it must hold nothing they may not see.
    pub params: Value,
    /// Must pass [`valid_link`] under the catalog's prefix; any other link is not stored.
    pub link: Option<String>,
    /// Identifies the event for this recipient. Unique across the whole table: a plan whose key
    /// already exists is ignored.
    pub dedupe_key: String,
}

/// Leaves out the event data: they are personal.
impl<K: std::fmt::Debug> std::fmt::Debug for NewNotification<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewNotification")
            .field("user_id", &self.user_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Inserts the notifications in one transaction; `Ok(true)` when at least one was new. A link
/// that breaks the link rule is dropped (the notification itself is kept) and logged by kind.
/// Notifications for an account that [`crate::AccountDataService`] erased are left out.
///
/// # Errors
///
/// Any database error rolls the whole batch back, also the notifications that were fine: the caller
/// repeats the call with all of them (`dedupe_key` makes that harmless).
pub async fn insert_plans<C: InboxCatalog>(
    pool: &PgPool,
    mut plans: Vec<NewNotification<C::Kind>>,
) -> Result<bool, sqlx::Error> {
    if plans.is_empty() {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    let recipients: Vec<Uuid> = plans.iter().map(|n| n.user_id).collect();
    let erased = erased_among(&mut tx, &recipients).await?;
    plans.retain(|n| !erased.contains(&n.user_id));
    if plans.is_empty() {
        return Ok(false);
    }
    // In one order everywhere: two calls with the same keys would otherwise wait for each other.
    plans.sort_by(|a, b| a.dedupe_key.cmp(&b.dedupe_key));
    let (mut ids, mut users, mut kinds) = (Vec::new(), Vec::new(), Vec::new());
    let (mut params, mut links, mut keys) = (Vec::new(), Vec::new(), Vec::new());
    for n in plans {
        let key = C::kind_key(n.kind);
        let link = match n.link {
            Some(l) if !valid_link(C::LINK_PREFIX, &l) => {
                tracing::warn!(
                    kind = key,
                    "inbox link refused by the link rule; not stored"
                );
                None
            }
            other => other,
        };
        ids.push(kit_db::new_id());
        users.push(n.user_id);
        kinds.push(key);
        params.push(n.params);
        links.push(link);
        keys.push(n.dedupe_key);
    }
    let new: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO inbox.notifications (id, user_id, kind, params, link, dedupe_key)
         SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::jsonb[], $5::text[],
                              $6::text[])
         ON CONFLICT (dedupe_key) DO NOTHING RETURNING user_id",
    )
    .bind(&ids)
    .bind(&users)
    .bind(&kinds)
    .bind(&params)
    .bind(&links)
    .bind(&keys)
    .fetch_all(&mut *tx)
    .await?;
    let changed: Vec<Uuid> = new
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    stream::notify_users(&mut tx, &changed).await?;
    tx.commit().await?;
    Ok(!new.is_empty())
}
