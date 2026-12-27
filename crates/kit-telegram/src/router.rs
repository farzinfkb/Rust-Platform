//! Update router: commands, callback prefixes, per-chat flows, photo/document/voice, text.
//!
//! A command ends the chat's flow before its handler runs. An active flow claims text, photo,
//! document and voice messages ahead of the generic handlers; callbacks are routed by prefix and
//! get the flow without ending it.
//!
//! The updates of one person are handled one at a time: a handler reads the flow, acts and writes it back,
//! so a double tap, an album or a second device must not run two of them at once. A flow belongs to a chat:
//! where several people share the flow of a group, move it with [`FlowStore::advance`] or take turns by chat
//! ([`Router::turn_by`]).

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use crate::core::{
    callback::Callback,
    types::{CallbackQuery, ChatMemberUpdated, Message, Update, User},
};
use crate::flow::{FlowState, FlowStore};

/// What a handler may fail with; the router only passes it on.
pub type HandlerError = Box<dyn std::error::Error + Send + Sync>;
type BoxFuture = Pin<Box<dyn Future<Output = Result<(), HandlerError>> + Send>>;
/// A registered update handler.
pub type Handler = Arc<dyn Fn(Incoming) -> BoxFuture + Send + Sync>;

/// Wraps an async closure as a [`Handler`].
pub fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(Incoming) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), HandlerError>> + Send + 'static,
{
    Arc::new(move |i| Box::pin(f(i)))
}

/// The classified content of an update.
#[derive(Clone)]
#[non_exhaustive]
pub enum Event {
    /// A message that starts with `/`.
    Command {
        /// In lower case, without `/` and the bot's name.
        name: String,
        /// What follows the command, trimmed.
        args: String,
        /// The whole message.
        message: Message,
    },
    /// A press on an inline button.
    Callback {
        /// The press; answer its `id`.
        query: CallbackQuery,
        /// Its data, taken apart. From the client, so check it.
        data: Callback,
    },
    /// A text that is not a command.
    Text(Message),
    /// A photo, with or without a caption.
    Photo(Message),
    /// A file.
    Document(Message),
    /// A voice note.
    Voice(Message),
    /// The bot was added, removed, blocked or unblocked.
    MemberUpdated(ChatMemberUpdated),
}

/// The kind, and the message as its own `Debug` shows it.
impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command { message, .. } => f
                .debug_struct("Command")
                .field("message", message)
                .finish_non_exhaustive(),
            Self::Callback { query, .. } => f
                .debug_struct("Callback")
                .field("query", query)
                .finish_non_exhaustive(),
            Self::Text(m) | Self::Photo(m) | Self::Document(m) | Self::Voice(m) => m.fmt(f),
            Self::MemberUpdated(m) => m.fmt(f),
        }
    }
}

/// What a handler receives.
#[derive(Debug, Clone)]
pub struct Incoming {
    /// Telegram's number of the update.
    pub update_id: i64,
    /// Where the update happened; equals the user id in a private chat.
    pub chat_id: i64,
    /// Who caused it; absent for a channel post.
    pub user: Option<User>,
    /// The chat's active flow, if any (loaded for every event).
    pub flow: Option<FlowState>,
    /// What happened.
    pub event: Event,
}

/// Which kind of handler ran; `Unhandled` when none did (the webhook still acknowledges the
/// update).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Dispatched {
    /// The handler of a command.
    Command,
    /// The handler of a callback prefix.
    Callback,
    /// The handler of the chat's active flow.
    Flow,
    /// The handler of texts.
    Text,
    /// The handler of photos.
    Photo,
    /// The handler of documents.
    Document,
    /// The handler of voice notes.
    Voice,
    /// The handler of membership changes.
    MemberUpdated,
    /// No handler is registered for it.
    Unhandled,
}

/// Parses `/cmd`, `/cmd@bot args` into `(name, args)`.
pub fn parse_command(text: &str) -> Option<(String, String)> {
    parse_command_target(text).map(|(name, _, args)| (name, args))
}

/// Parses `/cmd`, `/cmd@bot args` into `(name, bot the command is addressed to, args)`.
pub fn parse_command_target(text: &str) -> Option<(String, Option<String>, String)> {
    let rest = text.strip_prefix('/')?;
    let (head, args) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    let mut parts = head.split('@');
    let name = parts.next().unwrap_or_default().to_ascii_lowercase();
    let target = parts.next().filter(|t| !t.is_empty()).map(str::to_owned);
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    ok.then(|| (name, target, args.to_owned()))
}

/// What no handler took, of [`Router::dispatch_keeping_unhandled`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Unhandled {
    /// A message: an unknown command, or a kind without a handler.
    Message(Message),
    /// A press on a button nobody knows, such as one of an old release. Its spinner runs until
    /// [`BotClient::answer_callback_query`](crate::BotClient::answer_callback_query) is called.
    Callback(CallbackQuery),
}

/// Where an update goes.
enum Route {
    Run(Dispatched, BoxFuture),
    Unhandled(Option<Box<Unhandled>>),
}

