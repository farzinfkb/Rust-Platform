//! `/me` and `/public/config`.

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use kit_db::Uuid;
use kit_http::ApiError;
use serde_json::{Value, json};

use crate::{
    Auth, AuthPublic, Counters, Identifier, Me, MeUser, ProfilePatch, PublicConfig, crypto, session,
};

const LOCALES: &[&str] = &["fa", "en", "ar"];
const NAME_MAX_CHARS: usize = 64;
/// Media purpose of a profile picture (public, any signed-in user may upload one).
const AVATAR_PURPOSE: &str = "avatar";
/// Job kind: retire an avatar upload the user replaced or removed. Payload `{user_id, media_id}`.
/// Run it with [`Auth::retire_replaced_avatar`].
pub const AVATAR_RETIRE_JOB: &str = "auth.avatar_retire";
/// How long a replaced avatar stays readable, so caches and open pages keep working.
const AVATAR_RETIRE_GRACE_SECS: u64 = 24 * 3600;

impl Auth {
    /// [`AVATAR_RETIRE_JOB`]: retires the upload `media_id` through the media port, unless it is
    /// the user's current avatar again (set back during the grace period). The port only touches
    /// an `avatar` upload owned by `user`, so the job can never retire anything else. Returns
    /// whether a live upload was retired; replays and a missing port are no-ops.
    pub async fn retire_replaced_avatar(
        &self,
        user: Uuid,
        media_id: Uuid,
    ) -> Result<bool, ApiError> {
        let Some(media) = self.0.media.as_deref() else {
            return Ok(false);
        };
        let mut tx = self.db().pool().begin().await.map_err(session::db_err)?;
        // Lock the row so a concurrent `PATCH /me` cannot re-select it while we retire it.
        let current: Option<Option<Uuid>> = kit_db::sqlx::query_scalar(
            "SELECT avatar_media_id FROM auth.users WHERE id = $1 FOR UPDATE",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(session::db_err)?;
        if current == Some(Some(media_id)) {
            return Ok(false);
        }
        let retired = media
            .retire_owned(&mut tx, user, AVATAR_PURPOSE, media_id)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "avatar retire failed");
                ApiError::internal()
            })?;
        tx.commit().await.map_err(session::db_err)?;
        Ok(retired)
    }
}

fn avatar_invalid() -> ApiError {
    ApiError::validation().field("avatar_media_id", "field_invalid")
}

/// Public URLs of the given avatar ids; empty when storage is off or the lookup fails (a
/// profile still shows without its picture).
pub(crate) async fn avatar_urls(
    auth: &Auth,
    ids: &[Uuid],
) -> std::collections::HashMap<Uuid, String> {
    let Some(media) = auth.0.media.as_deref() else {
        return Default::default();
    };
    if ids.is_empty() {
        return Default::default();
    }
    let mut conn = match auth.db().pool().acquire().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %kit_db::Redacted(&e), "avatar lookup: no connection");
            return Default::default();
        }
    };
    media.public_urls(&mut conn, ids).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "avatar url lookup failed");
        Default::default()
    })
}

/// Characters that never belong in a name: controls, everything that changes the direction of the text
/// (a name could spoof another in staff screens), and what shows as nothing. The zero-width non-joiner
/// and joiner stay: Persian names and emoji need them.
pub(crate) fn unwanted_in_name(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{AD}' | '\u{61C}' | '\u{115F}' | '\u{1160}' | '\u{180E}' | '\u{200B}'
            | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
            | '\u{17B4}' | '\u{17B5}' | '\u{2800}' | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}'
            | '\u{E0000}'..='\u{E007F}')
}

/// Whether nothing of `name` can be seen: it is empty or has only joiners and variation selectors, which
/// change the character before them (emoji need them).
pub(crate) fn is_blank(name: &str) -> bool {
    name.chars().all(|c| {
        c.is_whitespace()
            || matches!(c, '\u{34F}' | '\u{200C}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}'
            | '\u{E0100}'..='\u{E01EF}')
    })
}

/// The name a sign-in provider gives for a new account: unwanted characters dropped, trimmed, cut
/// to 64 characters. `None` when nothing is left.
pub(crate) fn provider_name(raw: &str) -> Option<String> {
    let s: String = raw.chars().filter(|c| !unwanted_in_name(*c)).collect();
    let s: String = s.trim().chars().take(NAME_MAX_CHARS).collect();
    (!is_blank(&s)).then_some(s)
}

