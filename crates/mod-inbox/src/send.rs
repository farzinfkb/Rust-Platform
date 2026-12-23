//! Staff messages to chosen users: in-app only, an explicit id list.
//!
//! One transaction does everything: the idempotency/audit row, the directory check and one
//! `notifications` row per delivered user. A retry with the same `Idempotency-Key` finds the
//! first row and returns its answer without writing anything.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRef, State},
    http::HeaderMap,
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::Inbox;
use crate::admin::Problems;
use crate::api::db_err;
use crate::catalog::InboxCatalog;
use crate::erased::erased_among;
use crate::model::{
    MAX_BODY, MAX_REASON, MAX_RECIPIENTS, MAX_TITLE, MIN_REASON, SendNotification, SendResult,
};
use kit_api::Caller;

const MAX_KEY: usize = 128;

/// `Idempotency-Key`, required, 1 to 128 characters.
fn required_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let Some(v) = headers.get("idempotency-key") else {
        return Err(ApiError::validation().field("Idempotency-Key", "field_required"));
    };
    match v.to_str().map(str::trim) {
        Ok(s) if !s.is_empty() && s.len() <= MAX_KEY => Ok(s.to_owned()),
        _ => Err(ApiError::validation().field("Idempotency-Key", "field_invalid")),
    }
}

/// Text that opens an HTML tag, comment or processing instruction (`<b`, `</p`, `<!--`, `<?`).
/// A bare `<` (as in "a < b") is fine: the text is shown as text anyway, this only stops staff
/// from pasting markup that would look broken.
fn looks_like_html(s: &str) -> bool {
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '<'
            && it
                .peek()
                .is_some_and(|n| n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?'))
        {
            return true;
        }
    }
    false
}

fn plain(p: &mut Problems, field: &'static str, raw: &str, max: usize) -> String {
    let t = p.text(field, raw, max);
    if looks_like_html(&t) {
        p.0.push((field, "html_not_allowed"));
    }
    t
}

fn clean_reason(p: &mut Problems, raw: &str) -> String {
    let t = raw.trim();
    let n = t.chars().count();
    if n < MIN_REASON {
        p.0.push(("reason", "reason_required"));
    } else if n > MAX_REASON || t.chars().any(char::is_control) {
        p.0.push(("reason", "field_invalid"));
    }
    t.to_owned()
}

fn fingerprint(ids: &BTreeSet<Uuid>, title: &str, body: &str, reason: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    for id in ids {
        h.update(id.as_bytes());
    }
    for part in [title, body, reason] {
        h.update([0]);
        h.update(part.as_bytes());
    }
    h.finalize().to_vec()
}

type Stored = (Uuid, Vec<u8>, i32, i32, i32, i32, DateTime<Utc>);

fn result(s: &Stored) -> SendResult {
    SendResult {
        id: s.0,
        requested: i64::from(s.2),
        delivered: i64::from(s.3),
        skipped_unknown: i64::from(s.4),
        skipped_deleted: i64::from(s.5),
        created_at: s.6,
    }
}

