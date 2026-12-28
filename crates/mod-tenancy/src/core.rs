//! Permissions, roles and who may give what. No I/O: builds for wasm32 without default features.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

/// The role that holds every permission. A workspace has one owner.
pub const OWNER: &str = "owner";
/// The role that holds a list of its own instead of a preset.
pub const CUSTOM: &str = "custom";

/// One thing a member can be allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionDef {
    /// Its name, such as `team.manage`.
    pub key: &'static str,
    /// The heading a client lists it under.
    pub group: &'static str,
    /// Whether it can be on the list of a [`CUSTOM`] member. A preset can hold it either way.
    pub grantable: bool,
}

/// A role with a fixed set of permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    /// Its key: a lower-case letter, then at most 31 of `a-z`, `0-9` and `_`.
    pub role: &'static str,
    /// What it holds.
    pub permissions: &'static [&'static str],
}

/// The permissions and roles of an application.
#[derive(Debug, Clone, Copy)]
pub struct PermissionCatalog {
    /// Every permission, in the order in which answers list them.
    pub permissions: &'static [PermissionDef],
    /// Every role besides [`OWNER`] and [`CUSTOM`].
    pub presets: &'static [Preset],
    /// Its holders change members and invite.
    pub manage_members: &'static str,
    /// The preset of an owner who hands the workspace over and stays.
    pub previous_owner: &'static str,
}

