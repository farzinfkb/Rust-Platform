//! Invitations by one-time link.

use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, AssertSqlSafe, FromRow, PgConnection, PgPool, Row as _, postgres::PgRow};
use kit_db::{Batched, Batches, Uuid, new_id};
use ports::tenancy::{ScopeId, WorkspaceStatus};
use serde_json::json;
use zeroize::Zeroizing;

use crate::core::{Access, CUSTOM, OWNER, hash_token, is_normal_email};
use crate::ownership::Handover;
use crate::store::{events, held, lock_active, parse_status, refuse_suspended};
use crate::{Tenancy, TenancyError};

/// An invitation that still can be accepted. Rows that failed one of these tests answer like unknown ones.
const USABLE: &str = "accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()";

const COLUMNS: &str = "id, workspace_id, email, role, permissions, keep_previous_owner, delivery, \
                       invited_by, expires_at, created_at";

/// How the link gets to the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The application mails it to the address. Whoever has the link reads that mailbox.
    Email,
    /// The inviter passes it on. Whoever has the link says nothing about the address.
    Link,
}

impl Delivery {
    /// The stored name, `email` or `link`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Link => "link",
        }
    }
}

/// Whom to invite, to what.
#[derive(Clone, PartialEq, Eq)]
pub struct NewInvitation {
    /// The address, in the form that [`is_normal_email`] asks for.
    pub email: String,
    /// The role: a preset, [`CUSTOM`], or [`OWNER`] to hand the workspace over.
    pub role: String,
    /// The list of a [`CUSTOM`] member; empty for every other role.
    pub permissions: Vec<String>,
    /// How the link gets there. An owner is invited by e-mail only.
    pub delivery: Delivery,
    /// Whether the owner stays as a member when a new [`OWNER`] accepts. Means nothing for other roles.
    pub keep_previous_owner: bool,
}

/// Leaves the address out.
impl std::fmt::Debug for NewInvitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewInvitation")
            .field("role", &self.role)
            .field("delivery", &self.delivery)
            .finish_non_exhaustive()
    }
}

/// An open invitation, as its workspace sees it.
#[derive(Clone, PartialEq, Eq)]
pub struct Invitation {
    /// Its id.
    pub id: Uuid,
    /// The workspace it leads to.
    pub workspace: ScopeId,
    /// The invited address.
    pub email: String,
    /// The offered role.
    pub role: String,
    /// The stored list of a [`CUSTOM`] role.
    pub permissions: Vec<String>,
    /// Whether the owner stays when a new one accepts.
    pub keep_previous_owner: bool,
    /// How the link was sent last.
    pub delivery: Delivery,
    /// Who answers for it: who sent it last.
    pub invited_by: Uuid,
    /// Until when it works. One past this can be sent again.
    pub expires_at: DateTime<Utc>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
}

