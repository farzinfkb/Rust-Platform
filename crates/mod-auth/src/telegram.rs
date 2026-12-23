//! Telegram sign-in through the bot. The telegram.org login widget is filtered in Iran,
//! so the flow is a deep link: `start` → the page shows a two-digit number and the user opens
//! `t.me/<bot>?start=<token>` → the bot asks which number the page shows → the user presses the
//! right one of three → the browser's `status` poll (bound by an HttpOnly
//! cookie) receives the session.
//! The webhook answers Telegram inline (method in the response body): no outbound call needed.
//!
//! Opening the link must not sign anyone in: a link is easily sent to somebody else, and the
//! browser that made it would get their account. So `/start` only claims the login for that
//! Telegram user, and its answer names the site and says what a button does. The buttons carry a
//! fresh one-time token that works only for the Telegram user who claimed the login, once, until the
//! login expires. Somebody who was sent a link sees no number: a wrong one, like «It was not me»,
//! ends the login. (A sender can still tell them the number, hence the warning. The asking device
//! is not named: the browser says what it is, so an attacker would choose that text.)
//!
//! Setup of the bot: this module handles two kinds of update, so `setWebhook` needs
//! `allowed_updates: ["message", "callback_query"]` (more is harmless, they are ignored). Telegram
//! remembers the list of an earlier call, so set it again when it did not have `callback_query`.
//! Without button presses nobody can sign in with Telegram: a login that was only opened with
//! `/start` stays `pending` and expires.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode, header},
    response::{AppendHeaders, IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, Query};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Auth, crypto, ratelimit, session};

/// Deletes the sign-ins the Telegram accounts of user `$1` have claimed. `value` is text, so only a
/// number is cast.
pub(crate) const FORGET_LOGINS: &str = "DELETE FROM auth.telegram_logins WHERE telegram_id IN (
    SELECT CASE WHEN value ~ '^[0-9]{1,18}$' THEN value::bigint END
      FROM auth.identities WHERE user_id = $1 AND kind = 'telegram')";

pub(crate) const BROWSER_COOKIE: &str = "tg_login";
const TTL_SECONDS: i64 = 300;
/// The browser cookie outlives the login, so that a page polling an expired one is told so (410)
/// instead of losing the cookie and getting a 404.
const COOKIE_SECONDS: i64 = TTL_SECONDS + 3600;

/// Bot settings; Telegram sign-in is off when absent. `Debug` hides the webhook secret.
#[derive(Clone)]
pub struct TelegramConfig {
    /// Bot username without `@`.
    pub bot_username: String,
    /// Value Telegram sends in `X-Telegram-Bot-Api-Secret-Token` (set with `setWebhook`).
    pub webhook_secret: String,
}

impl std::fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("bot_username", &self.bot_username)
            .finish_non_exhaustive()
    }
}

/// A started Telegram sign-in.
#[derive(Serialize, JsonSchema)]
pub struct TelegramStarted {
    /// Open this (new tab or the Telegram app); the user taps «Start» in the bot and then the
    /// button with `match_code`.
    pub deep_link: String,
    /// Two digits. **Show them next to the link**: the bot asks which number the page shows, and a
    /// wrong answer ends the sign-in.
    pub match_code: String,
    /// Pass to `GET /api/v1/auth/telegram/status`.
    pub token: String,
    /// Seconds left to confirm the sign-in in the bot.
    pub expires_in: i64,
}

/// Progress of a Telegram sign-in.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TelegramStatus {
    /// `pending` until the bot confirms; `done` once the session cookie is set (then load /me).
    pub status: String,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct StatusQuery {
    pub token: String,
}

fn token_hash(auth: &Auth, token: &str) -> Vec<u8> {
    crypto::keyed_hash(
        &auth.config().server_key,
        &[b"telegram-login", token.as_bytes()],
    )
}

fn confirm_hash(auth: &Auth, token: &str) -> Vec<u8> {
    crypto::keyed_hash(
        &auth.config().server_key,
        &[b"telegram-confirm", token.as_bytes()],
    )
}

