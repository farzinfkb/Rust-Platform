//! The rows behind redirects: what a slug change writes, the loop check, and the lookup of the
//! public route.
//!
//! * A page that is public wins over a redirect from its own path.
//! * A redirect to an entry that is not public answers nothing, unless another one leads on from there: it
//!   would lead to a 404 and show the address of a draft.
//! * Every write to the table takes [`lock_all`] first, so two of them cannot close a loop together.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::audit_source::{self, Object};
use crate::model::{Kind, Locale, RedirectView, path_for};
use crate::store::{EntryRow, VISIBLE};
use crate::util::{conflict, db_err, lookup_path, path_part};

pub(crate) const REDIRECT_COLS: &str =
    "id, from_path, to_path, status_code, auto, entry_id, version, created_at, updated_at";

/// How many redirects in a row the loop check follows.
const MAX_CHAIN: usize = 10;

#[derive(sqlx::FromRow)]
pub(crate) struct RedirectRow {
    pub(crate) id: Uuid,
    pub(crate) from_path: String,
    pub(crate) to_path: String,
    pub(crate) status_code: i32,
    pub(crate) auto: bool,
    pub(crate) entry_id: Option<Uuid>,
    pub(crate) version: i32,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
}

impl From<RedirectRow> for RedirectView {
    fn from(r: RedirectRow) -> Self {
        RedirectView {
            id: r.id,
            from_path: r.from_path,
            to_path: r.to_path,
            status_code: r.status_code,
            auto: r.auto,
            entry_id: r.entry_id,
            version: r.version,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

/// The fields the trail shows.
pub(crate) fn fields(r: &RedirectRow) -> Value {
    json!({
        "from_path": r.from_path, "to_path": r.to_path, "status_code": r.status_code,
        "auto": r.auto,
    })
}

/// Makes writers of redirects wait for each other until the transaction ends. Take it after the lock
/// on an entry and before the one on a redirect.
pub(crate) async fn lock_all(conn: &mut PgConnection) -> Result<(), ApiError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('cms.redirects', 0))")
        .execute(conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// 409 `redirect_loop` when following `to` ends up at `from`, or does not end. The caller holds
/// [`lock_all`].
pub(crate) async fn check_loop(
    conn: &mut PgConnection,
    from: &str,
    to: &str,
    own: Option<Uuid>,
) -> Result<(), ApiError> {
    let mut cur = to.to_owned();
    for _ in 0..MAX_CHAIN {
        let path = lookup_path(&cur);
        if path == from {
            return Err(conflict("redirect_loop"));
        }
        let next: Option<String> = sqlx::query_scalar(
            "SELECT to_path FROM cms.redirects
             WHERE from_path = $1 AND ($2::uuid IS NULL OR id <> $2)",
        )
        .bind(path)
        .bind(own)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
        match next {
            Some(n) => cur = n,
            None => return Ok(()),
        }
    }
    Err(conflict("redirect_loop"))
}

/// Removes the redirect that starts at `path`, because a public page answers there now. Audited.
pub(crate) async fn clear_from(
    conn: &mut PgConnection,
    path: &str,
    actor: Uuid,
) -> Result<(), ApiError> {
    lock_all(conn).await?;
    let gone: Option<RedirectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "DELETE FROM cms.redirects WHERE from_path = $1 RETURNING {REDIRECT_COLS}"
    )))
    .bind(path)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    if let Some(r) = gone {
        audit_source::record(conn, actor, Object::Redirect, r.id, Some(fields(&r)), None).await?;
    }
    Ok(())
}

