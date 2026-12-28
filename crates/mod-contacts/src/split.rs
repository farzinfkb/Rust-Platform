//! An identity leaves its contact, for a new one or for another that is there.

use std::collections::BTreeMap;

use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use ports::contacts::{ChannelIdentity, SplitMove, SplitMoved};
use sqlx::PgConnection;

use crate::contact::{Contact, MAX_NAME_CHARS, hold, insert, write};
use crate::core::{Fields, MergeRule, SplitSnapshot, same_phone};
use crate::history::{EventKind, NewEvent};
use crate::merge::{both, to_json};
use crate::{Actor, ContactError, Contacts};

/// How a split goes.
#[derive(Debug, Clone, Default)]
pub struct SplitOptions {
    /// The contact that gets the identity. `None` makes a new one.
    pub into: Option<Uuid>,
    /// Conversations of which nobody knows the identity, and that are of this one.
    pub conversations: Vec<Uuid>,
    /// Whether the phone number goes along. `None`: if it is the number of the identity.
    pub move_phone: Option<bool>,
}

/// What a split did.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Split {
    /// The contact that has the identity now.
    pub contact: Contact,
    /// Whether it is new.
    pub created: bool,
    /// The one that had it.
    pub from: Contact,
    /// The entry of the history.
    pub event: Uuid,
    /// The conversations that went along.
    pub conversations: Vec<Uuid>,
    /// The comments that went along.
    pub comments: Vec<Uuid>,
    /// Rows of others that came over the identity and went along, by the
    /// [`name`](ports::contacts::FollowsContact::name) of what follows contacts.
    pub followed: BTreeMap<String, Vec<Uuid>>,
    /// Whether the phone number went along.
    pub phone_moved: bool,
}

/// The best name of somebody that a channel knows, and one that can be stored.
pub(crate) fn name_of(name: Option<&str>, username: Option<&str>, external_id: &str) -> String {
    let clean = |text: &str| {
        let text: String = text.chars().filter(|c| *c != '\0').collect();
        let text: String = text.trim().chars().take(MAX_NAME_CHARS).collect();
        text.trim_end().to_owned()
    };
    [name, username, Some(external_id)]
        .into_iter()
        .flatten()
        .map(clean)
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "?".to_owned())
}

/// The address of a picture, unless it is one that cannot be stored.
pub(crate) fn picture(url: Option<&str>) -> Option<String> {
    url.filter(|url| (1..=4096).contains(&url.len()) && !url.contains('\0'))
        .map(str::to_owned)
}

