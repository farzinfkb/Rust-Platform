//! Google sign-in for customers: OpenID Connect authorization
//! code flow with PKCE (S256), `state` and `nonce`.
//!
//! * **Off unless configured** ([`GoogleConfig`] through `Auth::with_google`): start and link
//!   then redirect with `google_unavailable`, callback and unlink answer 503, and
//!   `GET /public/config` says `auth.google = false`.
//! * **Pre-auth binding.** `start` stores `state`, `nonce` and the PKCE verifier server-side
//!   (`auth.google_logins`) and sets a random HttpOnly + SameSite=Lax cookie that only that row
//!   matches. The callback needs both the `state` and the cookie, claims the row with one
//!   `UPDATE ... consumed_at` (single use, about 10 minutes), and only then talks to Google.
//! * **Verification.** The ID token is accepted only if: `alg` is RS256 (nothing else), the
//!   signature verifies against Google's JWKS (cached, `kid` rotation refetches at most once a
//!   minute), `iss` is Google, `aud` is our client id (`azp` too when there are several), `exp`
//!   and `iat`/`nbf` fit a 60 s skew, the `nonce` matches and `email_verified` is true.
//! * **Identity = the Google `sub`** (`auth.identities` kind `google`), never the e-mail. A new
//!   `sub` whose e-mail belongs to any existing account (customer, blocked or staff) is **not**
//!   linked: the user signs in another way and links Google from the profile. The e-mail becomes one
//!   of the new account only when Google hosts it (Gmail, or a Workspace domain in `hd`): for other
//!   addresses Google's check may be old, and whoever owns the address now must not end up in an
//!   account that somebody else can open.
//! * Staff never sign in or link through Google. All calls to Google go through [`GoogleHttp`]
//!   (kit-egress in production, so the relay rules for Google apply; a fake in tests).
//!
//! The callback never puts tokens or ids in URLs: it answers 302 to the panel with a code.

use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration as StdDuration, Instant},
};

use async_trait::async_trait;
use axum::{
    Json,
    extract::{FromRef, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Duration, Utc};
use kit_db::Uuid;
use kit_egress::{
    Egress, Url,
    header::{CONTENT_TYPE, HeaderValue as EgressHeaderValue},
};
use kit_http::{ApiError, Query};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Auth, crypto, ratelimit,
    session::{self, SessionInfo},
};

mod next;
mod routes;
mod verify;

pub use routes::GoogleLinkStatus;
pub(crate) use routes::*;
pub(crate) use verify::*;

/// Pre-auth binding cookie (random, HttpOnly, SameSite=Lax; Secure when cookies are secure).
pub(crate) const BROWSER_COOKIE: &str = "g_login";
/// Lifetime of a started flow.
const TTL_SECONDS: i64 = 600;
/// Clock skew allowed on `exp`, `iat` and `nbf`.
const SKEW_SECONDS: i64 = 60;
/// Unknown `kid` or stale cache: contact Google at most this often (also after a failure).
const DEFAULT_MIN_REFETCH_SECS: u64 = 60;
/// A stale key set is still used when Google cannot be reached, up to this age.
const MAX_STALE: StdDuration = StdDuration::from_secs(24 * 3600);
const MIN_TTL: u64 = 300;
const MAX_TTL: u64 = 86_400;
const DEFAULT_TTL: u64 = 3600;
const MAX_RESPONSE: usize = 256 * 1024;
const MAX_TOKEN_LEN: usize = 8 * 1024;
const HTTP_TIMEOUT: StdDuration = StdDuration::from_secs(10);
/// Path the configured redirect URI must end with.
pub const CALLBACK_PATH: &str = "/api/v1/auth/google/callback";

const DEFAULT_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const DEFAULT_JWKS_URI: &str = "https://www.googleapis.com/oauth2/v3/certs";

/// Settings of the Google OAuth client. Google sign-in is off when none is given to the module.
#[derive(Clone)]
pub struct GoogleConfig {
    /// OAuth client id; an ID token is accepted only when it was issued for this id.
    pub client_id: String,
    /// Secret: never shown in `Debug`, logs or answers.
    pub client_secret: String,
    /// `https://<domain>/api/v1/auth/google/callback`, registered in the Google console.
    pub redirect_uri: String,
    /// Page the browser is redirected to for consent; [`new`](Self::new) sets Google's.
    pub auth_endpoint: String,
    /// Where the authorization code is exchanged; receives the client secret. [`new`](Self::new)
    /// sets Google's.
    pub token_endpoint: String,
    /// Source of the keys that ID token signatures are verified against: whoever controls it can
    /// sign in as any Google user. [`new`](Self::new) sets Google's.
    pub jwks_uri: String,
    /// Least number of seconds between two contacts with Google's key endpoint (an unknown
    /// `kid` or an expired cache), whoever asks. Default 60. After a failed contact the next one
    /// may follow after 3 seconds.
    pub jwks_min_refetch_secs: u64,
}

