//! A database with the module's tables and a directory of made-up people.

#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kit_db::sqlx::{self, PgConnection, Postgres, pool::PoolConnection};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use mod_tenancy::core::{OWNER, PermissionCatalog, PermissionDef, Preset};
use mod_tenancy::{
    CreatedInvitation, Delivery, MIGRATIONS, MembershipHooks, NewInvitation, ScopeId, Tenancy,
    TenancyError, WorkspacePolicy,
};
use ports::PortError;
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};

const fn permission(key: &'static str, grantable: bool) -> PermissionDef {
    PermissionDef {
        key,
        group: "g",
        grantable,
    }
}

pub(crate) const CATALOG: PermissionCatalog = PermissionCatalog {
    permissions: &[
        permission("read", true),
        permission("write", true),
        permission("team", true),
        permission("keys", false),
    ],
    presets: &[
        Preset {
            role: "admin",
            permissions: &["read", "write", "team", "keys"],
        },
        Preset {
            role: "agent",
            permissions: &["read"],
        },
    ],
    manage_members: "team",
    previous_owner: "admin",
};

/// Accounts in a table, so that their locks are real.
pub(crate) struct People;

#[async_trait]
impl UserDirectoryPort for People {
    async fn summaries(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        type Row = (Uuid, String, Option<String>, chrono::DateTime<chrono::Utc>);
        let rows: Vec<Row> =
            sqlx::query_as("SELECT id, status, email, created_at FROM people WHERE id = ANY($1)")
                .bind(ids)
                .fetch_all(conn)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, status, verified_email, created_at)| UserSummary {
                id,
                created_at,
                status,
                verified_phone: None,
                display_name: None,
                verified_email,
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

    async fn find_by_email(
        &self,
        conn: &mut PgConnection,
        email: &str,
    ) -> Result<Option<Uuid>, PortError> {
        let user = sqlx::query_scalar("SELECT id FROM people WHERE email = $1")
            .bind(email)
            .fetch_optional(conn)
            .await?;
        Ok(user)
    }

    async fn staff_with_permission(
        &self,
        _conn: &mut PgConnection,
        _permission: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(Vec::new())
    }
}

/// Remembers its calls and announces the user it was called for.
#[derive(Default)]
pub(crate) struct Recorder {
    pub(crate) left: Mutex<Vec<(Uuid, Vec<ScopeId>)>>,
    pub(crate) owners: Mutex<Vec<(Option<Uuid>, Uuid)>>,
    pub(crate) broken: AtomicBool,
}

#[async_trait]
impl MembershipHooks for Recorder {
    async fn on_member_leaving(
        &self,
        _conn: &mut PgConnection,
        user: Uuid,
        workspaces: &[ScopeId],
    ) -> Result<Vec<Uuid>, PortError> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(PortError("the hook failed".into()));
        }
        self.left.lock().unwrap().push((user, workspaces.to_vec()));
        Ok(vec![user])
    }

    async fn on_ownership_changed(
        &self,
        _conn: &mut PgConnection,
        _workspace: ScopeId,
        previous: Option<Uuid>,
        heir: Uuid,
    ) -> Result<(), PortError> {
        self.owners.lock().unwrap().push((previous, heir));
        Ok(())
    }
}

pub(crate) struct World {
    pub(crate) test: TestDb,
    pub(crate) tenancy: Tenancy,
    pub(crate) hooks: Arc<Recorder>,
}

impl World {
    pub(crate) async fn new() -> Self {
        Self::with_policy(WorkspacePolicy::default()).await
    }