impl Contacts {
    /// Takes one identity out of a contact, with its conversations, its comments and the rows of
    /// [followers](Self::follower) that came over it: it turned out to be somebody else. Rows of which nobody knows the
    /// identity stay.
    ///
    /// Call it with no lock of a contact or a conversation held, as [`merge`](Self::merge).
    ///
    /// # Errors
    ///
    /// - [`ContactError::SameContact`], [`ContactError::ContactNotFound`], [`ContactError::IdentityNotFound`],
    ///   [`ContactError::Protected`]
    /// - [`ContactError::LastIdentity`]: merge the contact instead.
    /// - [`ContactError::PhoneConflict`]: the number should go along, and the other contact has another one.
    /// - [`ContactError::ConversationNotEligible`]
    /// - Errors of the channels and of the database.
    pub async fn split(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
        identity: Uuid,
        options: &SplitOptions,
        actor: Actor,
    ) -> Result<Split, ContactError> {
        if options.into == Some(contact) {
            return Err(ContactError::SameContact);
        }
        let channels = self.channels.as_ref();
        let channels = channels.ok_or(ContactError::IdentityNotFound)?;
        let peeked = channels.identity(conn, scope, identity).await?;
        let key = peeked
            .filter(|one| one.contact == contact)
            .ok_or(ContactError::IdentityNotFound)?
            .lock_key;
        channels.lock(conn, scope, &[key], contact).await?;
        let (source, target) = if let Some(into) = options.into {
            let held = hold(conn, scope, &[contact, into]).await?;
            let (source, target) = both(held, contact).ok_or(ContactError::ContactNotFound)?;
            target.unprotected()?;
            (source, Some(target))
        } else {
            let held = hold(conn, scope, &[contact]).await?.pop();
            (held.ok_or(ContactError::ContactNotFound)?, None)
        };
        source.unprotected()?;
        let all = channels.identities(conn, scope, contact).await?;
        let found = all.iter().find(|one| one.id == identity);
        let found = found.ok_or(ContactError::IdentityNotFound)?;
        if all.len() == 1 {
            return Err(ContactError::LastIdentity);
        }

        let mut left = source.fields();
        let moving = moving_phone(&left, found, options.move_phone);
        let phone_moved = moving.is_some();
        let created = target.is_none();
        let (to, mut fields) = if let Some(target) = target {
            let mut fields = target.fields();
            if let Some(phone) = moving {
                if fields
                    .phone
                    .as_ref()
                    .is_some_and(|own| !same_phone(own, &phone))
                {
                    return Err(ContactError::PhoneConflict);
                }
                fields.phone = fields.phone.or(Some(phone));
            }
            (target.id, fields)
        } else {
            let (id, fields) = (new_id(), self.fields_of(found, &left, moving));
            insert(conn, scope, id, &fields, None).await?;
            (id, fields)
        };
        let step = SplitMove {
            identity,
            from: contact,
            to,
            conversations: &options.conversations,
        };
        let moved = channels.split(conn, scope, &step).await?;
        let SplitMoved {
            conversations,
            comments,
        } = moved.ok_or(ContactError::ConversationNotEligible)?;
        // Those of the channels moved already.
        let followed = self
            .follow_identities(conn, scope, &[identity], contact, to)
            .await?;

        if phone_moved {
            left.phone = None;
        }
        let latest = channels.last_activity(conn, scope, contact).await?;
        left.last_activity_at = latest.or(left.last_activity_at);
        write(conn, scope, contact, &left).await?;
        let latest = channels.last_activity(conn, scope, to).await?;
        fields.last_activity_at = fields.last_activity_at.max(latest);
        write(conn, scope, to, &fields).await?;

        let snapshot = SplitSnapshot {
            v: 1,
            conversations,
            comments,
            phone_moved,
            followed,
        };
        let event = NewEvent {
            kind: if created {
                EventKind::IdentitySplit
            } else {
                EventKind::IdentityMoved
            },
            actor,
            contact: (to, &fields.display_name),
            other: Some((contact, &left.display_name)),
            identities: &[identity],
            suggestion: None,
            snapshot: Some(to_json(&snapshot)?),
            named: &[],
        };
        let event = event.record(conn, scope).await?;
        self.match_later(conn, scope, &[contact, to]).await?;
        Ok(Split {
            contact: self.get(conn, scope, to).await?,
            created,
            from: self.get(conn, scope, contact).await?,
            event,
            conversations: snapshot.conversations,
            comments: snapshot.comments,
            followed: snapshot.followed,
            phone_moved,
        })
    }

    /// A new contact for an identity of `source`. What the application wants to be strict about stays strict.
    fn fields_of(
        &self,
        identity: &ChannelIdentity,
        source: &Fields,
        phone: Option<String>,
    ) -> Fields {
        let strict = |key: &str| {
            let mut extra = self.extra.iter();
            extra.any(|field| field.key() == key && matches!(field.rule(), MergeRule::Stricter(_)))
        };
        let extra = source.extra.iter().filter(|(key, _)| strict(key));
        Fields {
            display_name: name_of(
                identity.name.as_deref(),
                identity.username.as_deref(),
                &identity.external_id,
            ),
            phone,
            avatar_url: picture(identity.avatar_url.as_deref()),
            extra: extra
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            ..Fields::default()
        }
    }
}

/// The number of the contact, if it goes along with the identity.
fn moving_phone(
    source: &Fields,
    identity: &ChannelIdentity,
    asked: Option<bool>,
) -> Option<String> {
    let phone = source.phone.as_ref()?;
    let its_own = || {
        let own = identity.phone.as_ref();
        own.is_some_and(|own| same_phone(own, phone))
    };
    asked.unwrap_or_else(its_own).then(|| phone.clone())
}