/// Senders share this many locks; two on one lock only wait for each other.
const TURNS: usize = 256;

type TurnKey = Arc<dyn Fn(&Update) -> Option<i64> + Send + Sync>;

/// Who an update is from; the chat when it does not say (a channel post, an anonymous admin).
fn sender(update: &Update) -> Option<i64> {
    if let Some(q) = &update.callback_query {
        return Some(q.from.id);
    }
    if let Some(m) = &update.message {
        return Some(m.from.as_ref().map_or(m.chat.id, |u| u.id));
    }
    update.my_chat_member.as_ref().map(|m| m.from.id)
}

/// Routes an update to one handler. Precedence: callback prefix; membership change; command (which
/// first clears the chat's flow); then the chat's active flow; then the handler for the message
/// kind. Clones share the turns of the senders.
#[derive(Clone)]
pub struct Router {
    flows: FlowStore,
    bot_username: Option<String>,
    commands: HashMap<String, Handler>,
    callbacks: HashMap<String, Handler>,
    flow_handlers: HashMap<String, Handler>,
    text: Option<Handler>,
    photo: Option<Handler>,
    document: Option<Handler>,
    voice: Option<Handler>,
    member_updated: Option<Handler>,
    turn_key: TurnKey,
    turns: Arc<[tokio::sync::Mutex<()>]>,
}

impl Router {
    /// A router with no handlers.
    pub fn new(flows: FlowStore) -> Self {
        Self {
            flows,
            bot_username: None,
            commands: HashMap::new(),
            callbacks: HashMap::new(),
            flow_handlers: HashMap::new(),
            text: None,
            photo: None,
            document: None,
            voice: None,
            member_updated: None,
            turn_key: Arc::new(sender),
            turns: std::iter::repeat_with(Default::default)
                .take(TURNS)
                .collect(),
        }
    }

    /// The flow store dispatch reads from, for handlers that set the next step.
    pub fn flows(&self) -> &FlowStore {
        &self.flows
    }

    /// The bot's own username (without `@`): `/cmd@OtherBot` is then left to the other bot.
    #[must_use]
    pub fn bot_username(mut self, username: &str) -> Self {
        self.bot_username = Some(username.trim_start_matches('@').to_ascii_lowercase());
        self
    }

    /// Handles updates with the same key one at a time, instead of those of one sender (of one chat when the
    /// update names no sender). `None` is not made to wait. Turns of the sender cover the
    /// flows of private chats; those of the chat cover the flow of a group, but not a press in the group that
    /// writes the flow of a private chat.
    #[must_use]
    pub fn turn_by(mut self, key: impl Fn(&Update) -> Option<i64> + Send + Sync + 'static) -> Self {
        self.turn_key = Arc::new(key);
        self
    }

    /// A command (without `/`). Running one cancels the chat's active flow first.
    #[must_use]
    pub fn command(mut self, name: &str, h: Handler) -> Self {
        self.commands.insert(name.to_ascii_lowercase(), h);
        self
    }

    /// Callback queries whose data starts with `prefix:`.
    #[must_use]
    pub fn callback(mut self, prefix: &str, h: Handler) -> Self {
        self.callbacks.insert(prefix.to_owned(), h);
        self
    }

    /// Text, photo, document and voice messages of a chat whose active flow is `flow`.
    #[must_use]
    pub fn flow(mut self, flow: &str, h: Handler) -> Self {
        self.flow_handlers.insert(flow.to_owned(), h);
        self
    }

    /// Text messages that no flow claimed.
    #[must_use]
    pub fn on_text(mut self, h: Handler) -> Self {
        self.text = Some(h);
        self
    }

    /// Photos that no flow claimed.
    #[must_use]
    pub fn on_photo(mut self, h: Handler) -> Self {
        self.photo = Some(h);
        self
    }

    /// Documents that no flow claimed.
    #[must_use]
    pub fn on_document(mut self, h: Handler) -> Self {
        self.document = Some(h);
        self
    }

    /// Voice notes that no flow claimed.
    #[must_use]
    pub fn on_voice(mut self, h: Handler) -> Self {
        self.voice = Some(h);
        self
    }

    /// The bot's own membership changed (blocked, unblocked, removed).
    #[must_use]
    pub fn on_member_updated(mut self, h: Handler) -> Self {
        self.member_updated = Some(h);
        self
    }

    /// Runs the handler the update belongs to, when it is the sender's turn, loading the chat's flow first.
    /// The handler's error and flow store errors are returned as is.
    ///
    /// A handler must not dispatch another update and wait for it: senders share a limited number of turns, so
    /// it may wait for itself, whoever the update is from.
    pub async fn dispatch(&self, update: Update) -> Result<Dispatched, HandlerError> {
        Ok(self.dispatch_keeping_unhandled(update).await?.0)
    }