/// Leaves the address out.
impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("id", &self.id)
            .field("workspace", &self.workspace)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl FromRow<'_, PgRow> for Invitation {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let delivery = match row.try_get("delivery")? {
            "email" => Delivery::Email,
            "link" => Delivery::Link,
            _ => return Err(sqlx::Error::Decode("unknown delivery".into())),
        };
        Ok(Self {
            id: row.try_get("id")?,
            workspace: ScopeId::from_uuid(row.try_get("workspace_id")?),
            email: row.try_get("email")?,
            role: row.try_get("role")?,
            permissions: row.try_get("permissions")?,
            keep_previous_owner: row.try_get("keep_previous_owner")?,
            delivery,
            invited_by: row.try_get("invited_by")?,
            expires_at: row.try_get("expires_at")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

/// The secret part of a link: 64 hexadecimal digits. It is in no log and in no table, and wiped after use.
#[derive(Clone)]
pub struct InvitationToken(Zeroizing<String>);

impl InvitationToken {
    fn new() -> Result<Self, TenancyError> {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut bytes = Zeroizing::new([0u8; 32]);
        getrandom::fill(bytes.as_mut_slice())
            .map_err(|error| ports::PortError(format!("no random bytes: {error}")))?;
        let digit = |nibble: u8| char::from(DIGITS[usize::from(nibble & 0x0f)]);
        // Full size from the start: a string that grows leaves copies behind.
        let mut text = Zeroizing::new(String::with_capacity(64));
        for byte in bytes.iter() {
            text.push(digit(byte >> 4));
            text.push(digit(*byte));
        }
        Ok(Self(text))
    }

    /// The text for the link.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Never the token.
impl std::fmt::Debug for InvitationToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InvitationToken(..)")
    }
}

/// An invitation and the token of its link, which is shown this once.
#[derive(Debug, Clone)]
pub struct CreatedInvitation {
    /// The invitation.
    pub invitation: Invitation,
    /// The secret of the link.
    pub token: InvitationToken,
}

/// What somebody with a working link may see before they accept.
#[derive(Clone, PartialEq, Eq)]
pub struct InvitationPreview {
    /// The workspace.
    pub workspace: ScopeId,
    /// Its name.
    pub workspace_name: String,
    /// The invited address. A new account is made for this one.
    pub email: String,
    /// The offered role.
    pub role: String,
    /// What it holds, in the order of the catalog.
    pub permissions: Vec<&'static str>,
    /// How the link was sent. Only [`Delivery::Email`] confirms the address.
    pub delivery: Delivery,
    /// Until when it works.
    pub expires_at: DateTime<Utc>,
}

/// Leaves the address out.
impl std::fmt::Debug for InvitationPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvitationPreview")
            .field("workspace", &self.workspace)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

/// Who accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acceptor {
    /// Somebody who is signed in. Their confirmed address must be the invited one.
    Existing(Uuid),
    /// An account that the application made for [`InvitationPreview::email`] in this very transaction. It may have no
    /// confirmed address yet; one with another address is refused. Never pass an account that existed before.
    New(Uuid),
}

/// What accepting did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Accepted {
    /// The workspace the person is in now.
    pub workspace: ScopeId,
    /// Their role there. A member who accepts an invitation to a lesser or greater role keeps the one they have,
    /// unless they become the owner.
    pub role: String,
    /// Whether they were no member before.
    pub joined: bool,
    /// The link came by e-mail, so the invited address is theirs: the application may mark that of a new
    /// account as confirmed.
    pub confirms_address: bool,
    /// Whose access a hand-over changed; empty for every role but [`OWNER`].
    pub handover: Handover,
}

/// Deletes invitations of any state whose time ran out more than `older_than` ago, in batches. One that was accepted or
/// revoked early waits for that time too. They hold addresses, so do not keep them for long.
///
/// # Errors
///
/// The database failed. The batches before it stay deleted.
pub async fn prune_invitations(
    pool: &PgPool,
    older_than: Duration,
    batches: Batches,
) -> Result<Batched, TenancyError> {
    let done = kit_db::delete_older_than(
        pool,
        "tenancy.invitations",
        "expires_at",
        older_than,
        batches,
    )
    .await?;
    Ok(done)
}

