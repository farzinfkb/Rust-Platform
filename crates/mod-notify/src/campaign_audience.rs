//! The audience of a campaign: customers whose `(marketing, email)` preference was explicitly
//! switched on, active, with a verified e-mail address, optionally narrowed by preferred language
//! and by "paid an invoice in the last N days". Everything goes through ports; this module reads
//! only its own preference table.

use std::collections::{HashMap, HashSet};

use kit_db::Uuid;
use sqlx::PgConnection;

use crate::Notify;
use crate::preferences::{CAT_MARKETING, DeliveryChannel};

/// Most recipients one campaign may freeze (a safety bound, not a product limit).
pub const MAX_AUDIENCE: usize = 500_000;
const CHUNK: i64 = 500;

#[derive(Debug)]
pub(crate) enum AudienceError {
    /// A port the filter needs is not wired.
    Unavailable,
    TooLarge,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for AudienceError {
    fn from(e: sqlx::Error) -> Self {
        AudienceError::Db(e)
    }
}

pub(crate) struct Evaluated {
    pub consented: i64,
    pub recipients: i64,
    /// Filled only when asked for.
    pub ids: Vec<Uuid>,
}

/// `fa`, `en` or `ar`; a customer who never chose is Persian.
fn norm_locale(l: Option<&str>) -> &'static str {
    match l.map(|l| l.trim().to_ascii_lowercase()).as_deref() {
        Some("en") => "en",
        Some("ar") => "ar",
        _ => "fa",
    }
}

/// Counts (and optionally collects) the audience described by the filters, right now.
pub(crate) async fn evaluate(
    n: &Notify,
    conn: &mut PgConnection,
    locale: Option<&str>,
    paid_days: Option<i32>,
    collect: bool,
) -> Result<Evaluated, AudienceError> {
    let users = n.users().ok_or(AudienceError::Unavailable)?;
    let paid = match paid_days {
        Some(_) => Some(
            n.campaign_deps()
                .and_then(|d| d.paid.clone())
                .ok_or(AudienceError::Unavailable)?,
        ),
        None => None,
    };
    let since = paid_days.map(|d| chrono::Utc::now() - chrono::Duration::days(i64::from(d)));
    let consented: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notify.notification_preferences
          WHERE category = $1 AND channel = $2 AND enabled",
    )
    .bind(CAT_MARKETING)
    .bind(DeliveryChannel::Email.key())
    .fetch_one(&mut *conn)
    .await?;

    let mut out = Evaluated {
        consented,
        recipients: 0,
        ids: Vec::new(),
    };
    let mut after = Uuid::nil();
    loop {
        let chunk: Vec<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM notify.notification_preferences
              WHERE category = $1 AND channel = $2 AND enabled AND user_id > $3
              ORDER BY user_id LIMIT $4",
        )
        .bind(CAT_MARKETING)
        .bind(DeliveryChannel::Email.key())
        .bind(after)
        .bind(CHUNK)
        .fetch_all(&mut *conn)
        .await?;
        let Some(last) = chunk.last().copied() else {
            break;
        };
        after = last;
        let port_err = |e: ports::PortError| {
            tracing::error!(error = %e, "campaign audience lookup failed");
            AudienceError::Unavailable
        };
        let mut keep: Vec<Uuid> = users
            .summaries(&mut *conn, &chunk)
            .await
            .map_err(port_err)?
            .into_iter()
            .filter(|u| {
                u.is_active()
                    && u.verified_email
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty())
            })
            .map(|u| u.id)
            .collect();
        if let Some(want) = locale {
            let locales: HashMap<Uuid, Option<String>> = users
                .locales(&mut *conn, &keep)
                .await
                .map_err(port_err)?
                .into_iter()
                .collect();
            keep.retain(|id| {
                locales
                    .get(id)
                    .is_some_and(|l| norm_locale(l.as_deref()) == want)
            });
        }
        if let (Some(port), Some(since)) = (&paid, since) {
            let buyers: HashSet<Uuid> = port
                .with_paid_invoice_since(&mut *conn, &keep, since)
                .await
                .map_err(port_err)?
                .into_iter()
                .collect();
            keep.retain(|id| buyers.contains(id));
        }
        out.recipients += i64::try_from(keep.len()).unwrap_or(i64::MAX);
        if out.recipients > MAX_AUDIENCE as i64 {
            return Err(AudienceError::TooLarge);
        }
        if collect {
            out.ids.extend(keep);
        }
    }
    Ok(out)
}

/// Takes those off a freshly stored audience who were erased or withdrew their consent while it was
/// read, and returns how many. Nobody is erased from here until the transaction ends.
pub(crate) async fn drop_withdrawn(
    conn: &mut PgConnection,
    campaign: Uuid,
) -> Result<i64, sqlx::Error> {
    crate::account::hold_erasures(&mut *conn).await?;
    // A statement of its own: it must see an erasure that the lock waited for. An erasure deletes the
    // preferences of the account.
    let gone = sqlx::query(
        "DELETE FROM notify.campaign_recipients r
          WHERE r.campaign_id = $1 AND r.status = 'pending'
            AND NOT EXISTS (SELECT 1 FROM notify.notification_preferences p
                             WHERE p.user_id = r.user_id AND p.category = $2 AND p.channel = $3
                               AND p.enabled)",
    )
    .bind(campaign)
    .bind(CAT_MARKETING)
    .bind(DeliveryChannel::Email.key())
    .execute(conn)
    .await?;
    Ok(i64::try_from(gone.rows_affected()).unwrap_or(i64::MAX))
}
