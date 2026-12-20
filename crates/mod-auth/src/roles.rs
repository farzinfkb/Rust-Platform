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