/// Trimmed display name: 1..=64 characters, none of them [`unwanted_in_name`].
fn clean_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    let n = name.chars().count();
    if is_blank(name) {
        return Err(ApiError::validation().field("display_name", "field_required"));
    }
    if n > NAME_MAX_CHARS {
        return Err(ApiError::validation().field("display_name", "field_too_long"));
    }
    if name.chars().any(unwanted_in_name) {
        return Err(ApiError::validation().field("display_name", "field_invalid"));
    }
    Ok(name.to_owned())
}

/// `PATCH /me`: display name, locale and avatar only (an allow-list: unknown fields are 422 through
/// `deny_unknown_fields`). Needs a cookie session; an API token has none.
pub(crate) async fn update_me<S>(
    State(state): State<S>,
    req: axum::extract::Request,
) -> Result<Json<Me>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::extract::FromRequest;
    let auth = Auth::from_ref(&state);
    let info = req
        .extensions()
        .get::<session::SessionInfo>()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })?;
    let kit_http::JsonBody(patch) =
        kit_http::JsonBody::<ProfilePatch>::from_request(req, &()).await?;
    let name = patch.display_name.as_deref().map(clean_name).transpose()?;
    let locale = match patch.locale.as_deref() {
        Some(l) if LOCALES.contains(&l) => Some(l.to_owned()),
        Some(_) => return Err(ApiError::validation().field("locale", "field_invalid")),
        None => None,
    };
    // `Some(None)` clears the avatar, `Some(Some(id))` sets a checked one, `None` keeps it.
    let avatar: Option<Option<Uuid>> = match &patch.avatar_media_id {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => Some(Some(raw.parse::<Uuid>().map_err(|_| avatar_invalid())?)),
    };
    if name.is_some() || locale.is_some() || avatar.is_some() {
        let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
        // An erasure may have ended this account since the session layer looked: nothing personal may
        // be written back onto it.
        session::lock_open(&auth, &mut tx, info.user_id, info.id).await?;
        // The avatar being replaced or removed; the lock above serialises two concurrent changes.
        let old_avatar: Option<Uuid> = if avatar.is_some() {
            kit_db::sqlx::query_scalar("SELECT avatar_media_id FROM auth.users WHERE id = $1")
                .bind(info.user_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(session::db_err)?
                .flatten()
        } else {
            None
        };
        if let Some(Some(id)) = avatar {
            // Same answer for every refusal: whether someone else's upload exists must not show.
            let media = auth.0.media.as_deref().ok_or_else(|| {
                ApiError::new(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "media_unavailable",
                    "Media storage is not available",
                )
            })?;
            let ok = media
                .attachable(&mut tx, info.user_id, AVATAR_PURPOSE, &[id])
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "avatar lookup failed");
                    ApiError::internal()
                })?;
            if ok != [id] {
                return Err(avatar_invalid());
            }
        }
        kit_db::sqlx::query(
            "UPDATE auth.users SET display_name = COALESCE($2, display_name),
                    locale = COALESCE($3, locale),
                    avatar_media_id = CASE WHEN $4 THEN $5 ELSE avatar_media_id END,
                    updated_at = now()
             WHERE id = $1",
        )
        .bind(info.user_id)
        .bind(name)
        .bind(locale)
        .bind(avatar.is_some())
        .bind(avatar.flatten())
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
        // Outbox, same transaction: retire the previous upload after the grace period (a no-op
        // then if it is the avatar again). Setting the same id keeps it, so nothing is queued.
        if let (Some(old), Some(new)) = (old_avatar, avatar)
            && new != Some(old)
            && auth.0.media.is_some()
        {
            kit_jobs::enqueue(
                &mut *tx,
                kit_jobs::Job::new(
                    AVATAR_RETIRE_JOB,
                    json!({"user_id": info.user_id, "media_id": old}),
                )
                .delay(std::time::Duration::from_secs(AVATAR_RETIRE_GRACE_SECS)),
            )
            .await
            .map_err(session::db_err)?;
        }
        tx.commit().await.map_err(session::db_err)?;
    }
    Ok(Json(build_me(&auth, info.user_id, &info.kind).await?))
}

async fn build_me(auth: &Auth, user_id: Uuid, kind: &str) -> Result<Me, ApiError> {
    let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
    let me = read(auth, &mut conn, user_id, kind).await?;
    drop(conn);
    Ok(me.with_avatar(auth).await)
}

/// [`Me`] without its picture, which may be missing.
pub(crate) struct PlainMe {
    me: Me,
    avatar_id: Option<Uuid>,
}

