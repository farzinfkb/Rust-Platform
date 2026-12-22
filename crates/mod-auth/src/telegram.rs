//! Telegram sign-in through the bot (AUTH-06). The telegram.org login widget is filtered in Iran,
//! so the flow is a deep link: `start` → user opens `t.me/<bot>?start=<token>` → bot webhook
//! confirms → the browser's `status` poll (bound by an HttpOnly cookie) receives the session.
//! The webhook answers Telegram inline (method in the response body): no outbound call needed.

use axum::{
    Json,
    extract::{FromRef, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{AppendHeaders, IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Auth, crypto, ratelimit, session};

pub const BROWSER_COOKIE: &str = "tg_login";
const TTL_SECONDS: i64 = 300;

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

#[derive(Serialize, JsonSchema)]
pub struct TelegramStarted {
    /// Open this (new tab or the Telegram app); the user taps «Start» in the bot.
    pub deep_link: String,
    /// Pass to `GET /api/v1/auth/telegram/status`.
    pub token: String,
    pub expires_in: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TelegramStatus {
    /// `pending` until the bot confirms; `done` once the session cookie is set (then load /me).
    pub status: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct StatusQuery {
    pub token: String,
}

fn token_hash(auth: &Auth, token: &str) -> Vec<u8> {
    crypto::keyed_hash(
        &auth.config().server_key,
        &[b"telegram-login", token.as_bytes()],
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
    let Some(tg) = auth.config().telegram.clone() else {
        return Err(unavailable());
    };
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(auth.db(), &format!("tg-start-ip:{ip}"), 3600, 30).await?;
    let token = crypto::new_token();
    let browser = crypto::new_token();
    kit_db::sqlx::query(
        "INSERT INTO auth.telegram_logins (id, token_hash, browser_hash, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(kit_db::new_id())
    .bind(token_hash(&auth, &token))
    .bind(crypto::sha256(browser.as_bytes()))
    .bind(Utc::now() + Duration::seconds(TTL_SECONDS))
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let body = TelegramStarted {
        deep_link: format!("https://t.me/{}?start={token}", tg.bot_username),
        token,
        expires_in: TTL_SECONDS,
    };
    let cookie = session::set_cookie(&auth, BROWSER_COOKIE, &browser, TTL_SECONDS, true);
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
    if auth.config().telegram.is_none() {
        return Err(unavailable());
    }
    let browser = session::cookie(&headers, BROWSER_COOKIE).ok_or_else(ApiError::not_found)?;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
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
         FROM auth.telegram_logins WHERE token_hash = $1 FOR UPDATE",
    )
    .bind(token_hash(&auth, &q.token))
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    let Some((id, browser_hash, status, telegram_id, name, expires_at)) = row else {
        return Err(ApiError::not_found());
    };
    // Only the browser that started the login may collect it.
    if !crypto::ct_eq(&crypto::sha256(browser.as_bytes()), &browser_hash) || status == "consumed" {
        return Err(ApiError::not_found());
    }
    if status == "pending" {
        if expires_at <= Utc::now() {
            return Err(ApiError::new(
                StatusCode::GONE,
                "telegram_login_expired",
                "Sign-in link expired",
            ));
        }
        return Ok(Json(TelegramStatus {
            status: "pending".into(),
        })
        .into_response());
    }
    let Some(tid) = telegram_id else {
        return Err(ApiError::internal());
    };
    kit_db::sqlx::query("UPDATE auth.telegram_logins SET status = 'consumed' WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    let user = crate::account::find_or_create_customer(
        &mut tx,
        "telegram",
        &tid.to_string(),
        name.as_deref(),
    )
    .await?;
    let Some(user_id) = user else {
        tx.commit().await.map_err(session::db_err)?;
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "account_blocked",
            "Account is not active",
        ));
    };
    tx.commit().await.map_err(session::db_err)?;
    let token = session::create(&auth, user_id, "customer", &headers).await?;
    let clear = session::set_cookie(&auth, BROWSER_COOKIE, "", 0, true);
    let [a, b] = session::session_cookies(&auth, &token).0;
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
    let Some(token) = login_token else {
        let Some(support) = support else {
            return Ok(reply(
                chat_id,
                "برای ورود، از دکمهٔ «ورود با تلگرام» در سایت شروع کنید.",
            ));
        };
        return support_message(&auth, &support, &update, chat_id, from_id, text).await;
    };
    let name = [
        msg["from"]["first_name"].as_str(),
        msg["from"]["last_name"].as_str(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let updated = kit_db::sqlx::query(
        "UPDATE auth.telegram_logins SET status = 'confirmed', telegram_id = $2, display_name = $3, confirmed_at = now()
         WHERE token_hash = $1 AND status = 'pending' AND expires_at > now()",
    )
    .bind(token_hash(&auth, token))
    .bind(from_id)
    .bind(Some(name).filter(|n| !n.is_empty()))
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?
    .rows_affected();
    let text = if updated == 1 {
        "ورود تأیید شد ✅ به سایت برگردید."
    } else {
        "این لینک ورود منقضی یا استفاده شده است؛ دوباره از سایت شروع کنید."
    };
    Ok(reply(chat_id, text))
}

/// The ticket module behind the bot (decisions §115).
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
    intro: &'static str,
    opened: &'static str,
    appended: &'static str,
    link: &'static str,
    rate_limited: &'static str,
    too_long: &'static str,
    text_only: &'static str,
}

const FA: Texts = Texts {
    intro: "پیام خود را به‌صورت متن همین‌جا بفرستید تا برای شما تیکت پشتیبانی باز شود.",
    opened: "تیکت {n} باز شد. پاسخ پشتیبانی همین‌جا برایتان ارسال می‌شود.",
    appended: "پیام شما به تیکت {n} اضافه شد.",
    link: "برای اتصال حساب کاربری، از این صفحه با تلگرام وارد شوید: {url}",
    rate_limited: "پیام‌های زیادی فرستاده‌اید؛ لطفاً چند دقیقه بعد دوباره امتحان کنید.",
    too_long: "پیام خیلی طولانی است؛ آن را کوتاه‌تر بفرستید (حداکثر ۴۰۰۰ نویسه).",
    text_only: "فقط پیام متنی پذیرفته می‌شود؛ متن بفرستید یا از سایت استفاده کنید.",
};

const AR: Texts = Texts {
    intro: "أرسل رسالتك هنا كنص ليتم فتح تذكرة دعم لك.",
    opened: "تم فتح التذكرة {n}. سيصلك رد الدعم هنا.",
    appended: "تمت إضافة رسالتك إلى التذكرة {n}.",
    link: "لربط حسابك، سجّل الدخول عبر تيليجرام من هذه الصفحة: {url}",
    rate_limited: "أرسلت رسائل كثيرة؛ يرجى المحاولة بعد بضع دقائق.",
    too_long: "الرسالة طويلة جداً؛ أرسلها أقصر (4000 حرف كحد أقصى).",
    text_only: "تُقبل الرسائل النصية فقط؛ أرسل نصاً أو استخدم الموقع.",
};

const EN: Texts = Texts {
    intro: "Send your message here as text and we will open a support ticket for you.",
    opened: "Ticket {n} opened. Our reply will arrive here.",
    appended: "Your message was added to ticket {n}.",
    link: "To link your account, sign in with Telegram on this page: {url}",
    rate_limited: "You have sent many messages; please try again in a few minutes.",
    too_long: "That message is too long; please shorten it (4000 characters at most).",
    text_only: "Only text messages are accepted; send text or use the site.",
};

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
    json!({"deep_link": "https://t.me/example_bot?start=Xk3v9QeJ8mZb1tYw0LrS2nPa7HcFdUgE4iOoKqRsTuV", "token": "Xk3v9QeJ8mZb1tYw0LrS2nPa7HcFdUgE4iOoKqRsTuV", "expires_in": 300})
}

pub(crate) fn status_example() -> Value {
    json!({"status": "pending"})
}

pub(crate) fn webhook_example() -> Value {
    json!({"method": "sendMessage", "chat_id": 123456789, "text": "ورود تأیید شد ✅ به سایت برگردید."})
}
