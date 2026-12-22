//! Staff endpoints: read all groups (`settings.view`), replace one (`settings.manage`), audit.

use std::borrow::Cow;

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::{Page, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::catalog::GroupDocs;
use crate::core::{load_all, replace_group};
use crate::model::{SiteAuditEntry, SiteAuditQuery};
use crate::util::{Caller, db_err, etag, if_match, staff_names};
use crate::{Settings, SettingsCatalog};

/// The catalog's staff view, plus `broken_groups` when a stored document no longer fits its type.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum AdminView<A, G> {
    Whole(A),
    Repair {
        #[serde(flatten)]
        view: A,
        broken_groups: Vec<G>,
    },
}

/// Documented under the catalog's own component name, with the one optional field added.
impl<A: JsonSchema, G: JsonSchema> JsonSchema for AdminView<A, G> {
    fn inline_schema() -> bool {
        A::inline_schema()
    }

    fn schema_name() -> Cow<'static, str> {
        A::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        A::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = A::json_schema(generator);
        let field = json!({
            "description": "Groups whose stored document no longer fits its type. They are shown with their defaults and their real version; saving one repairs it. Absent when there are none.",
            "type": "array",
            "items": generator.subschema_for::<G>(),
        });
        let properties = schema
            .ensure_object()
            .entry("properties")
            .or_insert_with(|| json!({}));
        if let Some(properties) = properties.as_object_mut() {
            properties.insert("broken_groups".into(), field);
        }
        schema
    }
}

/// Every group for staff. A document that no longer fits its type is replaced by the defaults and
/// named in the answer: one broken group must not hide the others, nor the version its repair
/// needs. The public view has no such fallback.
async fn admin_view<C: SettingsCatalog>(
    s: &Settings<C>,
    conn: &mut PgConnection,
) -> Result<AdminView<C::Admin, C::Group>, ApiError> {
    let mut docs = load_all(conn, &s.keys()).await.map_err(db_err)?;
    let mut broken_groups = Vec::new();
    for d in &mut docs.0 {
        if let Some(group) = C::parse(d.key)
            && C::normalize(group, d.value.clone()).is_err()
        {
            tracing::error!(
                group = d.key,
                "settings: stored document does not fit its type"
            );
            d.value = json!({});
            broken_groups.push(group);
        }
    }
    let docs = named(s, conn, docs).await;
    let view = s.catalog().admin(conn, docs).await?;
    Ok(if broken_groups.is_empty() {
        AdminView::Whole(view)
    } else {
        AdminView::Repair {
            view,
            broken_groups,
        }
    })
}

pub(crate) async fn get_all<S, C>(
    State(state): State<S>,
) -> Result<Json<AdminView<C::Admin, C::Group>>, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    Ok(Json(admin_view(&s, &mut conn).await?))
}

/// Fills `updated_by_name` with one directory lookup for the unique ids.
async fn named<C>(s: &Settings<C>, conn: &mut PgConnection, mut docs: GroupDocs) -> GroupDocs {
    let ids = docs.0.iter().filter_map(|d| d.updated_by).collect();
    let names = staff_names(s, conn, ids).await;
    for d in &mut docs.0 {
        d.updated_by_name = d.updated_by.and_then(|u| names.get(&u).cloned());
    }
    docs
}

pub(crate) async fn put_group<S, C>(
    State(state): State<S>,
    caller: Caller,
    headers: HeaderMap,
    Path(group): Path<String>,
    JsonBody(body): JsonBody<Value>,
) -> Result<Response, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let actor = caller.user()?;
    let group = C::parse(&group).ok_or_else(ApiError::not_found)?;
    let key = C::key(group);
    let expected = if_match(&headers)?;

    let mut tx = s.db().pool().begin().await.map_err(db_err)?;
    // Validate before taking the row lock; the version check happens under the lock.
    let next = s.catalog().validate(&mut tx, group, body).await?;
    let replaced = replace_group(&mut tx, key, actor, expected, next, |stored| {
        C::normalize(group, stored)
    })
    .await?;
    let view = admin_view(&s, &mut tx).await?;
    tx.commit().await.map_err(db_err)?;
    if replaced.changed {
        tracing::info!(actor = %actor, group = key, version = replaced.version, "settings changed");
    }
    let mut resp = (StatusCode::OK, Json(view)).into_response();
    if let Ok(v) = HeaderValue::from_str(&etag(replaced.version)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    Ok(resp)
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: Uuid,
    group_key: String,
    actor_id: Uuid,
    before: Value,
    after: Value,
    at: DateTime<Utc>,
}

/// `select` over the audit rows that match. Only the filters in use reach the SQL, so the planner
/// can pick the matching index. Groups the app no longer has are left out of the count too, so
/// pages stay full.
fn audit_query(
    select: &'static str,
    group: Option<&'static str>,
    actor: Option<Uuid>,
    known: &[&'static str],
) -> sqlx::QueryBuilder<sqlx::Postgres> {
    let mut q = sqlx::QueryBuilder::new(select);
    q.push(" FROM settings.audit WHERE group_key = ANY(")
        .push_bind(known.to_vec())
        .push(")");
    if let Some(v) = group {
        q.push(" AND group_key = ").push_bind(v);
    }
    if let Some(v) = actor {
        q.push(" AND actor_id = ").push_bind(v);
    }
    q
}

pub(crate) async fn audit<S, C>(
    State(state): State<S>,
    Query(q): Query<SiteAuditQuery<C::Group>>,
) -> Result<Json<Page<SiteAuditEntry<C::Group>>>, ApiError>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let s = Settings::<C>::from_ref(&state);
    let page = PageQuery {
        page: q.page.page,
        page_size: q.page.page_size,
    };
    let order_by = match q.ordering.as_deref().unwrap_or("-at") {
        "-at" => "at DESC, id DESC",
        "at" => "at ASC, id ASC",
        _ => return Err(ApiError::validation().field("ordering", "field_invalid")),
    };
    let group = q.group.map(C::key);
    let known: Vec<&'static str> = C::groups().iter().map(|g| C::key(*g)).collect();
    let count: i64 = audit_query("SELECT count(*)", group, q.actor_id, &known)
        .build_query_scalar()
        .fetch_one(s.db().pool())
        .await
        .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let mut select = audit_query(
        "SELECT id, group_key, actor_id, before, after, at",
        group,
        q.actor_id,
        &known,
    );
    // `order_by` is picked from the fixed list above, never from user text.
    select.push(" ORDER BY ").push(order_by);
    select.push(" LIMIT ").push_bind(page.limit());
    select.push(" OFFSET ").push_bind(page.offset());
    let rows: Vec<AuditRow> = select
        .build_query_as()
        .fetch_all(s.db().pool())
        .await
        .map_err(db_err)?;
    let mut conn = s.db().pool().acquire().await.map_err(db_err)?;
    let names = staff_names(&s, &mut conn, rows.iter().map(|r| r.actor_id).collect()).await;
    drop(conn);
    let results = rows
        .into_iter()
        .filter_map(|r| {
            Some(SiteAuditEntry {
                id: r.id,
                group: C::parse(&r.group_key)?,
                actor_id: r.actor_id,
                actor_name: names.get(&r.actor_id).cloned(),
                before: r.before,
                after: r.after,
                at: r.at,
            })
        })
        .collect();
    Ok(Json(Page::new(results, count)))
}
