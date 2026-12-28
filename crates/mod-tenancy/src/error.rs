use std::fmt;

use kit_db::{Redacted, sqlx};
use ports::PortError;

/// Why something about a workspace was refused, or failed. After an error the caller rolls its
/// transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum TenancyError {
    /// The person belongs to no workspace.
    #[error("no workspace")]
    NoWorkspace,
    /// There is no such workspace.
    #[error("no such workspace")]
    WorkspaceNotFound,
    /// The operator closed the workspace.
    #[error("the workspace is suspended")]
    WorkspaceSuspended,
    /// The client shows another workspace than the one the session is in.
    #[error("the session is in another workspace")]
    ScopeChanged,
    /// The one who asks may not do this (any more).
    #[error("not allowed")]
    Forbidden,
    /// They would give something they do not hold, or that nobody can give.
    #[error("nobody gives what they do not hold")]
    CannotGrant,
    /// The member holds something that the one who asks does not.
    #[error("the member holds more than the one who asks")]
    CannotManageMember,
    /// People do not change their own access.
    #[error("nobody changes their own access")]
    CannotChangeSelf,
    /// The owner is changed by a hand-over to somebody else only.
    #[error("the owner cannot be changed here")]
    CannotChangeOwner,
    /// The owner hands the workspace over before they leave.
    #[error("the owner must hand the workspace over first")]
    OwnerMustTransfer,
    /// Nobody by that id is a member here.
    #[error("no such member")]
    MemberNotFound,
    /// Only a member with the role `custom` has a list of permissions.
    #[error("only a custom member has a list")]
    OnlyCustomHasList,
    /// Only somebody who owns an active workspace makes another one.
    #[error("only an owner makes another workspace")]
    OwnerRequired,
    /// The person, or the server, has as many workspaces as allowed.
    #[error("no more workspaces")]
    WorkspaceLimit,
    /// The name is empty, too long or has control characters.
    #[error("invalid name")]
    InvalidName,
    /// The address is not in the form that [`crate::core::is_normal_email`] asks for.
    #[error("invalid address")]
    InvalidEmail,
    /// The address belongs to somebody who is a member already.
    #[error("already a member")]
    AlreadyMember,
    /// The address has an open invitation.
    #[error("the address has an open invitation")]
    InvitationOpen,
    /// The workspace has as many open invitations as allowed.
    #[error("no more invitations")]
    InvitationLimit,
    /// The workspace has no such open invitation.
    #[error("no such invitation")]
    InvitationNotFound,
    /// The link does not work: unknown, expired, revoked and used ones all answer this.
    #[error("the invitation does not work")]
    InvitationInvalid,
    /// The invitation is for another address than that of the account.
    #[error("the invitation is for another address")]
    InvitationEmailMismatch,
    /// The account has no confirmed address.
    #[error("the account has no confirmed address")]
    IdentityUnconfirmed,
    /// The account does not exist or is not active.
    #[error("the account is not active")]
    AccountInactive,
    /// An invitation to own the workspace goes by e-mail only.
    #[error("an owner is invited by e-mail")]
    EmailRequired,
    /// Another module, or a hook of the application, failed.
    #[error("{0}")]
    Port(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for TenancyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TenancyError({}: {self})", self.code().1)
    }
}

impl From<PortError> for TenancyError {
    fn from(error: PortError) -> Self {
        Self::Port(error)
    }
}

impl From<sqlx::Error> for TenancyError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl TenancyError {
    /// A stable name for clients and the HTTP status that goes with it. An application with names of its
    /// own matches on the error instead.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::NoWorkspace => (403, "no_workspace"),
            Self::WorkspaceNotFound => (404, "workspace_not_found"),
            Self::WorkspaceSuspended => (403, "workspace_suspended"),
            Self::ScopeChanged => (409, "workspace_changed"),
            Self::Forbidden => (403, "forbidden"),
            Self::CannotGrant => (403, "cannot_grant"),
            Self::CannotManageMember => (403, "cannot_manage_member"),
            Self::CannotChangeSelf => (403, "cannot_change_self"),
            Self::CannotChangeOwner => (409, "cannot_change_owner"),
            Self::OwnerMustTransfer => (409, "owner_must_transfer"),
            Self::MemberNotFound => (404, "member_not_found"),
            Self::OnlyCustomHasList => (422, "only_custom_has_list"),
            Self::OwnerRequired => (403, "owner_required"),
            Self::WorkspaceLimit => (409, "workspace_limit"),
            Self::InvalidName => (422, "invalid_name"),
            Self::InvalidEmail => (422, "invalid_email"),
            Self::AlreadyMember => (409, "already_member"),
            Self::InvitationOpen => (409, "invitation_open"),
            Self::InvitationLimit => (409, "invitation_limit"),
            Self::InvitationNotFound => (404, "invitation_not_found"),
            Self::InvitationInvalid => (404, "invitation_invalid"),
            Self::InvitationEmailMismatch => (403, "invitation_email_mismatch"),
            Self::IdentityUnconfirmed => (403, "identity_unconfirmed"),
            Self::AccountInactive => (403, "account_inactive"),
            Self::EmailRequired => (409, "email_required"),
            Self::Port(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