impl GoogleConfig {
    /// Settings with Google's own endpoints and the default key refetch interval. Nothing is
    /// checked here; see [`validate`](Self::validate).
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        redirect_uri: impl Into<String>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            redirect_uri: redirect_uri.into(),
            auth_endpoint: DEFAULT_AUTH_ENDPOINT.into(),
            token_endpoint: DEFAULT_TOKEN_ENDPOINT.into(),
            jwks_uri: DEFAULT_JWKS_URI.into(),
            jwks_min_refetch_secs: DEFAULT_MIN_REFETCH_SECS,
        }
    }

    /// Checks the values. Every URL must be https; outside `production` a local http one passes too.
    ///
    /// # Errors
    /// Names the first value that is missing or not allowed.
    pub fn validate(&self, production: bool) -> Result<(), String> {
        if self.client_id.trim().is_empty() || self.client_secret.trim().is_empty() {
            return Err("Google client id and secret must not be empty".into());
        }
        let url = Url::parse(&self.redirect_uri)
            .map_err(|_| "GOOGLE_OIDC_REDIRECT_URI is not a valid URL".to_owned())?;
        if url.path() != CALLBACK_PATH {
            return Err(format!(
                "GOOGLE_OIDC_REDIRECT_URI must end with {CALLBACK_PATH}"
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("GOOGLE_OIDC_REDIRECT_URI must not have a query or fragment".into());
        }
        let secure = |url: &Url| {
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            url.scheme() == "https" || (url.scheme() == "http" && !production && local)
        };
        if !secure(&url) {
            return Err("GOOGLE_OIDC_REDIRECT_URI must be https".into());
        }
        for (name, endpoint) in [
            ("authorization", &self.auth_endpoint),
            ("token", &self.token_endpoint),
            ("key", &self.jwks_uri),
        ] {
            if !Url::parse(endpoint).is_ok_and(|u| secure(&u)) {
                return Err(format!("the Google {name} endpoint must be an https URL"));
            }
        }
        Ok(())
    }
}

impl fmt::Debug for GoogleConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// An answer from Google (the seam keeps statuses and sizes out of the transport).
#[derive(Debug, Clone)]
pub struct HttpReply {
    /// HTTP status code.
    pub status: u16,
    /// Raw response body.
    pub body: Vec<u8>,
    /// `max-age` of the `Cache-Control` header, when present.
    pub max_age: Option<u64>,
}

/// Outbound calls to Google. Production uses [`EgressGoogleHttp`]; tests inject a fake IdP.
/// Errors are short, secret-free texts (never the request or the answer).
#[async_trait]
pub trait GoogleHttp: Send + Sync {
    /// Fetches `url` (used for the key set). Any HTTP status is an `Ok` reply.
    ///
    /// # Errors
    /// When no complete answer arrives. The text must not carry secrets.
    async fn get(&self, url: &str) -> Result<HttpReply, String>;
    /// Posts `form` to `url` as `application/x-www-form-urlencoded`. Used for the token exchange,
    /// so the fields include the client secret and the single-use authorization code:
    /// implementations must neither log them nor send the request a second time. Any HTTP status is
    /// an `Ok` reply.
    ///
    /// # Errors
    /// When no complete answer arrives. The text must not carry secrets.
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String>;
}

/// [`GoogleHttp`] over kit-egress (relay rules per destination host apply).
#[derive(Clone)]
pub struct EgressGoogleHttp(Arc<Egress>);

impl EgressGoogleHttp {
    /// Sends the calls through `egress`, with a 10 second timeout each; answers over 256 KiB are
    /// refused.
    pub fn new(egress: Arc<Egress>) -> Self {
        Self(egress)
    }
}

fn parse_max_age(cache_control: &str) -> Option<u64> {
    cache_control
        .split(',')
        .filter_map(|d| d.trim().strip_prefix("max-age="))
        .find_map(|v| v.trim().parse().ok())
}

async fn read_reply(mut resp: kit_egress::Response) -> Result<HttpReply, String> {
    let status = resp.status().as_u16();
    let max_age = resp
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_max_age);
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE {
            return Err("answer too large".into());
        }
    }
    Ok(HttpReply {
        status,
        body,
        max_age,
    })
}

#[async_trait]
impl GoogleHttp for EgressGoogleHttp {
    async fn get(&self, url: &str) -> Result<HttpReply, String> {
        let resp = self
            .0
            .get(url)
            .map_err(|e| e.to_string())?
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        read_reply(resp).await
    }

    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String> {
        let mut encoder = Url::parse("http://form.invalid/").map_err(|e| e.to_string())?;
        encoder.query_pairs_mut().extend_pairs(form.iter().copied());
        let body = encoder.query().unwrap_or_default().to_owned();
        // The code is single use: a retry through another route is never safe.
        let resp = self
            .0
            .post(url)
            .map_err(|e| e.to_string())?
            .header(
                CONTENT_TYPE,
                EgressHeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .body(body)
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        read_reply(resp).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_age_is_read_from_cache_control() {
        assert_eq!(
            parse_max_age("public, max-age=19000, must-revalidate"),
            Some(19000)
        );
        assert_eq!(parse_max_age("no-store"), None);
    }

    #[test]
    fn config_rules() {
        let cfg = |uri: &str| GoogleConfig::new("id", "hunter2-value", uri);
        assert!(
            cfg("https://shop.example/api/v1/auth/google/callback")
                .validate(true)
                .is_ok()
        );
        assert!(
            cfg("http://shop.example/api/v1/auth/google/callback")
                .validate(false)
                .is_err()
        );
        assert!(
            cfg("http://localhost:8080/api/v1/auth/google/callback")
                .validate(false)
                .is_ok()
        );
        assert!(
            cfg("http://localhost:8080/api/v1/auth/google/callback")
                .validate(true)
                .is_err()
        );
        assert!(cfg("https://shop.example/other").validate(false).is_err());
        assert!(
            GoogleConfig::new("", "s", "https://a.example/api/v1/auth/google/callback")
                .validate(false)
                .is_err()
        );
        assert!(!format!("{:?}", cfg("https://a.example/x")).contains("hunter2-value"));
    }
}
