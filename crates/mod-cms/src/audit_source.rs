//! The staff trail (`cms.admin_audit`) of authors, banners, redirects and of what the revisions of an
//! entry do not show (status and address), and its read-only audit source. Summaries name the changed
//! fields, never their values.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_http::ApiError;
use ports::audit::{self, AuditCursor, AuditEntry, AuditFilter, AuditSource, SqlSource, summary};
use ports::{PgConnection, PortError};
use serde_json::{Value, json};

use crate::util::db_err;

/// What a trail row is about.
#[derive(Clone, Copy)]
pub(crate) enum Object {
    Author,
    Banner,
    Entry,
    Redirect,
}

impl Object {
    fn name(self) -> &'static str {
        match self {
            Self::Author => "author",
            Self::Banner => "banner",
            Self::Entry => "entry",
            Self::Redirect => "redirect",
        }
    }
}

/// Writes one trail row in the caller's transaction. The verb follows from which side is absent:
/// no `before` is a create, no `after` a delete.
pub(crate) async fn record(
    conn: &mut PgConnection,
    actor: Uuid,
    object: Object,
    id: Uuid,
    before: Option<Value>,
    after: Option<Value>,
) -> Result<(), ApiError> {
    let verb = match (&before, &after) {
        (None, _) => "create",
        (Some(_), Some(_)) => "update",
        (Some(_), None) => "delete",
    };
    let name = object.name();
    sqlx::query(
        "INSERT INTO cms.admin_audit (id, actor_id, action, object_kind, object_id, meta)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(kit_db::new_id())
    .bind(actor)
    .bind(format!("{name}.{verb}"))
    .bind(format!("cms_{name}"))
    .bind(id)
    .bind(json!({"before": before, "after": after}))
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// [`record`] for many updates at once: (id, before, after).
pub(crate) async fn record_updates(
    conn: &mut PgConnection,
    actor: Uuid,
    object: Object,
    changes: Vec<(Uuid, Value, Value)>,
) -> Result<(), ApiError> {
    let name = object.name();
    let rows: Vec<Uuid> = changes.iter().map(|_| kit_db::new_id()).collect();
    let (ids, metas): (Vec<Uuid>, Vec<Value>) = changes
        .into_iter()
        .map(|(id, before, after)| (id, json!({"before": before, "after": after})))
        .unzip();
    sqlx::query(
        "INSERT INTO cms.admin_audit (id, actor_id, action, object_kind, object_id, meta)
         SELECT u.id, $2, $3, $4, u.object_id, u.meta
           FROM unnest($1::uuid[], $5::uuid[], $6::jsonb[]) AS u (id, object_id, meta)",
    )
    .bind(rows)
    .bind(actor)
    .bind(format!("{name}.update"))
    .bind(format!("cms_{name}"))
    .bind(ids)
    .bind(metas)
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Stateless: reads inside the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditService;

fn summarize(_a: &str, m: &Value) -> String {
    summary::changed_keys(&m["before"], &m["after"])
}

static SOURCES: &[SqlSource] = &[SqlSource {
    source: "cms",
    inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'cms.' || action AS action, object_kind, object_id, meta AS meta FROM cms.admin_audit",
    kinds: &["cms_author", "cms_banner", "cms_entry", "cms_redirect"],
    summarize,
}];

#[async_trait]
impl AuditSource for AuditService {
    fn source(&self) -> &'static str {
        "cms"
    }

    fn sql_sources(&self) -> &'static [SqlSource] {
        SOURCES
    }

    async fn entries(
        &self,
        conn: &mut PgConnection,
        filter: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        audit::run_all(SOURCES, conn, filter, after, limit).await
    }
}