    pub(crate) async fn with_policy(policy: WorkspacePolicy) -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        kit_jobs::migrate(test.db().pool()).await.unwrap();
        let hooks = Arc::new(Recorder::default());
        let world = Self {
            test,
            tenancy: Tenancy::new(CATALOG, policy, Arc::new(People))
                .unwrap()
                .with_hooks(hooks.clone())
                .with_events(),
            hooks,
        };
        world
            .exec(
                "CREATE TABLE people (id uuid PRIMARY KEY, status text NOT NULL DEFAULT 'active',
                                      email text UNIQUE, created_at timestamptz NOT NULL DEFAULT now())",
            )
            .await;
        world
    }

    /// The same service with other limits.
    pub(crate) fn limited(&self, policy: WorkspacePolicy) -> Tenancy {
        Tenancy::new(CATALOG, policy, Arc::new(People)).unwrap()
    }

    /// A connection. Tests that need no transaction use one that commits each statement.
    pub(crate) async fn conn(&self) -> PoolConnection<Postgres> {
        self.test.db().pool().acquire().await.unwrap()
    }

    pub(crate) async fn begin(&self) -> sqlx::Transaction<'static, Postgres> {
        self.test.db().pool().begin().await.unwrap()
    }

    pub(crate) async fn exec(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(self.test.db().pool())
            .await
            .unwrap();
    }

    pub(crate) async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(self.test.db().pool())
            .await
            .unwrap()
    }

    /// An account with the address `<name>@example.test`.
    pub(crate) async fn person(&self, name: &str) -> Uuid {
        let id = new_id();
        sqlx::query("INSERT INTO people (id, email) VALUES ($1, $2)")
            .bind(id)
            .bind(address(name))
            .execute(self.test.db().pool())
            .await
            .unwrap();
        id
    }

    /// Locks an account as its deletion does.
    pub(crate) async fn lock_person(&self, conn: &mut PgConnection, user: Uuid) {
        sqlx::query("SELECT 1 FROM people WHERE id = $1 FOR UPDATE")
            .bind(user)
            .execute(conn)
            .await
            .unwrap();
    }

    pub(crate) async fn set_status(&self, user: Uuid, status: &str) {
        self.exec(&format!(
            "UPDATE people SET status = '{status}' WHERE id = '{user}'"
        ))
        .await;
    }

    /// An owner and their workspace.
    pub(crate) async fn workspace(&self, owner: &str) -> (Uuid, ScopeId) {
        let owner = self.person(owner).await;
        let mut tx = self.begin().await;
        let made = self
            .tenancy
            .found_workspace(&mut tx, owner, "Corner shop")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (owner, made.id)
    }

    /// An account that is a member already.
    pub(crate) async fn member(
        &self,
        workspace: ScopeId,
        name: &str,
        role: &str,
        list: &[&str],
    ) -> Uuid {
        let user = self.person(name).await;
        self.put(workspace, user, role, list).await;
        user
    }

    pub(crate) async fn put(&self, workspace: ScopeId, user: Uuid, role: &str, list: &[&str]) {
        sqlx::query(
            "INSERT INTO tenancy.members (workspace_id, user_id, role, permissions)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(workspace.as_uuid())
        .bind(user)
        .bind(role)
        .bind(list)
        .execute(self.test.db().pool())
        .await
        .unwrap();
    }

    pub(crate) async fn role(&self, workspace: ScopeId, user: Uuid) -> Option<String> {
        let mut conn = self.conn().await;
        let found = self
            .tenancy
            .member(&mut conn, workspace, user)
            .await
            .unwrap();
        found.map(|member| member.role)
    }

    /// The owners of a workspace: always one.
    pub(crate) async fn owner(&self, workspace: ScopeId) -> Uuid {
        sqlx::query_scalar(
            "SELECT user_id FROM tenancy.members WHERE workspace_id = $1 AND role = $2",
        )
        .bind(workspace.as_uuid())
        .bind(OWNER)
        .fetch_one(self.test.db().pool())
        .await
        .unwrap()
    }

    /// Runs `invite` in a transaction of its own.
    pub(crate) async fn invite(
        &self,
        workspace: ScopeId,
        actor: Uuid,
        new: NewInvitation,
    ) -> Result<CreatedInvitation, TenancyError> {
        let mut tx = self.begin().await;
        let made = self.tenancy.invite(&mut tx, workspace, actor, new).await?;
        tx.commit().await.unwrap();
        Ok(made)
    }

    pub(crate) async fn suspend(&self, workspace: ScopeId) {
        let mut tx = self.begin().await;
        let suspended = mod_tenancy::WorkspaceStatus::Suspended;
        assert!(
            self.tenancy
                .set_status(&mut tx, workspace, suspended)
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();
    }

    /// Kinds of the events so far, in order; and forgets them.
    pub(crate) async fn events(&self) -> Vec<String> {
        let mut rows: Vec<(String, Uuid)> =
            sqlx::query_as("DELETE FROM kit_jobs.jobs RETURNING kind, id")
                .fetch_all(self.test.db().pool())
                .await
                .unwrap();
        rows.sort_by_key(|(_, id)| *id);
        rows.into_iter().map(|(kind, _)| kind).collect()
    }
}

pub(crate) fn address(name: &str) -> String {
    format!("{name}@example.test")
}

/// An invitation by e-mail for `<name>@example.test`.
pub(crate) fn mail(name: &str, role: &str, list: &[&str]) -> NewInvitation {
    NewInvitation {
        email: address(name),
        role: role.to_owned(),
        permissions: list.iter().map(|&key| key.to_owned()).collect(),
        delivery: Delivery::Email,
        keep_previous_owner: false,
    }
}

/// The refusal of a call, by the name clients see.
#[track_caller]
pub(crate) fn refusal<T>(result: Result<T, TenancyError>) -> &'static str {
    match result {
        Ok(_) => "accepted",
        Err(error) => {
            assert!(
                !matches!(error, TenancyError::Db(_) | TenancyError::Port(_)),
                "{error}"
            );
            error.code().1
        }
    }
}