impl Tenancy {
    /// Invites an address. The application sends the link, or shows it, after the commit.
    ///
    /// # Errors
    ///
    /// [`TenancyError`] says which rule refused it.
    pub async fn invite(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        new: NewInvitation,
    ) -> Result<CreatedInvitation, TenancyError> {
        let (giver, status) = self.lock_as_manager(conn, workspace, actor).await?;
        refuse_suspended(status)?;
        if !is_normal_email(&new.email) {
            return Err(TenancyError::InvalidEmail);
        }
        if new.role != CUSTOM && !new.permissions.is_empty() {
            return Err(TenancyError::OnlyCustomHasList);
        }
        self.check_offer(&giver, &new.role, &new.permissions, new.delivery)?;
        if let Some(user) = self.users.find_by_email(conn, &new.email).await?
            && held(conn, workspace, user).await?.is_some()
        {
            return Err(TenancyError::AlreadyMember);
        }
        // An expired one still holds the place of the address.
        sqlx::query(
            "UPDATE tenancy.invitations SET revoked_at = now()
              WHERE workspace_id = $1 AND email = $2 AND expires_at <= now()
                AND accepted_at IS NULL AND revoked_at IS NULL",
        )
        .bind(workspace.as_uuid())
        .bind(&new.email)
        .execute(&mut *conn)
        .await?;
        self.check_room(conn, workspace, None).await?;
        let access = self.catalog.access(&new.role, &new.permissions);
        let stored: &[&str] = if new.role == CUSTOM {
            access.permissions()
        } else {
            &[]
        };
        let token = InvitationToken::new()?;
        let invitation: Option<Invitation> = sqlx::query_as(AssertSqlSafe(format!(
            "INSERT INTO tenancy.invitations
                    (id, workspace_id, email, role, permissions, keep_previous_owner, delivery,
                     token_hash, invited_by, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now() + make_interval(days => $10))
             ON CONFLICT (workspace_id, email) WHERE accepted_at IS NULL AND revoked_at IS NULL
             DO NOTHING
             RETURNING {COLUMNS}"
        )))
        .bind(new_id())
        .bind(workspace.as_uuid())
        .bind(&new.email)
        .bind(&new.role)
        .bind(stored)
        .bind(new.role == OWNER && new.keep_previous_owner)
        .bind(new.delivery.as_str())
        .bind(hash_token(token.expose()).as_slice())
        .bind(actor)
        .bind(i32::from(self.policy.invitation_days))
        .fetch_optional(&mut *conn)
        .await?;
        let invitation = invitation.ok_or(TenancyError::InvitationOpen)?;
        let payload = json!({"workspace": workspace, "invitation": invitation.id});
        self.emit(conn, events::INVITATION_CREATED, payload).await?;
        Ok(CreatedInvitation { invitation, token })
    }

    fn check_offer(
        &self,
        giver: &Access,
        role: &str,
        stored: &[String],
        delivery: Delivery,
    ) -> Result<(), TenancyError> {
        if !self.catalog.can_give(giver, role, stored) {
            return Err(TenancyError::CannotGrant);
        }
        if role == OWNER && delivery != Delivery::Email {
            return Err(TenancyError::EmailRequired);
        }
        Ok(())
    }