impl PlainMe {
    /// Looks the picture up on a connection of its own; cannot fail (see [`avatar_urls`]).
    pub(crate) async fn with_avatar(self, auth: &Auth) -> Me {
        let mut me = self.me;
        // The id is shown only together with a live URL (deleted or storage off: both null).
        if let Some(id) = self.avatar_id
            && let Some(url) = avatar_urls(auth, &[id]).await.remove(&id)
        {
            me.user.avatar_media_id = Some(id.to_string());
            me.user.avatar = Some(url);
        }
        me
    }
}

/// Reads the account for [`Me`] on the caller's connection. A sign-in does it before it commits: an
/// answer that cannot be built must not use up the code.
pub(crate) async fn read(
    auth: &Auth,
    conn: &mut kit_db::sqlx::PgConnection,
    user_id: Uuid,
    kind: &str,
) -> Result<PlainMe, ApiError> {
    let (display_name, locale, avatar_id): (Option<String>, Option<String>, Option<Uuid>) =
        kit_db::sqlx::query_as(
            "SELECT display_name, locale, avatar_media_id FROM auth.users WHERE id = $1",
        )
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(session::db_err)?;
    let ids: Vec<(String, String)> = kit_db::sqlx::query_as(
        "SELECT kind, value FROM auth.identities WHERE user_id = $1 AND verified_at IS NOT NULL ORDER BY created_at",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let find = |k: &str| {
        ids.iter()
            .find(|(kind, _)| kind == k)
            .map(|(_, v)| v.clone())
    };
    let (email, phone) = (find("email"), find("phone"));
    let fallback = phone
        .clone()
        .map(Identifier::Phone)
        .or_else(|| email.clone().map(Identifier::Email))
        .map(|i| i.masked())
        .unwrap_or_default();
    let (roles, perms) = session::permissions_in(auth, conn, user_id, kind).await?;
    let cfg = auth.config();
    let me = Me {
        user: MeUser {
            id: user_id.to_string(),
            name: display_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(fallback),
            email,
            phone: phone.map(|p| format!("0{}", p.trim_start_matches("+98"))),
            avatar_media_id: None,
            avatar: None,
            locale,
        },
        roles,
        permissions: perms.into_iter().collect(),
        features: cfg.features.clone(),
        app: cfg.app.clone(),
        branding: cfg.branding.clone(),
        counters: Counters::default(),
        session_kind: kind.to_owned(),
    };
    Ok(PlainMe { me, avatar_id })
}

pub(crate) async fn get_me<S>(
    State(state): State<S>,
    req: axum::extract::Request,
) -> Result<Json<Me>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let info = req
        .extensions()
        .get::<session::SessionInfo>()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })?;
    Ok(Json(build_me(&auth, info.user_id, &info.kind).await?))
}

pub(crate) async fn public_config<S>(State(state): State<S>, headers: HeaderMap) -> Response
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let cfg = auth.config();
    let body = Json(PublicConfig {
        app: cfg.app.clone(),
        branding: cfg.branding.clone(),
        locales: cfg.locales.clone(),
        auth: AuthPublic {
            otp_channels: cfg.otp_channels.clone(),
            telegram: auth.sign_in_bot().is_some(),
            google: auth.0.google.is_some(),
        },
    });
    if session::cookie(&headers, session::CSRF_COOKIE).is_some() {
        let cache = HeaderValue::from_static("public, max-age=300");
        (
            [
                (header::CACHE_CONTROL, cache),
                (header::VARY, HeaderValue::from_static("Cookie")),
            ],
            body,
        )
            .into_response()
    } else {
        let c = session::set_cookie(
            &auth,
            session::CSRF_COOKIE,
            &crypto::new_token(),
            365 * 86_400,
            false,
        );
        (
            [
                (header::SET_COOKIE, c),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                ),
            ],
            body,
        )
            .into_response()
    }
}

pub(crate) fn me_example() -> Value {
    json!({
        "user": {"id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11", "name": "0912***4567", "email": null,
                 "phone": "09121234567", "avatar": null, "avatar_media_id": null, "locale": "fa"},
        "roles": ["customer"],
        "permissions": [],
        "features": {"guest_cart": true, "crypto_topup": false},
        "app": {"name": "Example App", "version": "1.0.0"},
        "branding": {"name": "Example App", "logo": null},
        "counters": {"notifications": 0, "tickets": 0},
        "session_kind": "customer"
    })
}

pub(crate) fn public_config_example() -> Value {
    json!({
        "app": {"name": "Example App", "version": "1.0.0"},
        "branding": {"name": "Example App", "logo": null},
        "locales": ["fa", "ar", "en"],
        "auth": {"otp_channels": ["email", "sms"], "telegram": false, "google": false}
    })
}
