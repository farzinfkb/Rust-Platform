//! Rooms, messages and how they travel, as plain functions.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The first event of every stream.
pub const READY: &str = "ready";
/// Sent when events were lost.
pub const RESYNC: &str = "resync";
/// Sent before a stream ends because its member works in another scope now.
pub const SCOPE_SWITCHED: &str = "scope.switched";

/// The longest message, in bytes of its JSON with its rooms. Large contents belong behind a route: send the id.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// The longest name of an event.
const MAX_EVENT: usize = 64;
/// Postgres takes less than 8000 bytes in one notification.
const MAX_PART: usize = 7_900;

/// A group of streams that hear the same messages.
///
/// Rooms are made from ids and names of the code, never from what a client sent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Room(String);

impl Room {
    /// All streams of one user. Every stream is in it.
    pub fn user(user: Uuid) -> Self {
        Room(format!("user:{user}"))
    }

    /// All streams of one session. Every stream is in it.
    pub fn session(session: Uuid) -> Self {
        Room(format!("session:{session}"))
    }

    /// A room of one scope (workspace), such as its `inbox`.
    pub fn in_scope(scope: Uuid, name: &'static str) -> Self {
        Room(format!("scope:{scope}:{name}"))
    }

    /// A room that belongs to no scope, such as one for all staff.
    pub fn shared(name: &'static str) -> Self {
        Room(format!("shared:{name}"))
    }
}

/// Who holds a stream open, and which rooms they may hear.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Member {
    /// The signed-in user.
    pub user: Uuid,
    /// Their session.
    pub session: Uuid,
    /// The scope they work in, if any. A change of it is told to the client.
    pub scope: Option<Uuid>,
    /// Their rooms, beside the ones of the user and the session.
    pub rooms: BTreeSet<Room>,
}

impl Member {
    /// A member with the rooms of the user and the session only.
    pub fn new(user: Uuid, session: Uuid) -> Self {
        Member {
            user,
            session,
            scope: None,
            rooms: BTreeSet::new(),
        }
    }

    /// Lets the member work in `scope` and hear its rooms `names`: those their permissions open, none while the scope is
    /// suspended.
    #[must_use]
    pub fn in_scope(mut self, scope: Uuid, names: impl IntoIterator<Item = &'static str>) -> Self {
        self.scope = Some(scope);
        self.rooms
            .extend(names.into_iter().map(|name| Room::in_scope(scope, name)));
        self
    }

    /// Lets the member hear `room` too.
    #[must_use]
    pub fn room(mut self, room: Room) -> Self {
        self.rooms.insert(room);
        self
    }
}

/// Why a [`Message`] cannot be made.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MessageError {
    /// The name is empty, too long, has characters other than `a-z`, `0-9`, `_`, `-` and `.`, or is one that the streams use
    /// themselves.
    #[error("not a name for an event")]
    Event,
    /// Longer than [`MAX_MESSAGE`].
    #[error("the message is too long")]
    TooLong,
    /// The data has no JSON form.
    #[error("the data has no JSON form")]
    Data(#[source] serde_json::Error),
}

/// What travels: an event for rooms, or the order to end streams.
#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    /// The head as JSON, and on a second line the data.
    text: String,
}

/// Shows no data: it may be personal.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let head = self.text.lines().next().unwrap_or_default();
        f.debug_struct("Message").field("head", &head).finish()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Head {
    Event { name: String, rooms: Vec<Room> },
    Close(Room),
}

impl Message {
    /// An event for all streams in `rooms`; a stream in several of them gets it once.
    ///
    /// The data is seen by everybody in these rooms and passes through the database's notifications: ids rather than
    /// contents, and never a secret.
    ///
    /// # Errors
    ///
    /// [`MessageError`]
    pub fn new(
        rooms: impl IntoIterator<Item = Room>,
        event: &str,
        data: &impl Serialize,
    ) -> Result<Self, MessageError> {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.".contains(c);
        let own = [READY, RESYNC, SCOPE_SWITCHED].contains(&event);
        if own || event.is_empty() || event.len() > MAX_EVENT || !event.chars().all(plain) {
            return Err(MessageError::Event);
        }
        let head = Head::Event {
            name: event.to_owned(),
            rooms: rooms.into_iter().collect(),
        };
        let data = serde_json::to_string(data).map_err(MessageError::Data)?;
        let mut message = Self::with_head(&head);
        message.text.push('\n');
        message.text.push_str(&one_line(data));
        if message.text.len() > MAX_MESSAGE {
            return Err(MessageError::TooLong);
        }
        Ok(message)
    }

