use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::FollowsContact;
use crate::tenancy::ScopeId;
use crate::{PgConnection, PortError, Uuid};

/// A person as one account of a channel sees them.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChannelIdentity {
    /// Its id here.
    pub id: Uuid,
    /// The contact it belongs to.
    pub contact: Uuid,
    /// The account.
    pub account: Uuid,
    /// The channel of the account.
    pub channel: String,
    /// The id of the person there.
    pub external_id: String,
    /// The name they show.
    pub name: Option<String>,
    /// Their user name.
    pub username: Option<String>,
    /// Their picture.
    pub avatar_url: Option<String>,
    /// Their phone number, where `external_id` is one.
    pub phone: Option<String>,
    /// The name of the lock under which something of this person is stored. It never changes.
    pub lock_key: String,
}

impl ChannelIdentity {
    /// One of which only the ids are known.
    #[must_use]
    pub fn new(
        id: Uuid,
        contact: Uuid,
        account: Uuid,
        channel: impl Into<String>,
        external_id: impl Into<String>,
        lock_key: impl Into<String>,
    ) -> Self {
        Self {
            id,
            contact,
            account,
            channel: channel.into(),
            external_id: external_id.into(),
            name: None,
            username: None,
            avatar_url: None,
            phone: None,
            lock_key: lock_key.into(),
        }
    }
}

/// The ids and the channel: the rest is personal data.
impl fmt::Debug for ChannelIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelIdentity")
            .field("id", &self.id)
            .field("contact", &self.contact)
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// A message that a contact wrote, for what it says about who they are.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContactMessage {
    /// Its id.
    pub id: Uuid,
    /// The conversation it is in.
    pub conversation: Uuid,
    /// The contact that the conversation belongs to now.
    pub contact: Uuid,
    /// Its text.
    pub text: Option<String>,
    /// Phone numbers in it for which the channel vouches that they are the writer's own.
    pub own_phones: Vec<String>,
    /// Since when this person is known at the account.
    pub identity_since: Option<DateTime<Utc>>,
}

impl ContactMessage {
    /// One without words.
    #[must_use]
    pub const fn new(id: Uuid, conversation: Uuid, contact: Uuid) -> Self {
        Self {
            id,
            conversation,
            contact,
            text: None,
            own_phones: Vec::new(),
            identity_since: None,
        }
    }
}

/// Without the words.
impl fmt::Debug for ContactMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactMessage")
            .field("id", &self.id)
            .field("contact", &self.contact)
            .finish_non_exhaustive()
    }
}

/// An identity that goes from one contact to another.
#[derive(Debug, Clone, Copy)]
pub struct SplitMove<'a> {
    /// The identity.
    pub identity: Uuid,
    /// Its contact.
    pub from: Uuid,
    /// The one it goes to.
    pub to: Uuid,
    /// Conversations of which nobody knows the identity, and that somebody says are of this one.
    pub conversations: &'a [Uuid],
}

/// The rows that went along with an identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitMoved {
    /// Conversations.
    pub conversations: Vec<Uuid>,
    /// Comments.
    pub comments: Vec<Uuid>,
}

/// The channels over which contacts can be reached. All calls run in the transaction of the caller, and none finds
/// anything of another workspace.
#[async_trait]
pub trait ContactChannels: Send + Sync {
    /// What moves when two contacts become one. The identities come first, so that all else is where they are.
    fn followers(&self) -> Vec<Arc<dyn FollowsContact>>;

    /// The identities of a contact, in the order of their ids.
    async fn identities(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Vec<ChannelIdentity>, PortError>;

    /// One identity.
    async fn identity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        identity: Uuid,
    ) -> Result<Option<ChannelIdentity>, PortError>;

    /// Keeps out whatever would store something new of these people, or write to them, until the end of the
    /// transaction: takes the locks named by `keys`, in one order for every caller, and then locks the conversations of
    /// `contact`. The caller holds no lock of a contact yet.
    async fn lock(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        keys: &[String],
        contact: Uuid,
    ) -> Result<(), PortError>;

    /// Contacts other than `except` that have an identity whose id is this phone number, at most `limit`. `digits` has no
    /// sign and no `00` in front.
    async fn with_number(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        digits: &str,
        except: Uuid,
        limit: i64,
    ) -> Result<Vec<Uuid>, PortError>;

    /// Moves an identity with its conversations and comments, those named in the move, and our answers in its comment
    /// threads. `None`, and nothing moves, when a conversation named there is not of the contact and the account, or is
    /// known to be of another identity.
    async fn split(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        split: &SplitMove<'_>,
    ) -> Result<Option<SplitMoved>, PortError>;

    /// When the last message in a conversation of the contact, or their last comment, was written.
    async fn last_activity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Option<DateTime<Utc>>, PortError>;

    /// A message, if a contact wrote it and it was not taken back.
    async fn message(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<Option<ContactMessage>, PortError>;

    /// Deletes everything of a contact, after it took the locks of the senders. The caller holds no lock of a contact yet.
    async fn forget(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<(), PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_personal_is_printed() {
        let secret = || Some("SECRET".to_owned());
        let nil = Uuid::nil();
        let mut identity = ChannelIdentity::new(nil, nil, nil, "sms", "SECRET", "SECRET");
        identity.name = secret();
        identity.phone = secret();
        let mut message = ContactMessage::new(nil, nil, nil);
        message.text = secret();
        message.own_phones = secret().into_iter().collect();
        let printed = format!("{identity:?} {message:?}");
        assert!(
            printed.contains("sms") && !printed.contains("SECRET"),
            "{printed}"
        );
    }
}
