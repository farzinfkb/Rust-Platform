//! The caller's own sessions: list them, end one, or end all the others.
//!
//! Every query is scoped to the caller's user id; another user's session id answers 404.

use axum::{
    Json,
    extract::{FromRef, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, Path};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Auth,
    session::{self, SessionInfo, db_err},
};

/// One signed-in device.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SessionView {
    /// Id of the session, used to sign that device out.
    pub id: Uuid,
    /// `customer` or `staff`.
    pub kind: String,
    /// A short label from the browser's user agent, e.g. `Chrome · Android`.
    pub device: String,
    /// The `User-Agent` sent at sign-in, cut to 300 characters; `null` when none was sent.
    pub user_agent: Option<String>,
    /// When the device signed in.
    pub created_at: DateTime<Utc>,
    /// Last activity, updated at most every 5 minutes.
    pub last_seen_at: DateTime<Utc>,
    /// The session this request came from.
    pub current: bool,
    /// Coarse network of the device, masked: `/24` for IPv4, `/48` for IPv6 (`203.0.113.0/24`).
    /// Absent when unknown. The full address is never stored.
    #[serde(default)]
    pub ip: Option<String>,
}

/// How many sessions were ended.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Revoked {
    /// Number of sessions that were signed out. API tokens are not counted; the route says whether
    /// they end too.
    pub revoked: u64,
}

pub(crate) fn sessions_example() -> Value {
    json!([
        {"id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11", "kind": "customer", "device": "Chrome · Android",
         "user_agent": "Mozilla/5.0 (Linux; Android 14) Chrome/131.0 Mobile Safari/537.36",
         "created_at": "2026-12-01T09:30:00Z", "last_seen_at": "2026-12-13T10:02:00Z", "current": true, "ip": "203.0.113.0/24"},
        {"id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a12", "kind": "customer", "device": "Safari · iOS",
         "user_agent": null, "created_at": "2026-11-20T18:00:00Z", "last_seen_at": "2026-12-10T21:15:00Z",
         "current": false, "ip": null}
    ])
}

pub(crate) fn revoked_example() -> Value {
    json!({"revoked": 2})
}

fn current(req: &Request) -> Result<SessionInfo, ApiError> {
    // Bearer clients have no cookie session and nothing to list here.
    req.extensions()
        .get::<SessionInfo>()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })
}

/// A rough, human label for a user agent; never used for decisions.
pub(crate) fn device_label(ua: Option<&str>) -> String {
    let ua = ua.unwrap_or_default();
    let browser = if ua.contains("Telegram") {
        "Telegram"
    } else if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("OPR/") || ua.contains("Opera") {
        "Opera"
    } else if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("Chrome/") || ua.contains("CriOS/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        ""
    };
    let os = if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        "iOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Mac OS X") || ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    match (browser, os) {
        ("", "") => "Unknown device".into(),
        (b, "") => b.into(),
        ("", o) => o.into(),
        (b, o) => format!("{b} · {o}"),
    }
}

/// Masks an address to its network: IPv4 to `/24`, IPv6 to `/48` (an IPv4-mapped IPv6 address
/// counts as IPv4). `None` for anything that is not an address (a missing header is `unknown`).
pub(crate) fn mask_ip(raw: &str) -> Option<String> {
    use std::net::IpAddr;
    let masked_v4 = |a: std::net::Ipv4Addr| {
        let o = a.octets();
        format!("{}.{}.{}.0/24", o[0], o[1], o[2])
    };
    match raw.trim().parse::<IpAddr>().ok()? {
        IpAddr::V4(a) => Some(masked_v4(a)),
        IpAddr::V6(a) => Some(match a.to_ipv4_mapped() {
            Some(v4) => masked_v4(v4),
            None => {
                let s = a.segments();
                format!("{:x}:{:x}:{:x}::/48", s[0], s[1], s[2])
            }
        }),
    }
}

type SessionRow = (
    Uuid,
    String,
    Option<String>,
    Option<String>,
    DateTime<Utc>,
    DateTime<Utc>,
);

pub(crate) async fn list<S>(State(state): State<S>, req: Request) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = current(&req)?;
    let rows: Vec<SessionRow> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT s.id, s.kind, s.user_agent, s.ip_prefix, s.created_at, s.last_seen_at
           FROM auth.sessions s WHERE s.user_id = $1 AND {}
         ORDER BY (s.id = $2) DESC, s.last_seen_at DESC
         LIMIT 100",
        crate::session::live(&auth)
    )))
    .bind(me.user_id)
    .bind(me.id)
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    let out: Vec<SessionView> = rows
        .into_iter()
        .map(|(id, kind, ua, ip, created_at, last_seen_at)| SessionView {
            id,
            kind,
            device: device_label(ua.as_deref()),
            user_agent: ua,
            created_at,
            last_seen_at,
            current: id == me.id,
            ip,
        })
        .collect();
    Ok(Json(out).into_response())
}

pub(crate) async fn revoke<S>(
    State(state): State<S>,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = current(&req)?;
    let id: Uuid = id.parse().map_err(|_| ApiError::not_found())?;
    if id == me.id {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "session_current",
            "Use logout to end the current session",
        ));
    }
    // Ending an already ended session of one's own is a no-op success (idempotent).
    let found: Option<Uuid> = kit_db::sqlx::query_scalar(
        "UPDATE auth.sessions SET revoked_at = COALESCE(revoked_at, now())
         WHERE id = $1 AND user_id = $2 RETURNING id",
    )
    .bind(id)
    .bind(me.user_id)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(db_err)?;
    if found.is_none() {
        return Err(ApiError::not_found());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn revoke_others<S>(
    State(state): State<S>,
    req: Request,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = current(&req)?;
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    session::lock_open(&auth, &mut tx, me.user_id, me.id).await?;
    let revoked = session::end(&auth, &mut tx, me.user_id, Some(me.id)).await?;
    crate::staff_password::end_open(&mut tx, me.user_id).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(Revoked { revoked }).into_response())
}

#[cfg(test)]
mod tests {
    use super::device_label;

    #[test]
    fn labels_common_agents() {
        let android = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Mobile Safari/537.36";
        assert_eq!(device_label(Some(android)), "Chrome · Android");
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
        assert_eq!(device_label(Some(iphone)), "Safari · iOS");
        let edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36 Edg/131.0";
        assert_eq!(device_label(Some(edge)), "Edge · Windows");
        assert_eq!(device_label(Some("curl/8.0")), "Unknown device");
        assert_eq!(device_label(None), "Unknown device");
    }

    #[test]
    fn masks_to_the_network() {
        use super::mask_ip;
        assert_eq!(mask_ip("203.0.113.77").as_deref(), Some("203.0.113.0/24"));
        assert_eq!(
            mask_ip("2001:db8:1:2:3:4:5:6").as_deref(),
            Some("2001:db8:1::/48")
        );
        assert_eq!(mask_ip("::ffff:10.1.2.3").as_deref(), Some("10.1.2.0/24"));
        assert_eq!(mask_ip(" 10.0.0.1 ").as_deref(), Some("10.0.0.0/24"));
        assert_eq!(mask_ip("unknown"), None);
        assert_eq!(mask_ip("1.2.3.4, 5.6.7.8"), None);
    }
}
