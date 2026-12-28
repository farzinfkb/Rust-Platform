//! Bot API client over `kit-egress`. Never logs the bot token or message contents.

mod album;
mod business;
mod chats;
mod context;
mod media;
mod profile;
mod webhook_info;

use std::{pin::Pin, sync::Arc, time::Duration};

use kit_egress::{BodyError, Egress, EgressError, ErrorKind, ResponseExt, Secret, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::core::types::{
    BotCommand, ChatMember, InlineKeyboardMarkup, Message, ParseMode, ReplyMarkup,
};
use crate::multipart::FilePart;

pub use album::{AlbumError, AlbumItem, AlbumKind, SendAlbum};
pub use business::{PostStory, StoryContent, StoryPeriod};
pub use chats::{BotInfo, ChatRef};
pub use context::{ReplyParameters, SendContext};
pub use media::{EditMessageCaption, InputFile, SendMedia};
pub use webhook_info::WebhookInfo;

/// Telegram's public Bot API.
pub const DEFAULT_BASE_URL: &str = "https://api.telegram.org";

/// The kinds of updates [`Router`](crate::Router) knows, for [`BotClient::set_webhook`].
pub const ALLOWED_UPDATES: &[&str] = &["message", "callback_query", "my_chat_member"];

/// Every kind [`Update`](crate::Update) reads, for a host that handles edits and connected accounts itself.
/// The router leaves those unhandled.
pub const ALL_UPDATES: &[&str] = &[
    "message",
    "callback_query",
    "my_chat_member",
    "edited_message",
    "business_connection",
    "business_message",
    "edited_business_message",
    "deleted_business_messages",
];

/// Largest answer of an API call that is read. Real ones are a few kilobytes.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Why a Bot API call failed. Carries no request data, so it is safe to log with
/// [`TelegramError::code`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TelegramError {
    /// Still rate limited after the one automatic retry.
    #[error("rate limited (retry after {retry_after}s)")]
    RateLimited {
        /// Seconds Telegram asked to wait.
        retry_after: u64,
    },
    /// 403: the user blocked the bot, or the bot was removed from the chat.
    #[error("forbidden (bot blocked or removed)")]
    Forbidden,
    /// 401: the token is wrong or revoked.
    #[error("unauthorized (bad bot token)")]
    Unauthorized,
    /// 404: no such method or file.
    #[error("not found")]
    NotFound,
    /// Editing a message to the content it already has.
    #[error("message is not modified")]
    NotModified,
    /// Deleting a message that is not there, or not any more.
    #[error("message to delete not found")]
    MessageGone,
    /// 400: refused for its content, or the chat is unknown; the same call fails again.
    #[error("bad request")]
    BadRequest,
    /// Any other error answer.
    #[error("telegram error {code}")]
    Api {
        /// The HTTP status or Telegram's `error_code`.
        code: u16,
    },
    /// No answer: the connection broke off or timed out. The call may have arrived.
    #[error("telegram unreachable")]
    Unreachable,
    /// No connection could be made: nothing was sent, so sending again cannot do it twice.
    #[error("no connection to telegram")]
    NotSent,
    /// An answer that is not the JSON the Bot API documents, or is over 1 MiB.
    #[error("unexpected response from telegram")]
    BadResponse,
    /// A download over the limit the caller gave, or over that of Telegram for bots.
    #[error("file larger than the allowed size")]
    TooLarge,
    /// The host's [`CallGate`] refused the call: nothing was sent.
    #[error("telegram circuit open")]
    CircuitOpen,
}

/// What one Bot API call showed about Telegram itself, as opposed to the chat it was about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// It answered, whatever it said: a refusal for one chat (403, 400) or a 429 is an answer.
    Answered,
    /// Not reached, timed out, or a 5xx or unreadable answer.
    Failed,
}

/// Decides whether a call may go out; a host puts its circuit breaker here
/// ([`BotClient::with_gate`]). Every request passes it, the retry after a 429 too.
pub trait CallGate: Send + Sync {
    /// Admits one call, or `None` to refuse it with [`TelegramError::CircuitOpen`].
    fn admit(&self) -> Option<Box<dyn CallPass>>;
}

/// An admitted call. Dropping it unfinished (the call was cancelled) says nothing about Telegram.
pub trait CallPass: Send {
    /// Reports how the call ended.
    fn finish(self: Box<Self>, health: Health);
}