    /// [`Router::dispatch`], which also gives back what an [`Dispatched::Unhandled`] update held, so that a host
    /// answering those need not copy every update first.
    pub async fn dispatch_keeping_unhandled(
        &self,
        update: Update,
    ) -> Result<(Dispatched, Option<Unhandled>), HandlerError> {
        let _turn = match (self.turn_key)(&update) {
            Some(key) => {
                let slot = usize::try_from(key.unsigned_abs() % TURNS as u64).unwrap_or_default();
                Some(self.turns[slot].lock().await)
            }
            None => None,
        };
        // Routed on the heap and before the handler runs: an update is large, and the copies routing makes of it
        // would be stack below every handler.
        match Box::pin(self.route(update)).await? {
            Route::Run(kind, handler) => {
                handler.await?;
                Ok((kind, None))
            }
            Route::Unhandled(left) => Ok((Dispatched::Unhandled, left.map(|u| *u))),
        }
    }

    /// The handler of the update, not started yet.
    async fn route(&self, update: Update) -> Result<Route, HandlerError> {
        let update_id = update.update_id;
        if let Some(q) = update.callback_query {
            let chat_id = q.message.as_ref().map_or(q.from.id, |m| m.chat.id);
            let data = q.data.as_deref().and_then(|d| Callback::decode(d).ok());
            let known = data.and_then(|d| Some((self.callbacks.get(&d.prefix)?, d)));
            let Some((h, data)) = known else {
                return Ok(Route::Unhandled(Some(Box::new(Unhandled::Callback(q)))));
            };
            let incoming = Incoming {
                update_id,
                chat_id,
                user: Some(q.from.clone()),
                flow: self.flows.get(chat_id).await?,
                event: Event::Callback { query: q, data },
            };
            return Ok(Route::Run(Dispatched::Callback, h(incoming)));
        }
        if let Some(m) = update.my_chat_member {
            let Some(h) = &self.member_updated else {
                return Ok(Route::Unhandled(None));
            };
            let incoming = Incoming {
                update_id,
                chat_id: m.chat.id,
                user: Some(m.from.clone()),
                flow: None,
                event: Event::MemberUpdated(m),
            };
            return Ok(Route::Run(Dispatched::MemberUpdated, h(incoming)));
        }
        let Some(message) = update.message else {
            return Ok(Route::Unhandled(None));
        };
        let chat_id = message.chat.id;
        let user = message.from.clone();

        if let Some((name, target, args)) = message.text.as_deref().and_then(parse_command_target) {
            if let (Some(me), Some(target)) = (&self.bot_username, &target)
                && !target.eq_ignore_ascii_case(me)
            {
                return Ok(Route::Unhandled(Some(Box::new(Unhandled::Message(
                    message,
                )))));
            }
            let Some(h) = self.commands.get(&name) else {
                return Ok(Route::Unhandled(Some(Box::new(Unhandled::Message(
                    message,
                )))));
            };
            self.flows.clear(chat_id).await?;
            let incoming = Incoming {
                update_id,
                chat_id,
                user,
                flow: None,
                event: Event::Command {
                    name,
                    args,
                    message,
                },
            };
            return Ok(Route::Run(Dispatched::Command, h(incoming)));
        }

        let flow = self.flows.get(chat_id).await?;
        let (event, own) = if message.photo.is_some() {
            (Event::Photo(message), self.photo.as_ref())
        } else if message.document.is_some() {
            (Event::Document(message), self.document.as_ref())
        } else if message.voice.is_some() {
            (Event::Voice(message), self.voice.as_ref())
        } else if message.text.is_some() {
            (Event::Text(message), self.text.as_ref())
        } else {
            return Ok(Route::Unhandled(Some(Box::new(Unhandled::Message(
                message,
            )))));
        };
        let kind = match &event {
            Event::Photo(_) => Dispatched::Photo,
            Event::Document(_) => Dispatched::Document,
            Event::Voice(_) => Dispatched::Voice,
            _ => Dispatched::Text,
        };
        let (h, result) = match flow.as_ref().and_then(|f| self.flow_handlers.get(&f.flow)) {
            Some(h) => (h, Dispatched::Flow),
            None => match own {
                Some(h) => (h, kind),
                None => {
                    let message = match event {
                        Event::Photo(m) | Event::Document(m) | Event::Voice(m) | Event::Text(m) => {
                            Some(Unhandled::Message(m))
                        }
                        _ => None,
                    };
                    return Ok(Route::Unhandled(message.map(Box::new)));
                }
            },
        };
        let incoming = Incoming {
            update_id,
            chat_id,
            user,
            flow,
            event,
        };
        Ok(Route::Run(result, h(incoming)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse_command("/start"), Some(("start".into(), "".into())));
        assert_eq!(
            parse_command("/Start@ExampleBot  ref_7 x"),
            Some(("start".into(), "ref_7 x".into()))
        );
        assert_eq!(
            parse_command_target("/Start@ExampleBot a"),
            Some(("start".into(), Some("ExampleBot".into()), "a".into()))
        );
        assert_eq!(
            parse_command_target("/start"),
            Some(("start".into(), None, "".into()))
        );
        assert_eq!(parse_command("/"), None);
        assert_eq!(parse_command("hello /start"), None);
        assert_eq!(parse_command("/سلام"), None);
    }
}