fn expired() -> ApiError {
    ApiError::new(
        StatusCode::GONE,
        "telegram_login_expired",
        "Sign-in link expired",
    )
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "telegram_unavailable",
        "Telegram sign-in is not available",
    )
}

pub(crate) async fn start<S>(
    State(state): State<S>,
    headers: HeaderMap,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let Some(tg) = auth.sign_in_bot().cloned() else {
        return Err(unavailable());
    };
    ratelimit::hit_client(&auth, &headers, "tg-start", 3600, 30).await?;
    let token = crypto::new_token();
    let browser = crypto::new_token();
    let match_code = random_match_code();
    kit_db::sqlx::query(
        "INSERT INTO auth.telegram_logins (id, token_hash, browser_hash, expires_at, match_code)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(kit_db::new_id())
    .bind(token_hash(&auth, &token))
    .bind(crypto::sha256(browser.as_bytes()))
    .bind(Utc::now() + Duration::seconds(TTL_SECONDS))
    .bind(match_code)
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let body = TelegramStarted {
        deep_link: format!("https://t.me/{}?start={token}", tg.bot_username),
        match_code: match_code.to_string(),
        token,
        expires_in: TTL_SECONDS,
    };
    let cookie = session::set_cookie(&auth, BROWSER_COOKIE, &browser, COOKIE_SECONDS, true);
    Ok((AppendHeaders([(header::SET_COOKIE, cookie)]), Json(body)).into_response())
}

pub(crate) async fn status<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Query(q): Query<StatusQuery>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    if auth.sign_in_bot().is_none() {
        return Err(unavailable());
    }
    let browser = session::cookie(&headers, BROWSER_COOKIE).ok_or_else(ApiError::not_found)?;
    type Row = (
        Uuid,
        Vec<u8>,
        String,
        Option<i64>,
        Option<String>,
        DateTime<Utc>,
    );
    let row: Option<Row> = kit_db::sqlx::query_as(
        "SELECT id, browser_hash, status, telegram_id, display_name, expires_at
         FROM auth.telegram_logins WHERE token_hash = $1",
    )
    .bind(token_hash(&auth, &q.token))
    .fetch_optional(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let Some((id, browser_hash, status, telegram_id, name, expires_at)) = row else {
        return Err(ApiError::not_found());
    };
    // Only the browser that started the login may collect it.
    if !crypto::ct_eq(&crypto::sha256(browser.as_bytes()), &browser_hash) || status == "consumed" {
        return Err(ApiError::not_found());
    }
    // A confirmed login that nobody collected dies with its link as well.
    if expires_at <= Utc::now() {
        return Err(expired());
    }
    if status == "pending" {
        return Ok(Json(TelegramStatus {
            status: "pending".into(),
        })
        .into_response());
    }
    let Some(tid) = telegram_id.map(|t| t.to_string()) else {
        return Err(ApiError::internal());
    };
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    crate::account::lock_owner(&mut tx, "telegram", &tid).await?;
    // The row was read without a lock: of two polls only one takes it.
    let taken = kit_db::sqlx::query(
        "UPDATE auth.telegram_logins SET status = 'consumed'
          WHERE id = $1 AND status = 'confirmed' AND expires_at > now()",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(session::db_err)?
    .rows_affected();
    if taken == 0 {
        return Err(ApiError::not_found());
    }
    let user =
        crate::account::find_or_create_customer(&mut tx, "telegram", &tid, name.as_deref()).await?;
    let Some((user_id, _)) = user else {
        tx.commit().await.map_err(session::db_err)?;
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "account_blocked",
            "Account is not active",
        ));
    };
    let token = session::create(&mut tx, &auth, user_id, "customer", &headers).await?;
    tx.commit().await.map_err(session::db_err)?;
    let clear = session::set_cookie(&auth, BROWSER_COOKIE, "", 0, true);
    let [a, b] = session::session_cookies(&auth, &token, "customer").0;
    Ok((
        AppendHeaders([a, b, (header::SET_COOKIE, clear)]),
        Json(TelegramStatus {
            status: "done".into(),
        }),
    )
        .into_response())
}

