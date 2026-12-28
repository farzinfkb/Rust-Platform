//! Between Telegram's own types and those of this crate.

use chrono::{DateTime, Utc};
use grammers_client::{InvocationError, session::updates::UpdatesLike, tl};

use crate::{
    core::{Channel, ChannelId, Entry, LostReason, Post},
    feed::{Pushed, SourceError},
};

fn time(seconds: i32) -> DateTime<Utc> {
    // Every i32 is a valid time.
    DateTime::from_timestamp(seconds.into(), 0).unwrap_or_default()
}

fn channel_of(peer: &tl::enums::Peer) -> Option<ChannelId> {
    match peer {
        tl::enums::Peer::Channel(c) => Some(ChannelId::new(c.channel_id)),
        _ => None,
    }
}

fn reply_to(header: &tl::enums::MessageReplyHeader) -> Option<i32> {
    match header {
        // With a peer it is a message of another chat.
        tl::enums::MessageReplyHeader::Header(h) if h.reply_to_peer_id.is_none() => {
            h.reply_to_msg_id
        }
        _ => None,
    }
}

/// The post in `message`; `None` for a message of another kind or outside of channels.
fn post(message: tl::enums::Message) -> Option<Post> {
    let tl::enums::Message::Message(m) = message else {
        return None;
    };
    let mut post = Post::new(channel_of(&m.peer_id)?, m.id, time(m.date), m.message);
    // Telegram sets a date for a reaction or a button too, and hides it then.
    post.edited_at = m.edit_date.filter(|_| !m.edit_hide).map(time);
    post.has_media = m.media.is_some() || m.rich_message.is_some();
    post.reply_to = m.reply_to.as_ref().and_then(reply_to);
    Some(post)
}

/// A page of the history.
pub(crate) fn entries(messages: tl::enums::messages::Messages) -> Vec<Entry> {
    use tl::enums::messages::Messages;
    let messages = match messages {
        Messages::Messages(m) => m.messages,
        Messages::Slice(m) => m.messages,
        Messages::ChannelMessages(m) => m.messages,
        Messages::NotModified(_) => Vec::new(),
    };
    messages
        .into_iter()
        .map(|message| Entry {
            id: message.id(),
            post: post(message),
        })
        .collect()
}

/// What a push means for the feed.
pub(crate) fn pushed(updates: UpdatesLike) -> Vec<Pushed> {
    use tl::enums::Updates;
    match updates {
        UpdatesLike::Updates(Updates::Updates(u)) => {
            u.updates.into_iter().filter_map(update).collect()
        }
        UpdatesLike::Updates(Updates::Combined(u)) => {
            u.updates.into_iter().filter_map(update).collect()
        }
        UpdatesLike::Updates(Updates::UpdateShort(u)) => update(u.update).into_iter().collect(),
        UpdatesLike::Updates(Updates::TooLong)
        | UpdatesLike::ConnectionClosed
        | UpdatesLike::MalformedUpdates => vec![Pushed::Look(None)],
        // Private messages, small groups and results of calls that this crate does not make.
        _ => Vec::new(),
    }
}

fn update(update: tl::enums::Update) -> Option<Pushed> {
    use tl::enums::Update;
    let message = match update {
        Update::NewChannelMessage(u) => u.message,
        Update::EditChannelMessage(u) => u.message,
        Update::ChannelTooLong(u) => return Some(Pushed::Look(Some(ChannelId::new(u.channel_id)))),
        // The account joined or left.
        Update::Channel(u) => return Some(Pushed::Look(Some(ChannelId::new(u.channel_id)))),
        _ => return None,
    };
    post(message).map(|post| Pushed::Post(Box::new(post)))
}

/// The channel in `chat`; `None` for a group, a chat or what the account cannot read.
pub(crate) fn channel(chat: tl::enums::Chat) -> Option<Channel> {
    let tl::enums::Chat::Channel(c) = chat else {
        return None;
    };
    if !c.broadcast || c.min {
        return None;
    }
    let mut channel = Channel::new(ChannelId::new(c.id), c.access_hash?);
    channel.username = c.username.or_else(|| {
        c.usernames
            .into_iter()
            .flatten()
            .map(|tl::enums::Username::Username(u)| u)
            .find(|u| u.active)
            .map(|u| u.username)
    });
    channel.title = c.title;
    Some(channel)
}

/// Errors of Telegram that mean the account has to sign in again.
pub(crate) fn signed_out(error: &InvocationError) -> bool {
    matches!(error, InvocationError::Rpc(e) if e.code == 401 || e.is("AUTH_KEY_DUPLICATED"))
}

/// The wait that Telegram asks for.
pub(crate) fn rate_limit(error: &InvocationError) -> Option<std::time::Duration> {
    match error {
        InvocationError::Rpc(e) if e.code == 420 => {
            // Without a time it is another refusal, such as that of a frozen account.
            Some(std::time::Duration::from_secs(e.value?.into()))
        }
        _ => None,
    }
}

/// Errors that belong to one channel.
pub(crate) fn unavailable(error: &InvocationError) -> bool {
    ["CHANNEL_PRIVATE", "CHANNEL_INVALID", "PEER_ID_INVALID"]
        .iter()
        .any(|name| error.is(name))
}

/// What the feed does about `error`, which came for the history of one channel.
pub(crate) fn history_error(error: &InvocationError) -> SourceError {
    match source_error(error) {
        // An answer that is no answer, but others may get one.
        SourceError::Retry(LostReason::Refused, _) => SourceError::Trouble,
        SourceError::Retry(..) if matches!(error, InvocationError::Deserialize(_)) => {
            SourceError::Trouble
        }
        other => other,
    }
}

/// What the feed does about `error`, which can come for any call.
pub(crate) fn source_error(error: &InvocationError) -> SourceError {
    if signed_out(error) {
        SourceError::SignedOut
    } else if let Some(wait) = rate_limit(error) {
        SourceError::Retry(LostReason::RateLimited, Some(wait))
    } else if unavailable(error) {
        SourceError::Unavailable
    } else if matches!(error, InvocationError::Rpc(_)) {
        SourceError::Retry(LostReason::Refused, None)
    } else {
        SourceError::Retry(LostReason::Connection, None)
    }
}

#[cfg(test)]
mod tests;