impl TelegramError {
    /// Short code safe to store and log (`403`, `unreachable`, ...).
    pub fn code(&self) -> String {
        match self {
            Self::RateLimited { .. } => "429".into(),
            Self::Forbidden => "403".into(),
            Self::Unauthorized => "401".into(),
            Self::NotFound => "404".into(),
            Self::NotModified | Self::MessageGone | Self::BadRequest => "400".into(),
            Self::Api { code } => code.to_string(),
            Self::Unreachable | Self::NotSent => "unreachable".into(),
            Self::BadResponse => "bad_response".into(),
            Self::TooLarge => "too_large".into(),
            Self::CircuitOpen => "circuit_open".into(),
        }
    }

    /// Worth retrying later (as opposed to a permanent refusal).
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::Unreachable
                | Self::NotSent
                | Self::BadResponse
                | Self::CircuitOpen
        ) || matches!(self, Self::Api { code } if *code >= 500)
    }

    /// Whether Telegram may have done what was asked: there was no answer, or none that can be read. A sender
    /// that must not send twice stops here and does not repeat the call.
    pub fn may_have_arrived(&self) -> bool {
        matches!(self, Self::Unreachable | Self::BadResponse)
            || matches!(self, Self::Api { code } if *code >= 500)
    }

    fn health<T>(result: &Result<T, Self>) -> Health {
        match result {
            Err(Self::Unreachable | Self::NotSent | Self::BadResponse) => Health::Failed,
            Err(Self::Api { code }) if *code >= 500 => Health::Failed,
            _ => Health::Answered,
        }
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
    description: Option<String>,
    parameters: Option<ResponseParameters>,
}

#[derive(Deserialize)]
struct ResponseParameters {
    retry_after: Option<u64>,
}

fn map_error(code: u16, description: Option<&str>, retry_after: Option<u64>) -> TelegramError {
    match code {
        429 => TelegramError::RateLimited {
            retry_after: retry_after.unwrap_or(1),
        },
        403 => TelegramError::Forbidden,
        401 => TelegramError::Unauthorized,
        404 => TelegramError::NotFound,
        400 if description.is_some_and(|d| d.contains("message is not modified")) => {
            TelegramError::NotModified
        }
        400 if description.is_some_and(|d| d.contains("message to delete not found")) => {
            TelegramError::MessageGone
        }
        400 if description.is_some_and(|d| d.contains("file is too big")) => {
            TelegramError::TooLarge
        }
        400 => TelegramError::BadRequest,
        c => TelegramError::Api { code: c },
    }
}