/// Bot webhook. Authenticated by the secret header only (no cookies, CSRF-exempt path).
pub(crate) async fn webhook<S>(
    State(state): State<S>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let Some(tg) = auth.config().telegram.clone() else {
        return Err(ApiError::not_found());
    };
    let given = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // An empty secret would accept every request that has no header; `Auth::new` refuses it too.
    if tg.webhook_secret.is_empty()
        || !crypto::ct_eq(given.as_bytes(), tg.webhook_secret.as_bytes())
    {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "not_authenticated",
            "Bad webhook secret",
        ));
    }
    // Anything we do not understand is acknowledged (200) so Telegram does not retry it.
    let Ok(update) = serde_json::from_slice::<Value>(&body) else {
        return Ok(StatusCode::OK.into_response());
    };
    if update["callback_query"].is_object() {
        return confirm(&auth, &update["callback_query"]).await;
    }
    let msg = &update["message"];
    let (Some(chat_id), Some(from_id)) = (msg["chat"]["id"].as_i64(), msg["from"]["id"].as_i64())
    else {
        return Ok(StatusCode::OK.into_response());
    };
    // Groups, channels and bots are ignored.
    if msg["chat"]["type"].as_str() != Some("private")
        || msg["from"]["is_bot"].as_bool() == Some(true)
    {
        return Ok(StatusCode::OK.into_response());
    }
    let support = auth.0.support.clone();
    let Some(text) = msg["text"].as_str() else {
        // Photos, files and the like: with support on the sender is told what works.
        return Ok(match support {
            Some(_) => reply(chat_id, texts(lang_of(msg)).text_only),
            None => StatusCode::OK.into_response(),
        });
    };
    let login_token = text
        .strip_prefix("/start ")
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let signs_in = auth.sign_in_bot().is_some();
    match (login_token, support) {
        (Some(token), _) if signs_in => claim(&auth, msg, chat_id, from_id, token).await,
        // Without sign-in the text behind `/start ` is the payload of some other link to the bot.
        (payload, Some(support)) => {
            let text = if payload.is_some() { "/start" } else { text };
            support_message(&auth, &support, &update, chat_id, from_id, text).await
        }
        (_, None) if signs_in => Ok(reply(chat_id, texts(lang_of(msg)).sign_in_hint)),
        (_, None) => Ok(StatusCode::OK.into_response()),
    }
}

/// Callback data of the buttons: this, the one-time token, `:` and the number of the button or
/// [`NOT_ME`] (Telegram allows 64 bytes; this is 52).
const CONFIRM_PREFIX: &str = "login:";
const NOT_ME: &str = "no";

/// A number from 10 to 99, evenly spread.
fn random_match_code() -> i16 {
    loop {
        let b = crypto::random_bytes::<1>()[0];
        if b < 180 {
            return 10 + i16::from(b % 90);
        }
    }
}

/// `right` and two other numbers, in ascending order (which says nothing about the right one).
fn choices(right: i16) -> [i16; 3] {
    let mut all = [right; 3];
    while all[1] == right {
        all[1] = random_match_code();
    }
    while all[2] == right || all[2] == all[1] {
        all[2] = random_match_code();
    }
    all.sort_unstable();
    all
}