    /// Ends all streams of a user: when the account is suspended or their rights change. A client whose session is still
    /// good connects again by itself, with the rooms it may hear now.
    pub fn close_user(user: Uuid) -> Self {
        Self::with_head(&Head::Close(Room::user(user)))
    }

    /// Ends all streams of a session: when somebody signs out.
    pub fn close_session(session: Uuid) -> Self {
        Self::with_head(&Head::Close(Room::session(session)))
    }

    fn with_head(head: &Head) -> Self {
        // Strings and ids always have a JSON form; an empty head would reach nobody.
        let text = serde_json::to_string(head).unwrap_or_default();
        Message { text }
    }

    /// The notifications that carry the message. `id` tells its parts from those of others.
    pub fn parts(&self, id: Uuid) -> Vec<String> {
        let mut chunks = Vec::new();
        let mut rest = self.text.as_str();
        while rest.len() > MAX_PART {
            let (chunk, after) = rest.split_at(rest.floor_char_boundary(MAX_PART));
            chunks.push(chunk);
            rest = after;
        }
        chunks.push(rest);
        let last = chunks.len() - 1;
        let part = |(n, chunk)| format!("{}:{n}:{last}:{chunk}", id.simple());
        chunks.into_iter().enumerate().map(part).collect()
    }
}

/// JSON without line breaks. Those of a text are escaped, so the ones that are left stand between its parts. They come from
/// raw JSON that a type passes on as it is, and would end the event or start another.
fn one_line(json: String) -> String {
    if json.contains(['\n', '\r']) {
        json.replace(['\n', '\r'], " ")
    } else {
        json
    }
}

/// A message that arrived.
#[derive(PartialEq, Eq)]
#[non_exhaustive]
pub enum Arrived {
    /// For all streams in `rooms`: the text to write to each.
    Event {
        /// Who hears it.
        rooms: Vec<Room>,
        /// See [`frame`].
        frame: String,
    },
    /// All streams in this room end.
    Close(Room),
}

/// Shows no data: it may be personal.
impl fmt::Debug for Arrived {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Event { rooms, frame } => {
                let event = frame.lines().next().unwrap_or_default();
                let mut shown = f.debug_struct("Event");
                shown.field("rooms", rooms).field("event", &event);
                shown.finish_non_exhaustive()
            }
            Self::Close(room) => f.debug_tuple("Close").field(room).finish(),
        }
    }
}

/// Puts the parts of messages together again. Postgres delivers what one transaction announced in order and with nothing
/// of others between, so one message is open at a time.
#[derive(Default)]
pub struct Assembler {
    id: String,
    next: usize,
    text: String,
}

impl Assembler {
    /// Takes one notification; `None` while parts are missing, and for one that is no part of a message.
    pub fn push(&mut self, part: &str) -> Option<Arrived> {
        let mut fields = part.splitn(4, ':');
        let id = fields.next()?;
        let n: usize = fields.next()?.parse().ok()?;
        let last: usize = fields.next()?.parse().ok()?;
        let chunk = fields.next()?;
        // No id would match the mark of "nothing open".
        if id.is_empty() {
            return None;
        }
        if n == 0 {
            id.clone_into(&mut self.id);
            self.text.clear();
        } else if id != self.id || n != self.next || self.text.len() > MAX_MESSAGE {
            // The start was missed, or this is none of ours.
            self.id.clear();
            return None;
        }
        self.next = n + 1;
        self.text.push_str(chunk);
        if n < last {
            return None;
        }
        self.id.clear();
        parse(&std::mem::take(&mut self.text))
    }
}

fn parse(text: &str) -> Option<Arrived> {
    let (head, data) = text.split_once('\n').unwrap_or((text, "null"));
    Some(match serde_json::from_str(head).ok()? {
        Head::Close(room) => Arrived::Close(room),
        Head::Event { name, rooms } => Arrived::Event {
            rooms,
            frame: frame(&name, data),
        },
    })
}

