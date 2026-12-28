//! Workspaces of `mod-tenancy` with made-up people, and keys for them.

#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::{Router, response::Response};
use http_body_util::BodyExt as _;
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection, Postgres, pool::PoolConnection};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use mod_access_keys::core::KeyFormat;
use mod_access_keys::{
    AccessKeys, Call, CreatedKey, KeyError, KeyPolicy, MIGRATIONS, NewKey, Surface,
};
use mod_tenancy::core::{PermissionCatalog, PermissionDef, Preset};
use mod_tenancy::{ScopeId, Tenancy, WorkspacePolicy, WorkspaceStatus};
use ports::PortError;
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};
use tower::ServiceExt as _;

const fn permission(key: &'static str) -> PermissionDef {
    PermissionDef {
        key,
        group: "g",
        grantable: true,
    }
}

const CATALOG: PermissionCatalog = PermissionCatalog {
    permissions: &[
        permission("read"),
        permission("write"),
        permission("team"),
        permission("keys"),
    ],
    presets: &[Preset {
        role: "admin",
        permissions: &["read", "write", "team", "keys"],
    }],
    manage_members: "team",
    previous_owner: "admin",
};

struct People;

#[async_trait]
impl UserDirectoryPort for People {
    async fn summaries(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT id, status FROM people WHERE id = ANY($1)")
                .bind(ids)
                .fetch_all(conn)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, status)| UserSummary {
                id,
                created_at: chrono::DateTime::UNIX_EPOCH,
                status,
                verified_phone: None,
                display_name: None,
                verified_email: None,
            })
            .collect())
    }

    async fn lock_status(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        let status = sqlx::query_scalar("SELECT status FROM people WHERE id = $1 FOR SHARE")
            .bind(user)
            .fetch_optional(conn)
            .await?;
        Ok(status)
    }

    async fn staff_with_permission(
        &self,
        _conn: &mut PgConnection,
        _permission: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(Vec::new())
    }
}

pub(crate) struct World {
    pub(crate) test: TestDb,
    pub(crate) tenancy: Tenancy,
    pub(crate) keys: AccessKeys,
}

pub(crate) fn format() -> KeyFormat {
    KeyFormat::new("acme").unwrap()
}

impl World {
    pub(crate) async fn new() -> Self {
        let test = TestDb::new(&[&mod_tenancy::MIGRATIONS, &MIGRATIONS]).await;
        let policy = WorkspacePolicy {
            max_per_creator: None,
            creator_must_own_active: false,
            ..WorkspacePolicy::default()
        };
        let tenancy = Tenancy::new(CATALOG, policy, Arc::new(People)).unwrap();
        let policy = KeyPolicy {
            format: format(),
            permissions: &["read", "write"],
            manage_keys: "keys",
            max_active: 3,
        };
        let keys = AccessKeys::new(policy, Arc::new(tenancy.clone())).unwrap();
        let world = Self {
            test,
            tenancy,
            keys,
        };
        world
            .exec(
                "CREATE TABLE people (id uuid PRIMARY KEY, status text NOT NULL DEFAULT 'active')",
            )
            .await;
        world
    }

    pub(crate) async fn conn(&self) -> PoolConnection<Postgres> {
        self.test.db().pool().acquire().await.unwrap()
    }

    pub(crate) async fn begin(&self) -> sqlx::Transaction<'static, Postgres> {
        self.test.db().pool().begin().await.unwrap()
    }

    pub(crate) async fn exec(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(self.test.db().pool())
            .await
            .unwrap();
    }

    pub(crate) async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
            .fetch_one(self.test.db().pool())
            .await
            .unwrap()
    }

    pub(crate) async fn person(&self) -> Uuid {
        let id = new_id();
        self.exec(&format!("INSERT INTO people (id) VALUES ('{id}')"))
            .await;
        id
    }

    /// An owner and their workspace.
    pub(crate) async fn workspace(&self) -> (Uuid, ScopeId) {
        let owner = self.person().await;
        let mut tx = self.begin().await;
        let made = self.tenancy.found_workspace(&mut tx, owner, "Shop").await;
        tx.commit().await.unwrap();
        (owner, made.unwrap().id)
    }

    /// A member with exactly these permissions.
    pub(crate) async fn member(&self, workspace: ScopeId, list: &[&str]) -> Uuid {
        let user = self.person().await;
        sqlx::query(
            "INSERT INTO tenancy.members (workspace_id, user_id, role, permissions)
             VALUES ($1, $2, 'custom', $3)",
        )
        .bind(workspace.as_uuid())
        .bind(user)
        .bind(list)
        .execute(self.test.db().pool())
        .await
        .unwrap();
        user
    }

    pub(crate) async fn suspend(&self, workspace: ScopeId) {
        let mut tx = self.begin().await;
        let status = WorkspaceStatus::Suspended;
        let done = self.tenancy.set_status(&mut tx, workspace, status).await;
        assert!(done.unwrap());
        tx.commit().await.unwrap();
    }

    /// Runs `create` in a transaction of its own.
    pub(crate) async fn create(
        &self,
        workspace: ScopeId,
        actor: Uuid,
        new: NewKey,
    ) -> Result<CreatedKey, KeyError> {
        let mut tx = self.begin().await;
        let made = self.keys.create(&mut tx, workspace, actor, new).await?;
        tx.commit().await.unwrap();
        Ok(made)
    }

    /// The lines of a key, the newest first.
    pub(crate) async fn calls(&self, workspace: ScopeId, key: Uuid) -> Vec<Call> {
        let mut conn = self.conn().await;
        let calls = self.keys.calls(&mut conn, workspace, key, None, 100).await;
        calls.unwrap()
    }
}

/// A key for the API with these permissions.
pub(crate) fn new_key(permissions: &[&str]) -> NewKey {
    NewKey {
        name: " Till ".to_owned(),
        permissions: permissions.iter().map(|&key| key.to_owned()).collect(),
        surfaces: vec![Surface::Api],
        days: 90,
    }
}

#[track_caller]
pub(crate) fn refusal<T>(result: Result<T, KeyError>) -> &'static str {
    match result {
        Ok(_) => "accepted",
        Err(error) => {
            let internal = matches!(error, KeyError::Db(_) | KeyError::Port(_));
            assert!(!internal, "{error}");
            error.code().1
        }
    }
}

/// Limits count per minute of the clock: waits for the next one when this one is nearly over.
pub(crate) async fn steady_minute() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let left = 60 - now.as_secs() % 60;
    if left <= 15 {
        tokio::time::sleep(Duration::from_secs(left)).await;
    }
}

/// An answer with its error code.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) code: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: String,
}

impl Answer {
    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }

    pub(crate) fn is(&self, status: u16, code: &str) -> bool {
        self.status.as_u16() == status && self.code == code
    }
}

/// Asks with these headers.
pub(crate) async fn ask(app: &Router, path: &str, headers: &[(&str, &str)]) -> Answer {
    let mut request = Request::get(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::empty()).unwrap();
    answer(app.clone().oneshot(request).await.unwrap()).await
}

async fn answer(response: Response) -> Answer {
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    Answer {
        status: parts.status,
        code: json["error"]["code"].as_str().unwrap_or("").to_owned(),
        headers: parts.headers,
        body,
    }
}

/// Remembers something a handler saw.
pub(crate) type Seen<T> = Arc<Mutex<Option<T>>>;
