//! The write path for the app's notifications: the app plans them from its own events and
//! inserts them through [`insert_plans`]. Inserts use `ON CONFLICT (dedupe_key) DO NOTHING`, so a
//! replay (retry or re-enqueue) never creates a second notification.

use kit_db::Uuid;
use serde_json::Value;
use sqlx::PgPool;

use crate::catalog::{InboxCatalog, valid_link};
use crate::stream::{self, Signal};

/// A notification to insert.
#[derive(Debug, Clone, PartialEq)]
pub struct NewNotification<K> {
    pub user_id: Uuid,
    pub kind: K,
    pub params: Value,
    /// Must pass [`valid_link`] under the catalog's prefix; any other link is not stored.
    pub link: Option<String>,
    pub dedupe_key: String,
}

/// Inserts the notifications in one transaction; `Ok(true)` when at least one was new. A link
/// that breaks the link rule is dropped (the notification itself is kept) and logged by kind.
pub async fn insert_plans<C: InboxCatalog>(
    pool: &PgPool,
    plans: Vec<NewNotification<C::Kind>>,
) -> Result<bool, sqlx::Error> {
    if plans.is_empty() {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    let mut any = false;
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
        let res = sqlx::query(
            "INSERT INTO inbox.notifications (id, user_id, kind, params, link, dedupe_key)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (dedupe_key) DO NOTHING",
        )
        .bind(kit_db::new_id())
        .bind(n.user_id)
        .bind(key)
        .bind(&n.params)
        .bind(&link)
        .bind(&n.dedupe_key)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 1 {
            any = true;
            stream::notify(&mut tx, Signal::User(n.user_id)).await?;
        }
    }
    tx.commit().await?;
    Ok(any)
}