/// The error for a call that got no answer.
fn unanswered(e: &EgressError) -> TelegramError {
    let sent = matches!(e, EgressError::Transport { kind, .. } if *kind != ErrorKind::Connect);
    if sent {
        TelegramError::Unreachable
    } else {
        TelegramError::NotSent
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// `text` and `show_alert` are sent only when set: a JSON `null` text makes Telegram show the
/// literal toast "null".
fn answer_callback_params(
    callback_query_id: &str,
    text: Option<&str>,
    show_alert: bool,
) -> serde_json::Value {
    let mut p = serde_json::json!({"callback_query_id": callback_query_id});
    if let Some(t) = text {
        p["text"] = t.into();
    }
    if show_alert {
        p["show_alert"] = true.into();
    }
    p
}

/// Telegram's link preview switch.
#[derive(Debug, Clone, Serialize)]
pub struct LinkPreviewOptions {
    /// `true` shows no preview card.
    pub is_disabled: bool,
}

/// Parameters of `sendMessage`.
#[derive(Clone, Serialize)]
#[non_exhaustive]
pub struct SendMessage {
    /// The chat to send to.
    pub chat_id: i64,
    /// At most 4,096 characters after the markup is parsed.
    pub text: String,
    /// How Telegram reads the text; plain when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<ParseMode>,
    /// Buttons under the message, or the reply keyboard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<ReplyMarkup>,
    /// Absent: Telegram previews the first link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_preview_options: Option<LinkPreviewOptions>,
    /// `true` delivers without a sound.
    #[serde(skip_serializing_if = "is_false")]
    pub disable_notification: bool,
    /// What it answers, its topic, and the account it is sent for.
    #[serde(flatten)]
    pub context: SendContext,
}

impl SendMessage {
    /// Plain text, no keyboard, notifying.
    pub fn new(chat_id: i64, text: impl Into<String>) -> Self {
        Self {
            chat_id,
            text: text.into(),
            parse_mode: None,
            reply_markup: None,
            link_preview_options: None,
            disable_notification: false,
            context: SendContext::default(),
        }
    }

    /// Interprets the text as Telegram HTML; every interpolated value must already be escaped.
    #[must_use]
    pub fn html(mut self) -> Self {
        self.parse_mode = Some(ParseMode::Html);
        self
    }

    /// Attaches an inline or reply keyboard.
    #[must_use]
    pub fn markup(mut self, markup: impl Into<ReplyMarkup>) -> Self {
        self.reply_markup = Some(markup.into());
        self
    }

    /// Suppresses the preview card of links in the text.
    #[must_use]
    pub fn no_preview(mut self) -> Self {
        self.link_preview_options = Some(LinkPreviewOptions { is_disabled: true });
        self
    }

    /// Makes it an answer, puts it in a topic or sends it for a connected account.
    #[must_use]
    pub fn context(mut self, context: SendContext) -> Self {
        self.context = context;
        self
    }

    /// Delivers the message without a sound.
    #[must_use]
    pub fn silent(mut self) -> Self {
        self.disable_notification = true;
        self
    }
}

crate::core::debug_only! {
    SendMessage { chat_id }
    EditMessageText { chat_id, message_id }
    TgFile { file_size }
}

impl From<InlineKeyboardMarkup> for ReplyMarkup {
    fn from(m: InlineKeyboardMarkup) -> Self {
        ReplyMarkup::Inline(m)
    }
}

impl From<crate::core::types::ReplyKeyboardMarkup> for ReplyMarkup {
    fn from(m: crate::core::types::ReplyKeyboardMarkup) -> Self {
        ReplyMarkup::Reply(m)
    }
}

/// Parameters of `editMessageText`. A `reply_markup` of `None` removes the message's keyboard.
#[derive(Clone, Serialize)]
#[non_exhaustive]
pub struct EditMessageText {
    /// The chat of the message.
    pub chat_id: i64,
    /// The message to change; only one the bot sent.
    pub message_id: i64,
    /// The new text, at most 4,096 characters after the markup is parsed.
    pub text: String,
    /// How Telegram reads the text; plain when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<ParseMode>,
    /// The buttons afterwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<InlineKeyboardMarkup>,
    /// The connection the message was sent through, for one of a connected account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub business_connection_id: Option<String>,
}

impl EditMessageText {
    /// Plain text, keyboard removed.
    pub fn new(chat_id: i64, message_id: i64, text: impl Into<String>) -> Self {
        Self {
            chat_id,
            message_id,
            text: text.into(),
            parse_mode: None,
            reply_markup: None,
            business_connection_id: None,
        }
    }

    /// Interprets the text as Telegram HTML; every interpolated value must already be escaped.
    #[must_use]
    pub fn html(mut self) -> Self {
        self.parse_mode = Some(ParseMode::Html);
        self
    }

    /// The message was sent for a connected account, through this connection.
    #[must_use]
    pub fn business(mut self, connection_id: impl Into<String>) -> Self {
        self.business_connection_id = Some(connection_id.into());
        self
    }

    /// The keyboard the message has afterwards.
    #[must_use]
    pub fn markup(mut self, markup: InlineKeyboardMarkup) -> Self {
        self.reply_markup = Some(markup);
        self
    }
}

/// Answer of `getFile`. `file_path` is valid for about an hour and feeds
/// [`BotClient::download_file`].
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct TgFile {
    /// The id that was asked for; Telegram may give a new one.
    pub file_id: String,
    /// Size in bytes, when Telegram knows it.
    #[serde(default)]
    pub file_size: Option<u64>,
    /// Where to download it; [`BotClient::get_file`] answers `TooLarge` for a file
    /// over Telegram's download limit.
    #[serde(default)]
    pub file_path: Option<String>,
}

/// Id of the copy `copyMessage` made.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MessageId {
    /// Id in the chat it was copied to.
    pub message_id: i64,
}

/// Bot API client. Cheap to clone.
#[derive(Clone)]
pub struct BotClient {
    egress: Egress,
    token: Secret,
    base_url: String,
    max_retry_wait: Duration,
    gate: Option<Arc<dyn CallGate>>,
    timeout: Option<Duration>,
    upload_timeout: Option<Duration>,
}

impl std::fmt::Debug for BotClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotClient")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl BotClient {
    /// A client for [`DEFAULT_BASE_URL`]; all traffic goes through `egress`. A 429 asking for at
    /// most 30 s is waited out once.
    pub fn new(egress: Egress, token: Secret) -> Self {
        Self {
            egress,
            token,
            base_url: DEFAULT_BASE_URL.to_owned(),
            max_retry_wait: Duration::from_secs(30),
            gate: None,
            timeout: None,
            upload_timeout: None,
        }
    }

    /// Puts `gate` in front of every request.
    #[must_use]
    pub fn with_gate(mut self, gate: Arc<dyn CallGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// How long one try of a call may take. At first the time `egress` allows for the host.
    #[must_use]
    pub fn with_timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// The same for calls that upload a file, and for downloads. At first the time `egress` allows for the
    /// host, which is short for a file of 50 MB.
    #[must_use]
    pub fn with_upload_timeout(mut self, d: Duration) -> Self {
        self.upload_timeout = Some(d);
        self
    }

    async fn gated<T>(
        &self,
        call: impl Future<Output = Result<T, TelegramError>>,
    ) -> Result<T, TelegramError> {
        let Some(gate) = &self.gate else {
            return call.await;
        };
        let pass = gate.admit().ok_or(TelegramError::CircuitOpen)?;
        let result = call.await;
        pass.finish(TelegramError::health(&result));
        result
    }

    /// Points the client at another Bot API server (a local mock in tests).
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Longest `retry_after` the client sleeps before its one retry (longer waits are not
    /// retried; the caller gets `RateLimited`).
    #[must_use]
    pub fn with_max_retry_wait(mut self, d: Duration) -> Self {
        self.max_retry_wait = d;
        self
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base_url, self.token.expose())
    }

    /// `body` builds `(content type, bytes)` for one try: the bytes move into the request, so
    /// that a large upload is not held twice.
    async fn attempt<T: DeserializeOwned>(
        &self,
        method: &str,
        timeout: Option<Duration>,
        body: &impl Fn() -> Result<(String, Vec<u8>), TelegramError>,
    ) -> Result<T, TelegramError> {
        self.gated(self.request(method, timeout, body)).await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        timeout: Option<Duration>,
        body: &impl Fn() -> Result<(String, Vec<u8>), TelegramError>,
    ) -> Result<T, TelegramError> {
        let transport = |e: EgressError| {
            tracing::warn!(method, "telegram request failed");
            unanswered(&e)
        };
        let (content_type, body) = body()?;
        let mut request = self
            .egress
            .post(&self.method_url(method))
            .map_err(transport)?
            .header(
                header::CONTENT_TYPE,
                header::HeaderValue::from_str(&content_type)
                    .map_err(|_| TelegramError::BadRequest)?,
            )
            .body(body);
        if let Some(d) = timeout {
            request = request.timeout(d);
        }
        let resp = request.send().await.map_err(transport)?;
        let http = resp.status().as_u16();
        let bytes = match resp.bytes_capped(MAX_RESPONSE_BYTES).await {
            Ok(b) => b,
            Err(BodyError::Read(_)) => return Err(TelegramError::Unreachable),
            Err(BodyError::TooLarge { .. }) => {
                tracing::warn!(method, "telegram answer over the size limit");
                return Err(if http >= 400 {
                    map_error(http, None, None)
                } else {
                    TelegramError::BadResponse
                });
            }
        };
        let env: Envelope<T> = match serde_json::from_slice(&bytes) {
            Ok(e) => e,
            Err(_) if http >= 400 => return Err(map_error(http, None, None)),
            Err(_) => return Err(TelegramError::BadResponse),
        };
        if env.ok {
            return env.result.ok_or(TelegramError::BadResponse);
        }
        let err = map_error(
            env.error_code.unwrap_or(http),
            env.description.as_deref(),
            env.parameters.and_then(|p| p.retry_after),
        );
        if !matches!(err, TelegramError::NotModified | TelegramError::MessageGone) {
            tracing::warn!(method, code = %err.code(), "telegram call refused");
        }
        Err(err)
    }

    /// One automatic retry after `retry_after` on 429.
    ///
    /// On the heap: what waits for the network is large, and a handler with many calls would hold room for each of
    /// them on its stack. Not an `async fn`, so that not even the way to the heap is below the running call.
    fn execute<'a, T: DeserializeOwned + Send>(
        &'a self,
        method: &'a str,
        timeout: Option<Duration>,
        body: impl Fn() -> Result<(String, Vec<u8>), TelegramError> + Send + Sync + 'a,
    ) -> Pin<Box<dyn Future<Output = Result<T, TelegramError>> + Send + 'a>> {
        Box::pin(async move {
            match self.attempt(method, timeout, &body).await {
                Err(TelegramError::RateLimited { retry_after })
                    if Duration::from_secs(retry_after) <= self.max_retry_wait =>
                {
                    tokio::time::sleep(Duration::from_secs(retry_after)).await;
                    self.attempt(method, timeout, &body).await
                }
                other => other,
            }
        })
    }

    async fn call<T: DeserializeOwned + Send>(
        &self,
        method: &str,
        params: &(impl Serialize + Sync),
    ) -> Result<T, TelegramError> {
        self.execute(method, self.timeout, || {
            let body = serde_json::to_vec(params).map_err(|_| TelegramError::BadRequest)?;
            Ok(("application/json".to_owned(), body))
        })
        .await
    }

    /// A call whose parameters refer to uploaded files by the name of their part.
    async fn call_with_files<T: DeserializeOwned + Send>(
        &self,
        method: &str,
        params: &serde_json::Value,
        files: &[FilePart<'_>],
    ) -> Result<T, TelegramError> {
        if files.is_empty() {
            return self.call(method, params).await;
        }
        self.execute(method, self.upload_timeout, || {
            Ok(crate::multipart::body(params, files))
        })
        .await
    }

    /// Sends a text message. A 403 means the user blocked the bot.
    pub async fn send_message(&self, m: &SendMessage) -> Result<Message, TelegramError> {
        self.call("sendMessage", m).await
    }

    /// [`BotClient::send_message`] that reads nothing of the answer but the id: an answer with a message this
    /// kit cannot read is still a message that arrived.
    pub(crate) async fn send_for_id(&self, m: &SendMessage) -> Result<MessageId, TelegramError> {
        self.call("sendMessage", m).await
    }

    /// Replaces a message's text and keyboard. `NotModified` means it already has them and is
    /// usually not a failure; a photo message cannot be edited this way (`BadRequest`).
    pub async fn edit_message_text(&self, m: &EditMessageText) -> Result<Message, TelegramError> {
        self.call("editMessageText", m).await
    }

    /// `None` removes the inline keyboard.
    pub async fn edit_message_reply_markup(
        &self,
        chat_id: i64,
        message_id: i64,
        markup: Option<&InlineKeyboardMarkup>,
    ) -> Result<Message, TelegramError> {
        let mut p = serde_json::json!({"chat_id": chat_id, "message_id": message_id});
        if let Some(m) = markup {
            p["reply_markup"] = serde_json::to_value(m).map_err(|_| TelegramError::BadRequest)?;
        }
        self.call("editMessageReplyMarkup", &p).await
    }

    /// Acknowledges a button press, optionally with a toast or (`show_alert`) a dialog. Telegram
    /// accepts it only for a short time after the press.
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> Result<(), TelegramError> {
        let p = answer_callback_params(callback_query_id, text, show_alert);
        self.call::<bool>("answerCallbackQuery", &p)
            .await
            .map(|_| ())
    }

    /// Looks up a received file so it can be downloaded.
    pub async fn get_file(&self, file_id: &str) -> Result<TgFile, TelegramError> {
        self.call("getFile", &serde_json::json!({"file_id": file_id}))
            .await
    }

    /// Downloads a file by the `file_path` from [`BotClient::get_file`], reading the body in
    /// chunks and failing with `TooLarge` past `max_bytes` (the egress client buffers bodies,
    /// so there is no unbounded streaming).
    pub async fn download_file(
        &self,
        file_path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, TelegramError> {
        if file_path.is_empty()
            || file_path.starts_with('/')
            || file_path.split('/').any(|s| s == "..")
        {
            return Err(TelegramError::BadRequest);
        }
        Box::pin(self.gated(self.fetch_file(file_path, max_bytes))).await
    }

    async fn fetch_file(&self, file_path: &str, max_bytes: u64) -> Result<Vec<u8>, TelegramError> {
        let url = format!(
            "{}/file/bot{}/{file_path}",
            self.base_url,
            self.token.expose()
        );
        let transport = |e: EgressError| {
            tracing::warn!("telegram file download failed");
            unanswered(&e)
        };
        let mut request = self.egress.get(&url).map_err(transport)?;
        if let Some(d) = self.upload_timeout {
            request = request.timeout(d);
        }
        let resp = request.send().await.map_err(transport)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(map_error(status.as_u16(), None, None));
        }
        match resp
            .bytes_capped(usize::try_from(max_bytes).unwrap_or(usize::MAX))
            .await
        {
            Ok(b) => Ok(b.into()),
            Err(BodyError::Read(_)) => Err(TelegramError::Unreachable),
            Err(BodyError::TooLarge { .. }) => Err(TelegramError::TooLarge),
        }
    }

    /// Looks a received file up and downloads it, at most `max_bytes` of it. Telegram itself gives bots files of
    /// up to 20 MB. The address of a file holds the bot token, so there is no method that returns it: a host
    /// passes the bytes on.
    pub async fn download(&self, file_id: &str, max_bytes: u64) -> Result<Vec<u8>, TelegramError> {
        let file = self.get_file(file_id).await?;
        if file.file_size.is_some_and(|size| size > max_bytes) {
            return Err(TelegramError::TooLarge);
        }
        let path = file.file_path.ok_or(TelegramError::TooLarge)?;
        self.download_file(&path, max_bytes).await
    }

    /// A user's role in a chat; the bot must be able to see the member list (admin in channels).
    pub async fn get_chat_member(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> Result<ChatMember, TelegramError> {
        self.call(
            "getChatMember",
            &serde_json::json!({"chat_id": chat_id, "user_id": user_id}),
        )
        .await
    }

    /// Whether `user_id` is currently in the channel/group (the bot must be an admin there).
    pub async fn is_member(&self, chat_id: i64, user_id: i64) -> Result<bool, TelegramError> {
        Ok(self.get_chat_member(chat_id, user_id).await?.is_present())
    }

    /// `language_code` `None` sets the default command list.
    pub async fn set_my_commands(
        &self,
        commands: &[BotCommand],
        language_code: Option<&str>,
    ) -> Result<(), TelegramError> {
        let mut p = serde_json::json!({"commands": commands});
        if let Some(l) = language_code {
            p["language_code"] = l.into();
        }
        self.call::<bool>("setMyCommands", &p).await.map(|_| ())
    }

    /// Registers where Telegram delivers updates; `secret_token` comes back in a header of every
    /// delivery and is what [`Webhook`](crate::webhook::Webhook) checks. `allowed_updates` is
    /// [`ALLOWED_UPDATES`] or [`ALL_UPDATES`]. Telegram keeps the list a webhook was set with:
    /// [`heal_webhook`](crate::heal_webhook) notices an old one.
    pub async fn set_webhook(
        &self,
        url: &str,
        secret_token: &Secret,
        allowed_updates: &[&str],
    ) -> Result<(), TelegramError> {
        let p = serde_json::json!({
            "url": url,
            "secret_token": secret_token.expose(),
            "allowed_updates": allowed_updates,
        });
        self.call::<bool>("setWebhook", &p).await.map(|_| ())
    }

    /// Deletes a message. Telegram refuses for old messages, so callers that only tidy up ignore
    /// the error; `MessageGone` means there is nothing left to do.
    pub async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<(), TelegramError> {
        self.call::<bool>(
            "deleteMessage",
            &serde_json::json!({"chat_id": chat_id, "message_id": message_id}),
        )
        .await
        .map(|_| ())
    }

    /// Copies a message into another chat without the «forwarded from» header.
    pub async fn copy_message(
        &self,
        chat_id: i64,
        from_chat_id: i64,
        message_id: i64,
    ) -> Result<MessageId, TelegramError> {
        self.call(
            "copyMessage",
            &serde_json::json!({
                "chat_id": chat_id, "from_chat_id": from_chat_id, "message_id": message_id
            }),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answer_callback_without_text_omits_text_and_alert() {
        let p = answer_callback_params("q1", None, false);
        assert_eq!(p, json!({"callback_query_id": "q1"}));
        assert!(p.get("text").is_none());
    }

    #[test]
    fn answer_callback_keeps_text_and_alert_when_present() {
        assert_eq!(
            answer_callback_params("q1", Some("hi"), true),
            json!({"callback_query_id": "q1", "text": "hi", "show_alert": true})
        );
        assert_eq!(
            answer_callback_params("q1", Some("hi"), false),
            json!({"callback_query_id": "q1", "text": "hi"})
        );
    }
}