/// `/start <token>`: binds the waiting login to the sender and asks which number the page shows.
/// The same sender may open the link again (new buttons replace the old ones); nobody else can.
async fn claim(
    auth: &Auth,
    msg: &Value,
    chat_id: i64,
    from_id: i64,
    token: &str,
) -> Result<Response, ApiError> {
    let name = ["first_name", "last_name"]
        .into_iter()
        .filter_map(|k| msg["from"][k].as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let button = crypto::new_token();
    // A login without a number was started by an older version; its page cannot show one.
    let match_code: Option<i16> = kit_db::sqlx::query_scalar(
        "UPDATE auth.telegram_logins SET telegram_id = $2, display_name = $3, confirm_hash = $4
         WHERE token_hash = $1 AND status = 'pending' AND expires_at > now()
           AND (telegram_id IS NULL OR telegram_id = $2) AND match_code IS NOT NULL
         RETURNING match_code",
    )
    .bind(token_hash(auth, token))
    .bind(from_id)
    .bind(crate::me::provider_name(&name))
    .bind(confirm_hash(auth, &button))
    .fetch_optional(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let t = texts(lang_of(msg));
    let Some(match_code) = match_code else {
        return Ok(reply(chat_id, t.login_expired));
    };
    let key = |text: &str, answer: &str| json!({"text": text, "callback_data": format!("{CONFIRM_PREFIX}{button}:{answer}")});
    let numbers = choices(match_code).map(|n| key(&n.to_string(), &n.to_string()));
    let text = t.login_ask.replace("{site}", &auth.config().branding.name);
    Ok(Json(json!({
        "method": "sendMessage",
        "chat_id": chat_id,
        "text": text,
        "reply_markup": {"inline_keyboard": [numbers, [key(t.login_not_me, NOT_ME)]]},
    }))
    .into_response())
}

/// A press of one of the buttons. Their token is single use and works for the Telegram user who
/// claimed the login only: the right number confirms, any other answer ends the login. Buttons that
/// are not ours are acknowledged and ignored.
async fn confirm(auth: &Auth, query: &Value) -> Result<Response, ApiError> {
    let ignored = || Ok(StatusCode::OK.into_response());
    let (Some(from_id), Some((button, answer))) = (
        query["from"]["id"].as_i64(),
        query["data"]
            .as_str()
            .and_then(|d| d.strip_prefix(CONFIRM_PREFIX))
            .and_then(|d| d.split_once(':')),
    ) else {
        return ignored();
    };
    // `NULL` for «not me» and anything else that is no number.
    let number: Option<i16> = answer.parse().ok();
    let right: Option<bool> = kit_db::sqlx::query_scalar(
        "UPDATE auth.telegram_logins
            SET confirm_hash = CASE WHEN match_code = $3 THEN confirm_hash END,
                status = CASE WHEN match_code = $3 THEN 'confirmed' ELSE status END,
                confirmed_at = CASE WHEN match_code = $3 THEN now() END,
                expires_at = CASE WHEN match_code = $3 THEN expires_at ELSE now() END
          WHERE confirm_hash = $1 AND telegram_id = $2 AND status = 'pending' AND expires_at > now()
          RETURNING status = 'confirmed'",
    )
    .bind(confirm_hash(auth, button))
    .bind(from_id)
    .bind(number)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let right = match right {
        Some(right) => Some(right),
        // Telegram repeats an update whose answer it did not get.
        None => kit_db::sqlx::query_scalar(
            "SELECT true FROM auth.telegram_logins
              WHERE confirm_hash = $1 AND telegram_id = $2 AND status IN ('confirmed', 'consumed')",
        )
        .bind(confirm_hash(auth, button))
        .bind(from_id)
        .fetch_optional(auth.db().pool())
        .await
        .map_err(session::db_err)?,
    };
    let t = texts(lang_of(query));
    let text = match right {
        Some(true) => t.login_done,
        Some(false) => t.login_refused,
        None => t.login_expired,
    };
    // Editing the message also removes the button. Telegram leaves the message out when it is too
    // old to edit; a notification is all that can be shown then.
    let message = &query["message"];
    if let (Some(chat), Some(id)) = (
        message["chat"]["id"].as_i64(),
        message["message_id"].as_i64(),
    ) {
        return Ok(Json(json!({
            "method": "editMessageText", "chat_id": chat, "message_id": id, "text": text,
        }))
        .into_response());
    }
    let Some(query_id) = query["id"].as_str() else {
        return ignored();
    };
    Ok(Json(json!({
        "method": "answerCallbackQuery", "callback_query_id": query_id, "text": text,
    }))
    .into_response())
}

/// The ticket module behind the bot.
#[derive(Clone)]
pub(crate) struct SupportHook {
    pub port: std::sync::Arc<dyn ports::support::SupportChannelPort>,
    /// Where a customer signs in with Telegram (shown to unlinked senders).
    pub login_url: Option<String>,
}

/// A private text message that is not a sign-in: the support conversation. The bot answers with a
/// ticket number and nothing else (no account or order data), and the answer never repeats the text.
async fn support_message(
    auth: &Auth,
    support: &SupportHook,
    update: &Value,
    chat_id: i64,
    from_id: i64,
    text: &str,
) -> Result<Response, ApiError> {
    use ports::support::{TelegramInbound, TelegramSupportOutcome as O};
    let t = texts(lang_of(&update["message"]));
    let trimmed = text.trim();
    if trimmed == "/start" || trimmed == "/help" {
        return Ok(reply(chat_id, t.intro));
    }
    let Some(update_id) = update["update_id"].as_i64() else {
        return Ok(StatusCode::OK.into_response());
    };
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let outcome = support
        .port
        .telegram_message(
            &mut tx,
            TelegramInbound {
                update_id,
                chat_id,
                telegram_user_id: from_id,
                text: text.to_owned(),
            },
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "telegram support failed");
            ApiError::internal()
        })?;
    tx.commit().await.map_err(session::db_err)?;
    Ok(match outcome {
        // A replay: Telegram already got its answer the first time.
        O::Duplicate | O::Empty => StatusCode::OK.into_response(),
        O::RateLimited => reply(chat_id, t.rate_limited),
        O::TooLong => reply(chat_id, t.too_long),
        O::Appended { number, .. } => reply(chat_id, &t.appended.replace("{n}", &number)),
        O::Opened { number, verified } => {
            let mut out = t.opened.replace("{n}", &number);
            if !verified && let Some(url) = &support.login_url {
                out.push_str("\n\n");
                out.push_str(&t.link.replace("{url}", url));
            }
            reply(chat_id, &out)
        }
    })
}

