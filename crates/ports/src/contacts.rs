//! The people behind messages and comments.
//!
//! - [`ContactsPort`]: what a module that receives messages asks of the one that keeps contacts.
//! - [`ContactChannels`]: what the one that keeps contacts asks of a module that receives messages.
//! - [`FollowsContact`]: rows of any module that belong to a contact, so they move when two contacts become one.

mod channels;
mod follow;

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::tenancy::ScopeId;
use crate::{PgConnection, PortError, Uuid};

pub use channels::{ChannelIdentity, ContactChannels, ContactMessage, SplitMove, SplitMoved};
pub use follow::{FollowTable, FollowsContact, RESTORE_CHUNK};

/// What a channel says about somebody who wrote for the first time.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContactHint {
    /// The account they wrote to.
    pub account: Uuid,
    /// The channel of the account.
    pub channel: String,
    /// Their id there.
    pub external_id: String,
    /// The name they show.
    pub name: Option<String>,
    /// Their user name.
    pub username: Option<String>,
    /// Their picture.
    pub avatar_url: Option<String>,
    /// Their phone number, where the channel vouches for it.
    pub phone: Option<String>,
}

impl ContactHint {
    /// Somebody of whom only the id is known.
    #[must_use]
    pub fn new(account: Uuid, channel: impl Into<String>, external_id: impl Into<String>) -> Self {
        Self {
            account,
            channel: channel.into(),
            external_id: external_id.into(),
            name: None,
            username: None,
            avatar_url: None,
            phone: None,
        }
    }
}

/// The channel only: the rest is somebody's personal data.
impl fmt::Debug for ContactHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactHint")
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// The contact for somebody new.
#[derive(Clone, PartialEq, Eq)]
pub enum ContactResolution {
    /// A new one.
    Created(Uuid),
    /// One that was there.
    Existing {
        /// It.
        contact: Uuid,
        /// The digits of the phone number that led to it, if that did.
        matched_digits: Option<String>,
    },
}

impl ContactResolution {
    /// The contact, new or not.
    #[must_use]
    pub fn contact(&self) -> Uuid {
        match self {
            Self::Created(contact) | Self::Existing { contact, .. } => *contact,
        }
    }
}

/// Without the digits.
impl fmt::Debug for ContactResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Created(contact) => write!(f, "Created({contact})"),
            Self::Existing { contact, .. } => write!(f, "Existing({contact})"),
        }
    }
}

/// Finds and makes contacts for people who write. All calls run in the transaction that stores what they wrote.
#[async_trait]
pub trait ContactsPort: Send + Sync {
    /// The contact for somebody whom this account does not know yet: one that is there already, or a new one. The caller
    /// holds the lock of this person at this account, so there is no second call for them meanwhile. Two calls for one
    /// phone number at two accounts are possible.
    ///
    /// The identity is stored after this, in the same transaction. So lock the row of a contact that is there: nobody
    /// may delete it, or merge it into another one, before that is done. One that is gone when the lock comes is
    /// looked for again.
    async fn resolve_for_identity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        hint: &ContactHint,
    ) -> Result<ContactResolution, PortError>;

    /// The contact did something at `at`, which is not always later than what is known.
    async fn touch_activity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        at: DateTime<Utc>,
    ) -> Result<(), PortError>;

    /// `identity` joined a contact because of its phone number, for the history: somebody may want to check it.
    async fn record_auto_link(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        identity: Uuid,
        matched_digits: &str,
    ) -> Result<(), PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_personal_is_printed() {
        let secret = || "SECRET".to_owned();
        let hint = ContactHint {
            account: Uuid::nil(),
            channel: "sms".to_owned(),
            external_id: secret(),
            name: Some(secret()),
            username: Some(secret()),
            avatar_url: Some(secret()),
            phone: Some(secret()),
        };
        let found = ContactResolution::Existing {
            contact: Uuid::nil(),
            matched_digits: Some(secret()),
        };
        assert!(!format!("{hint:?} {found:?}").contains("SECRET"));
        assert_eq!(found.contact(), Uuid::nil());
    }
}
