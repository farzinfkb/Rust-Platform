//! The tenant role: name validation and the attributes it must not have.

use kit_db::sqlx::{self, PgConnection, Row};

use crate::TenantError;

/// Role used by [`crate::Tenant::install`] and [`crate::Tenant::new`].
pub const DEFAULT_ROLE: &str = "kit_tenant";

/// Words that `set_config('role', ...)` or `GRANT` read as something other than a role.
/// `none` matters most: assuming it *resets* the role.
const RESERVED: [&str; 5] = [
    "none",
    "public",
    "current_role",
    "current_user",
    "session_user",
];

/// A validated role name: `^[a-z_][a-z0-9_]{0,62}$`, not reserved, not `pg_*`.
///
/// Such a name needs no escaping inside `"..."` or `'...'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleName(String);

impl Default for RoleName {
    fn default() -> Self {
        Self(DEFAULT_ROLE.to_owned())
    }
}

impl RoleName {
    pub(crate) fn new(name: &str) -> Result<Self, TenantError> {
        let mut chars = name.chars();
        let valid = name.len() <= 63
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            && !name.starts_with("pg_")
            && !RESERVED.contains(&name);
        if valid {
            Ok(Self(name.to_owned()))
        } else {
            Err(TenantError::InvalidRole(name.to_owned()))
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Reads the role from the catalog: `None` if it does not exist, otherwise `Some` with the
    /// first reason it is unsafe, if any.
    pub(crate) async fn inspect(
        &self,
        conn: &mut PgConnection,
    ) -> Result<Option<Option<&'static str>>, sqlx::Error> {
        const REASONS: [&str; 7] = [
            "it is a superuser",
            "it has BYPASSRLS",
            "it can log in",
            "it has CREATEROLE",
            "it has CREATEDB",
            "it has REPLICATION",
            "it is a member of another role",
        ];
        let row = sqlx::query(
            "SELECT ARRAY[r.rolsuper, r.rolbypassrls, r.rolcanlogin, r.rolcreaterole,
                          r.rolcreatedb, r.rolreplication,
                          EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid)]
               FROM pg_catalog.pg_roles r WHERE r.rolname = $1",
        )
        .bind(self.as_str())
        .fetch_optional(conn)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let flags: Vec<bool> = row.try_get(0)?;
        Ok(Some(
            flags
                .into_iter()
                .zip(REASONS)
                .find_map(|(set, reason)| set.then_some(reason)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_identifiers() {
        assert_eq!(RoleName::new(DEFAULT_ROLE).unwrap(), RoleName::default());
        for name in ["_a", "app1_tenant", &"a".repeat(63)] {
            assert_eq!(RoleName::new(name).unwrap().as_str(), name);
        }
    }

    #[test]
    fn refuses_everything_else() {
        let long = "a".repeat(64);
        for name in [
            "",
            "1a",
            "A",
            "a-b",
            "a b",
            "a\"b",
            "a'b",
            "a;b",
            "é",
            "none",
            "public",
            "current_user",
            "current_role",
            "session_user",
            "pg_read_all_data",
            &long,
        ] {
            assert!(
                matches!(RoleName::new(name), Err(TenantError::InvalidRole(_))),
                "{name:?}"
            );
        }
    }
}