/// Bot texts in the three site languages; the sender's Telegram language picks one (default fa).
struct Texts {
    sign_in_hint: &'static str,
    /// `{site}` is the site's name.
    login_ask: &'static str,
    login_not_me: &'static str,
    login_done: &'static str,
    login_refused: &'static str,
    login_expired: &'static str,
    intro: &'static str,
    opened: &'static str,
    appended: &'static str,
    link: &'static str,
    rate_limited: &'static str,
    too_long: &'static str,
    text_only: &'static str,
}

const FA: Texts = Texts {
    sign_in_hint: "برای ورود، از دکمهٔ «ورود با تلگرام» در سایت شروع کنید.",
    login_ask: "درخواست ورود به حساب شما در {site}.\n\n⚠️ فقط اگر همین حالا خودتان در سایت روی «ورود با تلگرام» زده‌اید ادامه دهید: عددی را که همان صفحه نشان می‌دهد انتخاب کنید. اگر این لینک یا عدد را کس دیگری برایتان فرستاده، تأیید نکنید؛ با تأیید شما او وارد حسابتان می‌شود.",
    login_not_me: "من نبودم",
    login_refused: "ورود لغو شد و کسی وارد حساب شما نشد. اگر خودتان بودید، دوباره از سایت شروع کنید.",
    login_done: "ورود تأیید شد ✅ به سایت برگردید.",
    login_expired: "این لینک ورود منقضی یا استفاده شده است؛ دوباره از سایت شروع کنید.",
    intro: "پیام خود را به‌صورت متن همین‌جا بفرستید تا برای شما تیکت پشتیبانی باز شود.",
    opened: "تیکت {n} باز شد. پاسخ پشتیبانی همین‌جا برایتان ارسال می‌شود.",
    appended: "پیام شما به تیکت {n} اضافه شد.",
    link: "برای اتصال حساب کاربری، از این صفحه با تلگرام وارد شوید: {url}",
    rate_limited: "پیام‌های زیادی فرستاده‌اید؛ لطفاً چند دقیقه بعد دوباره امتحان کنید.",
    too_long: "پیام خیلی طولانی است؛ آن را کوتاه‌تر بفرستید (حداکثر ۴۰۰۰ نویسه).",
    text_only: "فقط پیام متنی پذیرفته می‌شود؛ متن بفرستید یا از سایت استفاده کنید.",
};