/// What is wrong with a [`PermissionCatalog`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CatalogError {
    /// The permission is listed twice.
    #[error("permission {0} is listed twice")]
    RepeatedPermission(&'static str),
    /// The role is listed twice.
    #[error("role {0} is listed twice")]
    RepeatedRole(&'static str),
    /// The key of the role is reserved or not in the form that [`Preset::role`] asks for.
    #[error("role {0} is reserved or malformed")]
    RoleKey(&'static str),
    /// A preset or [`PermissionCatalog::manage_members`] names a permission that is not listed.
    #[error("permission {0} is not listed")]
    UnknownPermission(&'static str),
    /// [`PermissionCatalog::previous_owner`] names no preset.
    #[error("role {0} is not listed")]
    UnknownRole(&'static str),
}

/// What somebody may do in one workspace.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Access {
    owner: bool,
    permissions: Vec<&'static str>,
}

impl Access {
    /// Whether they own the workspace.
    #[must_use]
    pub fn is_owner(&self) -> bool {
        self.owner
    }

    /// Whether they hold the permission.
    #[must_use]
    pub fn holds(&self, permission: &str) -> bool {
        self.permissions.contains(&permission)
    }

    /// What they hold, in the order of the catalog.
    #[must_use]
    pub fn permissions(&self) -> &[&'static str] {
        &self.permissions
    }

    /// The list of [`Access::permissions`] itself.
    #[must_use]
    pub fn into_permissions(self) -> Vec<&'static str> {
        self.permissions
    }

    fn covers(&self, other: &Self) -> bool {
        other.permissions.iter().all(|key| self.holds(key))
    }
}

impl PermissionCatalog {
    /// Finds the first mistake.
    ///
    /// # Errors
    ///
    /// [`CatalogError`] names it.
    pub fn check(&self) -> Result<(), CatalogError> {
        let mut keys = BTreeSet::new();
        for permission in self.permissions {
            if !keys.insert(permission.key) {
                return Err(CatalogError::RepeatedPermission(permission.key));
            }
        }
        let mut roles = BTreeSet::new();
        for preset in self.presets {
            if !is_role_key(preset.role) || [OWNER, CUSTOM].contains(&preset.role) {
                return Err(CatalogError::RoleKey(preset.role));
            }
            if !roles.insert(preset.role) {
                return Err(CatalogError::RepeatedRole(preset.role));
            }
            if let Some(key) = preset.permissions.iter().find(|key| !keys.contains(*key)) {
                return Err(CatalogError::UnknownPermission(key));
            }
        }
        if !keys.contains(self.manage_members) {
            return Err(CatalogError::UnknownPermission(self.manage_members));
        }
        if !roles.contains(self.previous_owner) {
            return Err(CatalogError::UnknownRole(self.previous_owner));
        }
        Ok(())
    }

    /// What a member with this role holds. `stored` counts for [`CUSTOM`] only, and only what is
    /// grantable today. A role that the catalog no longer has holds nothing.
    #[must_use]
    pub fn access(&self, role: &str, stored: &[String]) -> Access {
        let preset = self.presets.iter().find(|preset| preset.role == role);
        let permissions = self
            .permissions
            .iter()
            .filter(|permission| match role {
                OWNER => true,
                CUSTOM => permission.grantable && stored.iter().any(|key| key == permission.key),
                _ => preset.is_some_and(|preset| preset.permissions.contains(&permission.key)),
            })
            .map(|permission| permission.key)
            .collect();
        Access {
            owner: role == OWNER,
            permissions,
        }
    }

    /// Whether they change members and invite at all.
    #[must_use]
    pub fn manages(&self, access: &Access) -> bool {
        access.holds(self.manage_members)
    }

    /// Whether `giver` may give this role with this list: they manage members and hold everything it
    /// holds, and every name on the list is grantable. Only the owner gives [`OWNER`]. A list goes with
    /// [`CUSTOM`] only.
    #[must_use]
    pub fn can_give(&self, giver: &Access, role: &str, stored: &[String]) -> bool {
        let known = [OWNER, CUSTOM].contains(&role) || self.presets.iter().any(|p| p.role == role);
        let grantable = |key: &String| self.permissions.iter().any(|p| p.grantable && p.key == key);
        let list = match role {
            CUSTOM => stored.iter().all(grantable),
            _ => stored.is_empty(),
        };
        known
            && list
            && self.manages(giver)
            && (role != OWNER || giver.owner)
            && giver.covers(&self.access(role, stored))
    }

    /// Whether `actor` may change or remove a member who has `target`: they manage members and hold
    /// everything that member holds. Nobody changes an owner this way.
    #[must_use]
    pub fn can_change(&self, actor: &Access, target: &Access) -> bool {
        self.manages(actor) && !target.owner && actor.covers(target)
    }
}

fn is_role_key(key: &str) -> bool {
    key.len() <= 32
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// What the database keeps of the token of an invitation: SHA-256 of its text. An import of
/// invitations from elsewhere stores the same, and their links go on working.
#[must_use]
pub fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// A name without the blanks around it, if 1 to 200 characters are left and none is a control
/// character.
#[must_use]
pub fn workspace_name(name: &str) -> Option<&str> {
    let name = name.trim();
    let fits = (1..=200).contains(&name.chars().count()) && !name.chars().any(char::is_control);
    fits.then_some(name)
}

/// Whether `email` can be compared with stored addresses: in lower case, at least 3 characters and at most 254 bytes, with an `@` and
/// without blanks. The application brings an address that somebody typed into that form.
#[must_use]
pub fn is_normal_email(email: &str) -> bool {
    email.len() <= 254
        && email.chars().count() >= 3
        && email.contains('@')
        && email == email.to_lowercase()
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn permission(key: &'static str, grantable: bool) -> PermissionDef {
        PermissionDef {
            key,
            group: "g",
            grantable,
        }
    }

    const PERMISSIONS: &[PermissionDef] = &[
        permission("read", true),
        permission("team", true),
        permission("keys", false),
        permission("delete", false),
    ];
    const ADMIN: Preset = Preset {
        role: "admin",
        permissions: &["keys", "read", "team"],
    };
    const AGENT: Preset = Preset {
        role: "agent",
        permissions: &["read"],
    };
    const CATALOG: PermissionCatalog = PermissionCatalog {
        permissions: PERMISSIONS,
        presets: &[ADMIN, AGENT],
        manage_members: "team",
        previous_owner: "admin",
    };

    fn list(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|&key| key.to_owned()).collect()
    }

    #[test]
    fn each_role_holds_its_own_part_in_the_order_of_the_catalog() {
        let held = |role, stored: &[&str]| CATALOG.access(role, &list(stored)).into_permissions();
        assert_eq!(held(OWNER, &[]), ["read", "team", "keys", "delete"]);
        assert_eq!(held("admin", &[]), ["read", "team", "keys"]);
        assert_eq!(held("agent", &["team"]), ["read"]);
        assert_eq!(held(CUSTOM, &["team", "read"]), ["read", "team"]);
        // Not grantable, unknown, and a role that is gone.
        assert!(held(CUSTOM, &["keys", "delete", "gone"]).is_empty());
        assert!(held("gone", &["read"]).is_empty());
    }

    #[test]
    fn nobody_gives_what_they_do_not_hold() {
        let owner = CATALOG.access(OWNER, &[]);
        let admin = CATALOG.access("admin", &[]);
        let agent = CATALOG.access("agent", &[]);
        let lead = CATALOG.access(CUSTOM, &list(&["read", "team"]));
        let gives = |giver, role, stored: &[&str]| CATALOG.can_give(giver, role, &list(stored));
        for (giver, role, stored, expected) in [
            (&owner, OWNER, &[][..], true),
            (&admin, OWNER, &[], false),
            (&owner, "admin", &[], true),
            (&admin, "admin", &[], true),
            (&lead, "admin", &[], false),
            (&lead, "agent", &[], true),
            (&lead, CUSTOM, &["read", "team"], true),
            (&lead, CUSTOM, &[], true),
            (&agent, "agent", &[], false),
            // Not even the owner gives what is not grantable, unknown, or a list with a preset.
            (&owner, CUSTOM, &["keys"], false),
            (&owner, CUSTOM, &["read", "gone"], false),
            (&owner, "agent", &["read"], false),
            (&owner, "gone", &[], false),
        ] {
            assert_eq!(gives(giver, role, stored), expected, "{role} {stored:?}");
        }
    }

    #[test]
    fn whoever_holds_everything_is_still_no_owner() {
        const ALL: PermissionCatalog = PermissionCatalog {
            permissions: &[permission("team", true)],
            presets: &[Preset {
                role: "admin",
                permissions: &["team"],
            }],
            manage_members: "team",
            previous_owner: "admin",
        };
        let (owner, admin) = (ALL.access(OWNER, &[]), ALL.access("admin", &[]));
        assert_eq!(owner.permissions(), admin.permissions());
        assert!(!ALL.can_give(&admin, OWNER, &[]));
        assert!(!ALL.can_change(&admin, &owner));
        assert!(!ALL.can_change(&owner, &owner));
    }

    #[test]
    fn a_member_is_changed_only_from_above_or_beside() {
        let owner = CATALOG.access(OWNER, &[]);
        let admin = CATALOG.access("admin", &[]);
        let agent = CATALOG.access("agent", &[]);
        let lead = CATALOG.access(CUSTOM, &list(&["read", "team"]));
        for (actor, target, expected) in [
            (&owner, &admin, true),
            (&admin, &admin, true),
            (&admin, &lead, true),
            (&lead, &admin, false),
            (&lead, &agent, true),
            (&agent, &agent, false),
        ] {
            assert_eq!(CATALOG.can_change(actor, target), expected);
        }
    }

    #[test]
    fn mistakes_in_a_catalog_are_named() {
        assert_eq!(CATALOG.check(), Ok(()));
        let with = |presets| PermissionCatalog { presets, ..CATALOG }.check();
        assert_eq!(
            with(&[AGENT, ADMIN, AGENT]),
            Err(CatalogError::RepeatedRole("agent"))
        );
        assert_eq!(with(&[AGENT]), Err(CatalogError::UnknownRole("admin")));
        const OWN: Preset = Preset {
            role: OWNER,
            ..ADMIN
        };
        const LIST: Preset = Preset {
            role: CUSTOM,
            ..ADMIN
        };
        const LOUD: Preset = Preset {
            role: "Admin",
            ..ADMIN
        };
        const EMPTY: Preset = Preset { role: "", ..ADMIN };
        assert_eq!(with(&[OWN]), Err(CatalogError::RoleKey(OWNER)));
        assert_eq!(with(&[LIST]), Err(CatalogError::RoleKey(CUSTOM)));
        assert_eq!(with(&[LOUD]), Err(CatalogError::RoleKey("Admin")));
        assert_eq!(with(&[EMPTY]), Err(CatalogError::RoleKey("")));
        const BAD: Preset = Preset {
            role: "admin",
            permissions: &["gone"],
        };
        assert_eq!(with(&[BAD]), Err(CatalogError::UnknownPermission("gone")));
        const TWICE: &[PermissionDef] = &[permission("read", true), permission("read", false)];
        let twice = PermissionCatalog {
            permissions: TWICE,
            ..CATALOG
        };
        assert_eq!(twice.check(), Err(CatalogError::RepeatedPermission("read")));
        let nobody = PermissionCatalog {
            manage_members: "gone",
            ..CATALOG
        };
        assert_eq!(nobody.check(), Err(CatalogError::UnknownPermission("gone")));
    }

    #[test]
    fn the_hash_is_that_of_the_text() {
        // `printf abc | sha256sum`
        let hex: String = hash_token("abc")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn names_and_addresses() {
        assert_eq!(workspace_name("  کافه  "), Some("کافه"));
        assert_eq!(workspace_name(&"ن".repeat(200)).map(str::len), Some(400));
        for bad in ["", "  ", "a\0b", "a\nb"] {
            assert_eq!(workspace_name(bad), None, "{bad:?}");
        }
        assert_eq!(workspace_name(&"n".repeat(201)), None);
        assert!(is_normal_email("ann@example.test"));
        for bad in [
            "a@",
            // Three bytes, two characters.
            "é@",
            "Ann@example.test",
            " ann@example.test",
            "ann",
            "a\0@b.c",
        ] {
            assert!(!is_normal_email(bad), "{bad:?}");
        }
        assert!(!is_normal_email(&format!("{}@b.c", "a".repeat(251))));
    }
}