    /// Whether one more invitation fits, `except` not counted. The caller holds the workspace's lock.
    async fn check_room(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        except: Option<Uuid>,
    ) -> Result<(), TenancyError> {
        let open: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT count(*) FROM tenancy.invitations
              WHERE workspace_id = $1 AND id IS DISTINCT FROM $2 AND {USABLE}"
        )))
        .bind(workspace.as_uuid())
        .bind(except)
        .fetch_one(conn)
        .await?;
        if open < i64::from(self.policy.max_open_invitations) {
            Ok(())
        } else {
            Err(TenancyError::InvitationLimit)
        }
    }

    /// The invitations of a workspace that were neither accepted nor revoked, expired ones included, by id: at most
    /// `limit` (1 to 500) after `after`. The caller has checked who asks.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn list_invitations(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<Invitation>, TenancyError> {
        let found = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tenancy.invitations
              WHERE workspace_id = $1 AND id > $2 AND accepted_at IS NULL AND revoked_at IS NULL
              ORDER BY id LIMIT $3"
        )))
        .bind(workspace.as_uuid())
        .bind(after.unwrap_or(Uuid::nil()))
        .bind(i64::from(limit.clamp(1, 500)))
        .fetch_all(conn)
        .await?;
        Ok(found)
    }

    async fn open_invitation(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        id: Uuid,
    ) -> Result<Invitation, TenancyError> {
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tenancy.invitations
              WHERE id = $2 AND workspace_id = $1 AND accepted_at IS NULL AND revoked_at IS NULL"
        )))
        .bind(workspace.as_uuid())
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or(TenancyError::InvitationNotFound)
    }

    /// Gives an open or expired invitation a new link and its full time again. The link before stops working, and `actor`
    /// answers for the invitation from now on.
    ///
    /// # Errors
    ///
    /// [`TenancyError`] says which rule refused it.
    pub async fn resend_invitation(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        id: Uuid,
        delivery: Delivery,
    ) -> Result<CreatedInvitation, TenancyError> {
        let (giver, status) = self.lock_as_manager(conn, workspace, actor).await?;
        refuse_suspended(status)?;
        let old = self.open_invitation(conn, workspace, id).await?;
        self.check_offer(&giver, &old.role, &old.permissions, delivery)?;
        self.check_room(conn, workspace, Some(id)).await?;
        let token = InvitationToken::new()?;
        let invitation = sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE tenancy.invitations
                SET token_hash = $2, delivery = $3, invited_by = $4,
                    expires_at = now() + make_interval(days => $5)
              WHERE id = $1
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .bind(hash_token(token.expose()).as_slice())
        .bind(delivery.as_str())
        .bind(actor)
        .bind(i32::from(self.policy.invitation_days))
        .fetch_one(conn)
        .await?;
        Ok(CreatedInvitation { invitation, token })
    }

    /// Ends an open invitation. `actor` could have sent it, or owns the workspace.
    ///
    /// # Errors
    ///
    /// [`TenancyError`] says which rule refused it.
    pub async fn revoke_invitation(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        id: Uuid,
    ) -> Result<(), TenancyError> {
        let (giver, _) = self.lock_as_manager(conn, workspace, actor).await?;
        let old = self.open_invitation(conn, workspace, id).await?;
        // The owner always may: a role that left the catalog can be given by nobody.
        if !giver.is_owner() && !self.catalog.can_give(&giver, &old.role, &old.permissions) {
            return Err(TenancyError::CannotGrant);
        }
        sqlx::query("UPDATE tenancy.invitations SET revoked_at = now() WHERE id = $1")
            .bind(id)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// What a link offers.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvitationInvalid`] for every link that does not work, [`TenancyError::WorkspaceSuspended`], or a
    /// failure.
    pub async fn preview_invitation(
        &self,
        conn: &mut PgConnection,
        token: &str,
    ) -> Result<InvitationPreview, TenancyError> {
        let found = usable(conn, token).await?;
        self.check_inviter(conn, &found).await?;
        let (name, status): (String, String) =
            sqlx::query_as("SELECT name, status FROM tenancy.workspaces WHERE id = $1")
                .bind(found.workspace.as_uuid())
                .fetch_optional(conn)
                .await?
                .ok_or(TenancyError::InvitationInvalid)?;
        if parse_status(&status)? == WorkspaceStatus::Suspended {
            return Err(TenancyError::WorkspaceSuspended);
        }
        Ok(InvitationPreview {
            workspace: found.workspace,
            workspace_name: name,
            permissions: self
                .catalog
                .access(&found.role, &found.permissions)
                .into_permissions(),
            email: found.email,
            role: found.role,
            delivery: found.delivery,
            expires_at: found.expires_at,
        })
    }

    /// Uses a link: the person joins, or becomes the owner. For a new account the application makes the account first, in
    /// the same transaction.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvitationInvalid`] for every link that does not work, [`TenancyError::AccountInactive`],
    /// [`TenancyError::IdentityUnconfirmed`], [`TenancyError::InvitationEmailMismatch`],
    /// [`TenancyError::WorkspaceSuspended`], or a failure.
    pub async fn accept_invitation(
        &self,
        conn: &mut PgConnection,
        token: &str,
        acceptor: Acceptor,
    ) -> Result<Accepted, TenancyError> {
        let found = usable(conn, token).await?;
        let workspace = found.workspace;
        let (Acceptor::Existing(user) | Acceptor::New(user)) = acceptor;
        if !self.lock_account(conn, user).await? {
            return Err(TenancyError::AccountInactive);
        }
        self.check_address(conn, acceptor, &found.email).await?;
        lock_active(conn, workspace)
            .await
            .map_err(|error| match error {
                TenancyError::WorkspaceNotFound => TenancyError::InvitationInvalid,
                other => other,
            })?;
        // The token again: it may have been used, revoked or replaced while this waited for the lock.
        let claimed = sqlx::query(AssertSqlSafe(format!(
            "UPDATE tenancy.invitations SET accepted_at = now(), accepted_by = $3
              WHERE id = $1 AND token_hash = $2 AND {USABLE}"
        )))
        .bind(found.id)
        .bind(hash_token(token).as_slice())
        .bind(user)
        .execute(&mut *conn)
        .await?;
        if claimed.rows_affected() != 1 {
            return Err(TenancyError::InvitationInvalid);
        }
        self.check_inviter(conn, &found).await?;
        let before = held(conn, workspace, user).await?;
        let joined = before.is_none();
        let mut handover = Handover::default();
        let role = if found.role == OWNER {
            handover = self
                .change_owner(conn, workspace, user, found.keep_previous_owner)
                .await?;
            found.role
        } else if let Some((role, _)) = before {
            role
        } else {
            self.join(conn, user, &found).await?;
            found.role
        };
        Ok(Accepted {
            workspace,
            role,
            joined,
            confirms_address: found.delivery == Delivery::Email,
            handover,
        })
    }

    async fn check_address(
        &self,
        conn: &mut PgConnection,
        acceptor: Acceptor,
        invited: &str,
    ) -> Result<(), TenancyError> {
        match acceptor {
            Acceptor::Existing(user) => match self.address(conn, user).await? {
                None => Err(TenancyError::IdentityUnconfirmed),
                Some(address) if address != invited => Err(TenancyError::InvitationEmailMismatch),
                Some(_) => Ok(()),
            },
            // The address is already confirmed for somebody else, who should sign in.
            Acceptor::New(user) => match self.users.find_by_email(conn, invited).await? {
                Some(owner) if owner != user => Err(TenancyError::InvitationEmailMismatch),
                Some(_) => Ok(()),
                None if self.address(conn, user).await?.is_some() => {
                    Err(TenancyError::InvitationEmailMismatch)
                }
                None => Ok(()),
            },
        }
    }

    /// Whether the inviter could still send it: their account is active and they may give what it offers.
    async fn check_inviter(
        &self,
        conn: &mut PgConnection,
        invitation: &Invitation,
    ) -> Result<(), TenancyError> {
        let inviter = held(conn, invitation.workspace, invitation.invited_by).await?;
        let able = inviter.is_some_and(|inviter| {
            self.catalog.can_give(
                &self.access(&inviter),
                &invitation.role,
                &invitation.permissions,
            )
        });
        if able && self.is_active(conn, invitation.invited_by).await? {
            Ok(())
        } else {
            Err(TenancyError::InvitationInvalid)
        }
    }

    async fn join(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        invitation: &Invitation,
    ) -> Result<(), TenancyError> {
        sqlx::query(
            "INSERT INTO tenancy.members
                    (workspace_id, user_id, role, permissions, last_active_at, created_by)
             VALUES ($1, $2, $3, $4, now(), $5)",
        )
        .bind(invitation.workspace.as_uuid())
        .bind(user)
        .bind(&invitation.role)
        .bind(&invitation.permissions)
        .bind(invitation.invited_by)
        .execute(&mut *conn)
        .await?;
        let payload = json!({"workspace": invitation.workspace, "user": user});
        self.emit(conn, events::MEMBER_ADDED, payload).await
    }
}

/// The invitation of a token that works.
async fn usable(conn: &mut PgConnection, token: &str) -> Result<Invitation, TenancyError> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tenancy.invitations WHERE token_hash = $1 AND {USABLE}"
    )))
    .bind(hash_token(token).as_slice())
    .fetch_optional(conn)
    .await?
    .ok_or(TenancyError::InvitationInvalid)
}