const AR: Texts = Texts {
    sign_in_hint: "لتسجيل الدخول، ابدأ من زر «الدخول عبر تيليجرام» في الموقع.",
    login_ask: "طلب تسجيل دخول إلى حسابك في {site}.\n\n⚠️ تابع فقط إذا ضغطت بنفسك الآن على «الدخول عبر تيليجرام» في الموقع: اختر الرقم الذي تعرضه تلك الصفحة. إذا أرسل لك شخص آخر هذا الرابط أو الرقم فلا تؤكد؛ فبتأكيدك سيدخل هو إلى حسابك.",
    login_not_me: "لم أكن أنا",
    login_refused: "أُلغي تسجيل الدخول ولم يدخل أحد إلى حسابك. إن كنت أنت، فابدأ من الموقع مرة أخرى.",
    login_done: "تم تأكيد الدخول ✅ عد إلى الموقع.",
    login_expired: "رابط الدخول هذا منتهٍ أو مستخدم؛ ابدأ من الموقع مرة أخرى.",
    intro: "أرسل رسالتك هنا كنص ليتم فتح تذكرة دعم لك.",
    opened: "تم فتح التذكرة {n}. سيصلك رد الدعم هنا.",
    appended: "تمت إضافة رسالتك إلى التذكرة {n}.",
    link: "لربط حسابك، سجّل الدخول عبر تيليجرام من هذه الصفحة: {url}",
    rate_limited: "أرسلت رسائل كثيرة؛ يرجى المحاولة بعد بضع دقائق.",
    too_long: "الرسالة طويلة جداً؛ أرسلها أقصر (4000 حرف كحد أقصى).",
    text_only: "تُقبل الرسائل النصية فقط؛ أرسل نصاً أو استخدم الموقع.",
};

const EN: Texts = Texts {
    sign_in_hint: "To sign in, start from the «Sign in with Telegram» button on the site.",
    login_ask: "Request to sign in to your account at {site}.\n\n⚠️ Go on only if you have just pressed «Sign in with Telegram» on the site yourself: choose the number that page shows. If someone else sent you this link or the number, do not confirm: they would get into your account.",
    login_not_me: "It was not me",
    login_refused: "The sign-in was cancelled and nobody got into your account. If it was you, start again from the site.",
    login_done: "Sign-in confirmed ✅ Go back to the site.",
    login_expired: "This sign-in link has expired or was used; start again from the site.",
    intro: "Send your message here as text and we will open a support ticket for you.",
    opened: "Ticket {n} opened. Our reply will arrive here.",
    appended: "Your message was added to ticket {n}.",
    link: "To link your account, sign in with Telegram on this page: {url}",
    rate_limited: "You have sent many messages; please try again in a few minutes.",
    too_long: "That message is too long; please shorten it (4000 characters at most).",
    text_only: "Only text messages are accepted; send text or use the site.",
};

/// Language of the sender of a message or a button press.
fn lang_of(msg: &Value) -> &'static str {
    match msg["from"]["language_code"].as_str().unwrap_or("") {
        l if l.starts_with("en") => "en",
        l if l.starts_with("ar") => "ar",
        _ => "fa",
    }
}

fn texts(lang: &str) -> &'static Texts {
    match lang {
        "en" => &EN,
        "ar" => &AR,
        _ => &FA,
    }
}

fn reply(chat_id: i64, text: &str) -> Response {
    Json(json!({"method": "sendMessage", "chat_id": chat_id, "text": text})).into_response()
}

pub(crate) fn started_example() -> Value {
    json!({"deep_link": "https://t.me/example_bot?start=Xk3v9QeJ8mZb1tYw0LrS2nPa7HcFdUgE4iOoKqRsTuV", "match_code": "47", "token": "Xk3v9QeJ8mZb1tYw0LrS2nPa7HcFdUgE4iOoKqRsTuV", "expires_in": 300})
}

pub(crate) fn status_example() -> Value {
    json!({"status": "pending"})
}

pub(crate) fn webhook_example() -> Value {
    json!({"method": "editMessageText", "chat_id": 123456789, "message_id": 42, "text": FA.login_done})
}

#[cfg(test)]
mod tests {
    use super::{choices, random_match_code};

    #[test]
    fn the_bot_offers_three_different_two_digit_numbers() {
        for _ in 0..2_000 {
            let right = random_match_code();
            let all = choices(right);
            assert!(all.contains(&right));
            assert!(all[0] < all[1] && all[1] < all[2], "{all:?}");
            assert!(all.iter().all(|n| (10..=99).contains(n)), "{all:?}");
        }
    }
}
