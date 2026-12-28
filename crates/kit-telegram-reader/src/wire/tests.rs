use grammers_client::sender::RpcError;

use super::*;
use crate::ReaderError;
use std::time::Duration;

/// A message as Telegram writes it, read back by the library.
fn message(id: i32, peer: tl::enums::Peer) -> tl::types::Message {
    use tl::{Deserializable, Serializable};
    // Flags of a message that has nothing optional: the constructor, two words of flags, then the id, the
    // peer, the date and the text.
    let bytes = [
        0x7600_b9d3_u32.to_bytes(),
        0_u32.to_bytes(),
        0_u32.to_bytes(),
        id.to_bytes(),
        peer.to_bytes(),
        1_700_000_000_i32.to_bytes(),
        "text".to_owned().to_bytes(),
    ]
    .concat();
    match tl::enums::Message::from_bytes(&bytes).unwrap() {
        tl::enums::Message::Message(m) => m,
        other => panic!("{other:?}"),
    }
}

fn channel_peer(channel_id: i64) -> tl::enums::Peer {
    tl::types::PeerChannel { channel_id }.into()
}

fn rpc(code: i32, name: &str, value: Option<u32>) -> InvocationError {
    InvocationError::Rpc(RpcError {
        code,
        name: name.to_owned(),
        value,
        caused_by: None,
    })
}

#[test]
fn a_message_becomes_a_post() {
    let mut m = message(9, channel_peer(5));
    let plain = post(m.clone().into()).unwrap();
    assert_eq!(
        plain,
        Post::new(ChannelId::new(5), 9, time(1_700_000_000), "text")
    );
    m.edit_date = Some(1_700_000_100);
    m.media = Some(tl::enums::MessageMedia::Unsupported);
    let edited = post(m.clone().into()).unwrap();
    assert_eq!(edited.edited_at, Some(time(1_700_000_100)));
    assert!(edited.has_media);
    // A reaction is no edit.
    m.edit_hide = true;
    assert_eq!(post(m.into()).unwrap().edited_at, None);
}

#[test]
fn messages_outside_of_channels_are_none_of_ours() {
    let private = tl::types::PeerUser { user_id: 5 }.into();
    assert!(post(message(9, private).into()).is_none());
}

#[test]
fn a_history_keeps_the_numbers_of_what_is_not_a_post() {
    let page = tl::types::messages::Messages {
        messages: vec![
            message(9, channel_peer(5)).into(),
            tl::types::MessageEmpty {
                id: 8,
                peer_id: None,
            }
            .into(),
        ],
        topics: Vec::new(),
        chats: Vec::new(),
        users: Vec::new(),
    };
    let entries = entries(page.into());
    let short: Vec<_> = entries.iter().map(|e| (e.id, e.post.is_some())).collect();
    assert_eq!(short, [(9, true), (8, false)]);
}

#[test]
fn pushes_are_posts_or_reasons_to_look() {
    let update = |update: tl::enums::Update| {
        pushed(UpdatesLike::Updates(
            tl::types::UpdateShort { update, date: 0 }.into(),
        ))
    };
    let new = tl::types::UpdateNewChannelMessage {
        message: message(9, channel_peer(5)).into(),
        pts: 0,
        pts_count: 0,
    };
    assert!(matches!(update(new.into()).as_slice(), [Pushed::Post(p)] if p.message_id == 9));
    let edit = tl::types::UpdateEditChannelMessage {
        message: message(9, channel_peer(5)).into(),
        pts: 0,
        pts_count: 0,
    };
    assert!(matches!(update(edit.into()).as_slice(), [Pushed::Post(_)]));
    let behind = tl::types::UpdateChannelTooLong {
        channel_id: 5,
        pts: None,
    };
    let channel = Some(ChannelId::new(5));
    assert!(matches!(update(behind.into()).as_slice(), [Pushed::Look(c)] if *c == channel));
    for all in [
        UpdatesLike::Updates(tl::enums::Updates::TooLong),
        UpdatesLike::ConnectionClosed,
        UpdatesLike::MalformedUpdates,
    ] {
        assert!(matches!(pushed(all).as_slice(), [Pushed::Look(None)]));
    }
}

#[test]
fn errors_say_what_to_do() {
    let retry = |reason, wait| SourceError::Retry(reason, wait);
    let flood = Some(Duration::from_secs(33));
    for (error, expected) in [
        (
            rpc(401, "AUTH_KEY_UNREGISTERED", None),
            SourceError::SignedOut,
        ),
        (rpc(401, "SESSION_REVOKED", None), SourceError::SignedOut),
        (
            rpc(406, "AUTH_KEY_DUPLICATED", None),
            SourceError::SignedOut,
        ),
        (
            rpc(420, "FLOOD_WAIT", Some(33)),
            retry(LostReason::RateLimited, flood),
        ),
        (rpc(400, "CHANNEL_PRIVATE", None), SourceError::Unavailable),
        (rpc(500, "INTERNAL", None), retry(LostReason::Refused, None)),
        (
            rpc(420, "FROZEN_METHOD_INVALID", None),
            retry(LostReason::Refused, None),
        ),
        (
            InvocationError::Dropped("closed"),
            retry(LostReason::Connection, None),
        ),
    ] {
        assert_eq!(source_error(&error), expected, "{error}");
    }
}

#[test]
fn an_error_for_one_channel_is_not_one_for_all() {
    let of = |error| history_error(&error);
    assert_eq!(of(rpc(500, "INTERNAL", None)), SourceError::Trouble);
    assert_eq!(
        of(rpc(400, "CHANNEL_PRIVATE", None)),
        SourceError::Unavailable
    );
    assert_eq!(
        of(rpc(401, "SESSION_REVOKED", None)),
        SourceError::SignedOut
    );
    let flood = SourceError::Retry(LostReason::RateLimited, Some(Duration::from_secs(5)));
    assert_eq!(of(rpc(420, "FLOOD_WAIT", Some(5))), flood);
    let gone = SourceError::Retry(LostReason::Connection, None);
    assert_eq!(of(InvocationError::Dropped("closed")), gone);
}

#[test]
fn a_sign_in_error_says_what_to_correct() {
    let of = |code, name| ReaderError::from(rpc(code, name, None));
    assert_eq!(of(400, "PHONE_NUMBER_INVALID"), ReaderError::InvalidPhone);
    assert_eq!(of(400, "PHONE_NUMBER_UNOCCUPIED"), ReaderError::NoAccount);
    let banned = "PHONE_NUMBER_BANNED";
    assert_eq!(of(400, banned), ReaderError::Refused(banned.to_owned()));
    assert_eq!(of(400, "PHONE_CODE_EXPIRED"), ReaderError::ExpiredCode);
    assert_eq!(of(400, "PHONE_CODE_INVALID"), ReaderError::WrongCode);
    assert_eq!(of(400, "PASSWORD_HASH_INVALID"), ReaderError::WrongPassword);
    assert_eq!(of(401, "AUTH_KEY_UNREGISTERED"), ReaderError::SignedOut);
}
