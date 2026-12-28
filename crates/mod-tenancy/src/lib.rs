//! Workspaces, their members and what each member may do.
//!
//! The application names its permissions and roles in a [`core::PermissionCatalog`]; `Tenancy` keeps workspaces,
//! members and invitations in the schema `tenancy`, and `ScopeGuard` turns a signed-in person into the grant that
//! a tenant transaction of `kit-tenant` asks for. There are no routes: the application has its own and calls these
//! services.
//!
//! # What holds
//!
//! - A workspace has one owner: the database allows no second one, and no method takes the only one away.
//! - Nobody gives a permission they do not hold, or changes a member who holds more than they do.
//! - Changes to one team happen one after the other, each judged by what the one before it left.
//! - An invitation works once and for a limited time. Only the SHA-256 of its token is stored. It ends when whoever
//!   answers for it may no longer give what it offers, and does not work while their account is not active.
//! - A suspended workspace takes nobody in and changes nobody's access. Leaving it, removing a member and revoking an
//!   invitation still work.
//!
//! # Transactions
//!
//! Every method takes a connection. One that changes something wants a transaction of the caller at the isolation level
//! `READ COMMITTED`, the default: it takes locks that must last until the commit, and it reads what others committed while it waited.
//! After an error the caller rolls back. Accounts are locked before workspaces, so a caller that locks an account
//! does it first.
//!
//! # Left to the application
//!
//! - Sending the mail with the link of an invitation.
//! - Rate limits: for the routes that take a token, and for inviting and sending again, each of which mails an address
//!   that the inviter chose. Only open invitations are limited here.
//! - Which workspace a session is in: it stores the id and passes it to the guard.
//! - Closing the live connections of people whose access changed. The results name them; for a workspace that was
//!   suspended it is everybody in [`Tenancy::list_members`].
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use kit_db::{Db, Uuid};
use mod_tenancy::core::{PermissionCatalog, PermissionDef, Preset};
use mod_tenancy::{ScopeGuard, Tenancy, WorkspacePolicy};
use ports::users::UserDirectoryPort;

const CATALOG: PermissionCatalog = PermissionCatalog {
    permissions: &[
        PermissionDef { key: "notes.read", group: "notes", grantable: true },
        PermissionDef { key: "team.manage", group: "team", grantable: true },
    ],
    presets: &[
        Preset { role: "admin", permissions: &["notes.read", "team.manage"] },
        Preset { role: "agent", permissions: &["notes.read"] },
    ],
    manage_members: "team.manage",
    previous_owner: "admin",
};

# async fn demo(db: Db, users: Arc<dyn UserDirectoryPort>, user: Uuid) -> Result<(), Box<dyn std::error::Error>> {
let tenancy = Tenancy::new(CATALOG, WorkspacePolicy::default(), users)?;

let mut tx = db.pool().begin().await?;
let workspace = tenancy.found_workspace(&mut tx, user, "Corner shop").await?;
tx.commit().await?;

let guard = ScopeGuard::new(tenancy);
let mut conn = db.pool().acquire().await?;
let entered = guard.enter(&mut conn, user, Some(workspace.id), None).await?;
entered.require("notes.read")?;
// `entered.grant` opens the tenant transaction.
# Ok(()) }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod access;
#[cfg(feature = "db")]
mod account;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod guard;
#[cfg(feature = "db")]
mod invitation;
#[cfg(feature = "db")]
mod ownership;
#[cfg(feature = "db")]
mod store;
#[cfg(feature = "db")]
mod team;
#[cfg(feature = "db")]
mod workspace;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    pub use crate::error::TenancyError;
    pub use crate::guard::{Entered, ScopeGuard};
    pub use crate::invitation::{
        Accepted, Acceptor, CreatedInvitation, Delivery, Invitation, InvitationPreview,
        InvitationToken, NewInvitation, prune_invitations,
    };
    pub use crate::ownership::Handover;
    pub use crate::store::{Tenancy, WorkspacePolicy, events};
    pub use crate::team::{Member, MemberPatch};
    pub use crate::workspace::{Me, Membership, Workspace};
    pub use ports::tenancy::{
        Holder, MembershipHooks, NoHooks, ScopeId, WorkspaceAccessPort, WorkspaceReadPort,
        WorkspaceStatus,
    };

    /// Migrations of the schema `tenancy`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "tenancy",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[
        closed("workspaces"),
        closed("members"),
        closed("invitations"),
    ];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "tenancy",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