/// One server-sent event. `data` is JSON on one line, as `serde_json` writes it.
pub fn frame(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ID: Uuid = Uuid::from_u128(7);

    fn arrive(message: &Message) -> Option<Arrived> {
        let mut assembler = Assembler::default();
        let parts = message.parts(ID);
        let (last, before) = parts.split_last().unwrap();
        for part in before {
            assert_eq!(assembler.push(part), None);
        }
        assembler.push(last)
    }

    #[test]
    fn a_message_arrives_as_it_was_sent() {
        let rooms = [Room::user(ID), Room::in_scope(ID, "inbox")];
        let data = json!({"text": "two\nlines: and \u{2028} سلام"});
        let message = Message::new(rooms.clone(), "message.new", &data).unwrap();
        assert_eq!(message.parts(ID).len(), 1);
        let Some(Arrived::Event { rooms: to, frame }) = arrive(&message) else {
            panic!("no event");
        };
        assert_eq!(to, rooms);
        let (head, body) = frame.split_once('\n').unwrap();
        assert_eq!(head, "event: message.new");
        let body = body.strip_prefix("data: ").unwrap();
        let body = body.strip_suffix("\n\n").unwrap();
        assert!(!body.contains(['\n', '\r']));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            data
        );

        for (message, room) in [
            (Message::close_user(ID), Room::user(ID)),
            (Message::close_session(ID), Room::session(ID)),
        ] {
            assert_eq!(arrive(&message), Some(Arrived::Close(room)));
        }
    }

    #[test]
    fn a_long_message_travels_in_parts() {
        // Two bytes per letter, so that a part would end within one.
        let long = "س".repeat(30_000);
        let message = Message::new([Room::user(ID)], "long", &long).unwrap();
        let parts = message.parts(ID);
        assert!(parts.len() > 7);
        assert!(parts.iter().all(|part| part.len() < 8_000));
        let Some(Arrived::Event { frame, .. }) = arrive(&message) else {
            panic!("no event");
        };
        assert_eq!(frame, super::frame("long", &format!("\"{long}\"")));

        let longer = "x".repeat(MAX_MESSAGE);
        let refused = Message::new([], "long", &longer).unwrap_err();
        assert!(matches!(refused, MessageError::TooLong));
    }

    #[test]
    fn a_part_that_is_missing_costs_its_message_only() {
        let long = Message::new([Room::user(ID)], "long", &"x".repeat(20_000)).unwrap();
        let parts = long.parts(ID);
        let mut assembler = Assembler::default();
        assert_eq!(assembler.push(&parts[0]), None);
        assert_eq!(assembler.push(&parts[2]), None);
        assert_eq!(assembler.push(&parts[1]), None);
        for junk in [
            "", "x", "a:b:c:d", "a:1:1:x", ":1:1:x", "a:0:0:x", "a:0:0:{}",
        ] {
            assert_eq!(assembler.push(junk), None, "{junk}");
        }
        assert_eq!(assembler.push(&parts[0]), None);
        assert_eq!(assembler.push(&parts[1]), None);
        assert!(assembler.push(&parts[2]).is_some());
    }

    #[test]
    fn names_of_events_are_plain() {
        for name in [
            "",
            "a b",
            "a\nb",
            "Übung",
            "UPPER",
            READY,
            RESYNC,
            SCOPE_SWITCHED,
        ] {
            let made = Message::new([], name, &());
            assert!(matches!(made, Err(MessageError::Event)), "{name}");
        }
        assert!(Message::new([], &"x".repeat(MAX_EVENT), &()).is_ok());
        assert!(Message::new([], &"x".repeat(MAX_EVENT + 1), &()).is_err());
        assert!(Message::new([], "message.new-2_b", &()).is_ok());
    }

    #[test]
    fn what_is_said_stays_out_of_logs() {
        let message = Message::new([Room::user(ID)], "note", &"private").unwrap();
        let shown = format!("{message:?}");
        assert!(
            shown.contains("note") && !shown.contains("private"),
            "{shown}"
        );
        let shown = format!("{:?}", arrive(&message));
        assert!(
            shown.contains("note") && !shown.contains("private"),
            "{shown}"
        );
    }

    #[test]
    fn data_stays_on_one_line() {
        assert_eq!(
            one_line("{\r\n\"a\": \"\\n\"}".into()),
            "{  \"a\": \"\\n\"}"
        );
        assert_eq!(one_line("{}".into()), "{}");
    }

    #[test]
    fn rooms_of_different_kinds_never_meet() {
        let rooms = BTreeSet::from([
            Room::user(ID),
            Room::session(ID),
            Room::in_scope(ID, "staff"),
            Room::shared("staff"),
        ]);
        assert_eq!(rooms.len(), 4);
        let member = Member::new(ID, ID).in_scope(ID, ["inbox", "staff"]);
        assert_eq!(member.scope, Some(ID));
        assert!(member.rooms.contains(&Room::in_scope(ID, "inbox")));
        assert_eq!(member.room(Room::shared("staff")).rooms.len(), 3);
    }
}