/// Slug history of an entry that has been public: its old path redirects (301) to the new one.
/// Earlier redirects to the old path are re-pointed (no chains), with their query and fragment, and one that would start at the new
/// path is dropped (no loops). Every one of these writes is audited.
pub(crate) async fn follow_slug(
    conn: &mut PgConnection,
    old: &EntryRow,
    new_slug: &str,
    actor: Uuid,
) -> Result<(), ApiError> {
    let old_path = old.path();
    let new_path = path_for(old.kind(), old.locale(), new_slug);
    clear_from(conn, &new_path, actor).await?;
    let moved: Vec<RedirectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE cms.redirects
            SET to_path = $2 || substr(to_path, length($1) + 1), version = version + 1,
                updated_at = now()
          WHERE split_part(split_part(to_path, '#', 1), '?', 1) = $1 RETURNING {REDIRECT_COLS}"
    )))
    .bind(&old_path)
    .bind(&new_path)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let moved = moved
        .iter()
        .map(|r| {
            let after = fields(r);
            let mut before = after.clone();
            let rest = &r.to_path[path_part(&r.to_path).len()..];
            before["to_path"] = json!(format!("{old_path}{rest}"));
            (r.id, before, after)
        })
        .collect();
    audit_source::record_updates(conn, actor, Object::Redirect, moved).await?;
    let before: Option<RedirectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {REDIRECT_COLS} FROM cms.redirects WHERE from_path = $1 FOR UPDATE"
    )))
    .bind(&old_path)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let after: RedirectRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO cms.redirects (id, from_path, to_path, status_code, auto, entry_id)
         VALUES ($1, $2, $3, 301, true, $4)
         ON CONFLICT (from_path) DO UPDATE
           SET to_path = EXCLUDED.to_path, status_code = 301, auto = true,
               entry_id = EXCLUDED.entry_id, version = cms.redirects.version + 1, updated_at = now()
         RETURNING {REDIRECT_COLS}"
    )))
    .bind(kit_db::new_id())
    .bind(&old_path)
    .bind(&new_path)
    .bind(old.id)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    audit_source::record(
        conn,
        actor,
        Object::Redirect,
        after.id,
        before.as_ref().map(fields),
        Some(fields(&after)),
    )
    .await
}

/// The entry a site path belongs to: the inverse of [`path_for`].
fn entry_of(path: &str) -> Option<(Kind, Locale, &str)> {
    let rest = path.strip_prefix('/')?;
    let (locale, rest) = match rest.split_once('/')? {
        ("ar", r) => (Locale::Ar, r),
        ("en", r) => (Locale::En, r),
        _ => (Locale::Fa, rest),
    };
    let (segment, slug) = rest.split_once('/')?;
    let kind = match segment {
        "blog" => Kind::Article,
        "pages" => Kind::Page,
        "faq" => Kind::FaqGroup,
        _ => return None,
    };
    (!slug.is_empty() && !slug.contains('/')).then_some((kind, locale, slug))
}

/// Whether the entry at `path` is public; `None` when no entry has this path.
async fn entry_visible(conn: &mut PgConnection, path: &str) -> Result<Option<bool>, ApiError> {
    let Some((kind, locale, slug)) = entry_of(path) else {
        return Ok(None);
    };
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {VISIBLE} FROM cms.entries e WHERE e.kind = $1 AND e.locale = $2 AND e.slug = $3"
    )))
    .bind(kind.as_str())
    .bind(locale.as_str())
    .bind(slug)
    .fetch_optional(conn)
    .await
    .map_err(db_err)
}

/// Where `path` lives now, for the public route: (from, to, status).
pub(crate) async fn lookup(
    conn: &mut PgConnection,
    path: &str,
) -> Result<Option<(String, String, i32)>, ApiError> {
    let row: Option<(String, String, i32)> = sqlx::query_as(
        "SELECT from_path, to_path, status_code FROM cms.redirects WHERE from_path = $1",
    )
    .bind(path)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let served = entry_visible(conn, path).await? == Some(true);
    if served {
        return Ok(None);
    }
    let target = lookup_path(&row.1);
    if entry_visible(conn, &target).await? == Some(false) {
        // A redirect from there still leads on: a new draft with that address changes nothing.
        let leads_on: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM cms.redirects WHERE from_path = $1)")
                .bind(&target)
                .fetch_one(conn)
                .await
                .map_err(db_err)?;
        return Ok(leads_on.then_some(row));
    }
    Ok(Some(row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_leads_back_to_its_entry() {
        for kind in [Kind::Article, Kind::Page, Kind::FaqGroup] {
            for locale in [Locale::Fa, Locale::Ar, Locale::En] {
                let path = path_for(kind, locale, "slug");
                let (k, l, slug) = entry_of(&path).expect("entry path");
                assert_eq!(
                    (k.as_str(), l.as_str(), slug),
                    (kind.as_str(), locale.as_str(), "slug")
                );
            }
        }
        for other in [
            "/",
            "/blog",
            "/blog/",
            "/shop/x",
            "/en/blog",
            "/blog/a/b",
            "https://a.b/blog/x",
        ] {
            assert!(entry_of(other).is_none(), "{other}");
        }
    }
}
