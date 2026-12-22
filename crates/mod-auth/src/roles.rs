//! `RolePort`: grant and revoke roles by name for other modules (reseller approval).
//!
//! Security notes: this is the only way another module changes `auth.user_roles`. It refuses
//! staff roles, so a module bug can never hand out staff permissions; only roles with
//! `staff = false` can be granted or revoked here. Permissions are computed per request from
//! `auth.user_roles` (see `session::permissions`), so a change applies to the user's very next
//! request, with no session refresh and no cache to invalidate.

use async_trait::async_trait;
use kit_db::Uuid;
use ports::PortError;
use ports::users::RolePort;

/// Stateless: works inside the caller's connection (and transaction).
#[derive(Clone, Default)]
pub struct RoleService;

/// The role's id when it exists and is not a staff role.
async fn grantable(
    conn: &mut kit_db::sqlx::PgConnection,
    role_name: &str,
) -> Result<Uuid, PortError> {
    let row: Option<(Uuid, bool, bool)> =
        kit_db::sqlx::query_as("SELECT id, staff, all_perms FROM auth.roles WHERE name = $1")
            .bind(role_name)
            .fetch_optional(&mut *conn)
            .await?;
    match row {
        None => Err(PortError(format!("unknown role {role_name}"))),
        Some((_, true, _) | (_, _, true)) => Err(PortError(format!(
            "role {role_name} is a staff role and cannot be changed through RolePort"
        ))),
        Some((id, false, false)) => Ok(id),
    }
}

#[async_trait]
impl RolePort for RoleService {
    async fn grant_role(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
        role_name: &str,
    ) -> Result<bool, PortError> {
        let role = grantable(conn, role_name).await?;
        let done = kit_db::sqlx::query(
            "INSERT INTO auth.user_roles (user_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(user)
        .bind(role)
        .execute(&mut *conn)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn revoke_role(
        &self,
        conn: &mut kit_db::sqlx::PgConnection,
        user: Uuid,
        role_name: &str,
    ) -> Result<bool, PortError> {
        let role = grantable(conn, role_name).await?;
        let done =
            kit_db::sqlx::query("DELETE FROM auth.user_roles WHERE user_id = $1 AND role_id = $2")
                .bind(user)
                .bind(role)
                .execute(&mut *conn)
                .await?;
        Ok(done.rows_affected() == 1)
    }
}

/// A role the app wants on a new installation (see [`apply_default_roles`]).
#[derive(Debug, Clone, Copy)]
pub struct DefaultRole {
    /// Fixed id, so every installation (and a database migrated from older seeds) agrees.
    pub id: Uuid,
    /// Unique role name; [`RoleService`] and staff creation refer to roles by it.
    pub name: &'static str,
    /// Staff roles apply to staff sessions; others to customer sessions.
    pub staff: bool,
    /// Permission names the role grants, such as `users.view`.
    pub perms: &'static [&'static str],
    /// Built-in roles cannot be renamed or deleted.
    pub built_in: bool,
}

/// Creates the app's default roles that do not exist yet, matched by id or name. An existing
/// role is never changed, so what the owner edited (or a role they made under the same name)
/// stays as it is. A role the owner deleted comes back on the next call (its id and name are
/// free again), so an app that runs this at every start treats its default roles as permanent;
/// built-in roles cannot be deleted anyway.
///
/// Security notes: never grants `all_perms`; only `owner` (seeded by the module) has it.
pub async fn apply_default_roles(
    db: &kit_db::Db,
    roles: &[DefaultRole],
) -> Result<(), kit_db::sqlx::Error> {
    for r in roles {
        let perms: Vec<&str> = r.perms.to_vec();
        kit_db::sqlx::query(
            "INSERT INTO auth.roles (id, name, staff, perms, built_in) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT DO NOTHING",
        )
        .bind(r.id)
        .bind(r.name)
        .bind(r.staff)
        .bind(&perms)
        .bind(r.built_in)
        .execute(db.pool())
        .await?;
    }
    Ok(())
}