pub(crate) async fn send<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
    headers: HeaderMap,
    JsonBody(body): JsonBody<SendNotification>,
) -> Result<Json<SendResult>, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Inbox::<C>::from_ref(&s);
    let actor = caller.user()?;
    let key = required_key(&headers)?;

    let mut p = Problems::default();
    let ids: BTreeSet<Uuid> = body.user_ids.iter().copied().collect();
    if body.user_ids.is_empty() {
        p.0.push(("user_ids", "field_required"));
    } else if body.user_ids.len() > MAX_RECIPIENTS {
        // The cap is on what was sent, so padding a list with duplicates does not get past it.
        p.0.push(("user_ids", "too_many_recipients"));
    }
    let title = plain(&mut p, "title", &body.title, MAX_TITLE);
    let text = plain(&mut p, "body", &body.body, MAX_BODY);
    let reason = clean_reason(&mut p, &body.reason);
    p.done()?;
    let print = fingerprint(&ids, &title, &text, &reason);

    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    // The key row goes in first with zero counts. A concurrent twin blocks on the unique index
    // until this transaction ends, then finds the finished row; a refusal below rolls it back.
    let send_id = kit_db::new_id();
    let requested = i32::try_from(ids.len()).map_err(|_| ApiError::internal())?;
    let inserted = sqlx::query(
        "INSERT INTO inbox.targeted_sends
           (id, actor_id, idem_key, fingerprint, requested, delivered, skipped_unknown,
            skipped_deleted, reason)
         VALUES ($1, $2, $3, $4, $5, 0, 0, 0, $6) ON CONFLICT DO NOTHING",
    )
    .bind(send_id)
    .bind(actor)
    .bind(&key)
    .bind(&print)
    .bind(requested)
    .bind(&reason)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    if inserted == 0 {
        let stored: Stored = sqlx::query_as(
            "SELECT id, fingerprint, requested, delivered, skipped_unknown, skipped_deleted,
                    created_at
               FROM inbox.targeted_sends WHERE actor_id = $1 AND idem_key = $2",
        )
        .bind(actor)
        .bind(&key)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        drop(tx);
        if stored.1 != print {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency_mismatch",
                "idempotency_mismatch",
            ));
        }
        return Ok(Json(result(&stored)));
    }

    // Who exists and who is erased, by the directory (unknown ids are simply absent).
    let id_list: Vec<Uuid> = ids.iter().copied().collect();
    // Before the directory is asked: from here on nobody in the list can be erased.
    let erased = erased_among(&mut tx, &id_list).await.map_err(db_err)?;
    let found = w.users().summaries(&mut tx, &id_list).await.map_err(|e| {
        tracing::error!(error = %e, "inbox user directory error");
        ApiError::internal()
    })?;
    let (deleted, live): (Vec<_>, Vec<_>) = found
        .iter()
        .partition(|u| u.status == "deleted" || erased.contains(&u.id));
    let live: BTreeSet<Uuid> = live.iter().map(|u| u.id).collect();
    let skipped_deleted = deleted.len();
    let known: BTreeSet<Uuid> = found.iter().map(|u| u.id).collect();
    let skipped_unknown = ids.difference(&known).count();
    let targets: Vec<Uuid> = ids.iter().copied().filter(|id| live.contains(id)).collect();

    if !targets.is_empty() {
        let row_ids: Vec<Uuid> = targets.iter().map(|_| kit_db::new_id()).collect();
        sqlx::query(
            "INSERT INTO inbox.notifications (id, user_id, kind, params, dedupe_key)
             SELECT t.id, t.user_id, $5, $3, 'staff:' || $4::text || ':' || t.user_id::text
               FROM unnest($1::uuid[], $2::uuid[]) AS t(id, user_id)
             ON CONFLICT (dedupe_key) DO NOTHING",
        )
        .bind(&row_ids)
        .bind(&targets)
        .bind(json!({"title": title, "body": text}))
        .bind(send_id)
        .bind(C::kind_key(C::staff_message()))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // One signal per recipient, delivered on commit, so open bells update.
        crate::stream::notify_users(&mut tx, &targets)
            .await
            .map_err(db_err)?;
    }
    let delivered = i32::try_from(targets.len()).map_err(|_| ApiError::internal())?;
    let unknown = i32::try_from(skipped_unknown).map_err(|_| ApiError::internal())?;
    let deleted = i32::try_from(skipped_deleted).map_err(|_| ApiError::internal())?;
    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE inbox.targeted_sends
            SET delivered = $2, skipped_unknown = $3, skipped_deleted = $4
          WHERE id = $1 RETURNING created_at",
    )
    .bind(send_id)
    .bind(delivered)
    .bind(unknown)
    .bind(deleted)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    // Counts only: never ids, text or contact data.
    tracing::info!(actor = %actor, delivered, skipped_unknown = unknown, skipped_deleted = deleted, "staff notification sent");
    Ok(Json(SendResult {
        id: send_id,
        requested: i64::from(requested),
        delivered: i64::from(delivered),
        skipped_unknown: i64::from(unknown),
        skipped_deleted: i64::from(deleted),
        created_at,
    }))
}
