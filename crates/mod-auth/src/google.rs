//! Google sign-in for customers (AUTH-05, INT-11; decisions §63): OpenID Connect authorization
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
//!   linked: the user signs in another way and links Google from the profile.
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
    extract::{FromRef, Query, Request, State},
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
use kit_http::ApiError;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Auth, crypto, ratelimit,
    session::{self, SessionInfo},
};

/// Pre-auth binding cookie (random, HttpOnly, SameSite=Lax; Secure when cookies are secure).
pub const BROWSER_COOKIE: &str = "g_login";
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
/// Path the configured redirect URI must end with (decisions §19).
pub const CALLBACK_PATH: &str = "/api/v1/auth/google/callback";

pub const DEFAULT_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_JWKS_URI: &str = "https://www.googleapis.com/oauth2/v3/certs";

/// Settings of the Google OAuth client. Google sign-in is off when none is given to the module.
#[derive(Clone)]
pub struct GoogleConfig {
    pub client_id: String,
    /// Secret: never shown in `Debug`, logs or answers.
    pub client_secret: String,
    /// `https://<domain>/api/v1/auth/google/callback`, registered in the Google console.
    pub redirect_uri: String,
    pub auth_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    /// Least number of seconds between two contacts with Google's key endpoint (an unknown
    /// `kid` or an expired cache), whoever asks. Default 60.
    pub jwks_min_refetch_secs: u64,
}

impl GoogleConfig {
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

    /// Checks the values; `production` demands an https redirect URI.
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
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        match url.scheme() {
            "https" => {}
            "http" if !production && local => {}
            _ => return Err("GOOGLE_OIDC_REDIRECT_URI must be https".into()),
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
    pub status: u16,
    pub body: Vec<u8>,
    /// `max-age` of the `Cache-Control` header, when present.
    pub max_age: Option<u64>,
}

/// Outbound calls to Google. Production uses [`EgressGoogleHttp`]; tests inject a fake IdP.
/// Errors are short, secret-free texts (never the request or the answer).
#[async_trait]
pub trait GoogleHttp: Send + Sync {
    async fn get(&self, url: &str) -> Result<HttpReply, String>;
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String>;
}

/// [`GoogleHttp`] over kit-egress (relay rules per destination host apply).
#[derive(Clone)]
pub struct EgressGoogleHttp(Arc<Egress>);

impl EgressGoogleHttp {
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

#[derive(Clone)]
struct Jwk {
    kid: String,
    n: Vec<u8>,
    e: Vec<u8>,
}

#[derive(Default)]
struct JwksCache {
    keys: Vec<Jwk>,
    fetched_at: Option<Instant>,
    fresh_until: Option<Instant>,
    last_attempt: Option<Instant>,
}

/// Google configuration, outbound client and the key cache (held in `Auth`).
pub(crate) struct GoogleState {
    cfg: GoogleConfig,
    http: Arc<dyn GoogleHttp>,
    jwks: Mutex<JwksCache>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl GoogleState {
    pub(crate) fn new(cfg: GoogleConfig, http: Arc<dyn GoogleHttp>) -> Self {
        Self {
            cfg,
            http,
            jwks: Mutex::new(JwksCache::default()),
        }
    }

    /// The signing key for `kid`: from the cache while it is fresh, otherwise (also for an
    /// unknown `kid`, i.e. rotation) from Google, but contacting Google at most once a minute.
    async fn key_for(&self, kid: &str) -> Result<Jwk, &'static str> {
        let now = Instant::now();
        let min_refetch = StdDuration::from_secs(self.cfg.jwks_min_refetch_secs);
        let fetch = {
            let mut c = lock(&self.jwks);
            let fresh = c.fresh_until.is_some_and(|t| now < t);
            if fresh && let Some(k) = c.keys.iter().find(|k| k.kid == kid) {
                return Ok(k.clone());
            }
            let allowed = c
                .last_attempt
                .is_none_or(|t| now.duration_since(t) >= min_refetch);
            if allowed {
                c.last_attempt = Some(now);
            }
            allowed
        };
        if fetch {
            match self.fetch_jwks().await {
                Ok((keys, ttl)) => {
                    let mut c = lock(&self.jwks);
                    c.keys = keys;
                    c.fetched_at = Some(Instant::now());
                    c.fresh_until = Some(Instant::now() + StdDuration::from_secs(ttl));
                    return c
                        .keys
                        .iter()
                        .find(|k| k.kid == kid)
                        .cloned()
                        .ok_or("unknown_kid");
                }
                Err(reason) => tracing::warn!(reason, "google jwks fetch failed"),
            }
        }
        // Throttled or Google unreachable: a stale set may still know the key.
        let c = lock(&self.jwks);
        let usable = c
            .fetched_at
            .is_some_and(|t| now.duration_since(t) < MAX_STALE);
        usable
            .then(|| c.keys.iter().find(|k| k.kid == kid).cloned())
            .flatten()
            .ok_or("unknown_kid")
    }

    async fn fetch_jwks(&self) -> Result<(Vec<Jwk>, u64), &'static str> {
        let reply = self
            .http
            .get(&self.cfg.jwks_uri)
            .await
            .map_err(|_| "transport")?;
        if reply.status != 200 {
            return Err("status");
        }
        let doc: Value = serde_json::from_slice(&reply.body).map_err(|_| "json")?;
        let keys: Vec<Jwk> = doc["keys"]
            .as_array()
            .ok_or("shape")?
            .iter()
            .filter_map(parse_jwk)
            .collect();
        if keys.is_empty() {
            return Err("no_keys");
        }
        let ttl = reply.max_age.unwrap_or(DEFAULT_TTL).clamp(MIN_TTL, MAX_TTL);
        Ok((keys, ttl))
    }
}

/// An RSA signing key (`RS256` or no `alg`, `use` = `sig` or absent) with its `kid`.
fn parse_jwk(v: &Value) -> Option<Jwk> {
    if v["kty"].as_str()? != "RSA" {
        return None;
    }
    if v["alg"].as_str().is_some_and(|a| a != "RS256")
        || v["use"].as_str().is_some_and(|u| u != "sig")
    {
        return None;
    }
    Some(Jwk {
        kid: v["kid"].as_str()?.to_owned(),
        n: URL_SAFE_NO_PAD.decode(v["n"].as_str()?).ok()?,
        e: URL_SAFE_NO_PAD.decode(v["e"].as_str()?).ok()?,
    })
}

/// A token split into the signed part, its signature and the decoded header and claims.
struct Parts<'a> {
    signing_input: &'a str,
    signature: Vec<u8>,
    header: Value,
    claims: Value,
}

fn split_token(token: &str) -> Result<Parts<'_>, &'static str> {
    if token.len() > MAX_TOKEN_LEN {
        return Err("too_long");
    }
    let mut it = token.split('.');
    let (Some(h), Some(c), Some(s), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return Err("malformed");
    };
    let dec = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| "malformed");
    let json = |bytes: Vec<u8>| serde_json::from_slice::<Value>(&bytes).map_err(|_| "malformed");
    let signing_input = &token[..h.len() + 1 + c.len()];
    Ok(Parts {
        signing_input,
        signature: dec(s)?,
        header: json(dec(h)?)?,
        claims: json(dec(c)?)?,
    })
}

/// What a verified ID token tells us.
#[derive(Debug)]
pub(crate) struct Verified {
    pub sub: String,
    pub email: String,
    pub name: Option<String>,
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

/// Claim checks (the signature is already verified). `Err` is a short reason for the log.
fn check_claims(
    claims: &Value,
    client_id: &str,
    nonce_matches: impl Fn(&str) -> bool,
    now: i64,
) -> Result<Verified, &'static str> {
    if !matches!(
        claims["iss"].as_str(),
        Some("https://accounts.google.com" | "accounts.google.com")
    ) {
        return Err("iss");
    }
    let aud_ok = match &claims["aud"] {
        Value::String(a) => a == client_id,
        Value::Array(list) => {
            list.iter().any(|a| a.as_str() == Some(client_id))
                && (list.len() == 1 || claims["azp"].as_str() == Some(client_id))
        }
        _ => false,
    };
    if !aud_ok {
        return Err("aud");
    }
    // `azp`, when present, must be us even for a single audience.
    if claims["azp"].as_str().is_some_and(|a| a != client_id) {
        return Err("azp");
    }
    let exp = int(&claims["exp"]).ok_or("exp")?;
    if exp <= now - SKEW_SECONDS {
        return Err("expired");
    }
    let iat = int(&claims["iat"]).ok_or("iat")?;
    if iat > now + SKEW_SECONDS {
        return Err("iat_future");
    }
    if let Some(nbf) = claims.get("nbf").and_then(int)
        && nbf > now + SKEW_SECONDS
    {
        return Err("nbf");
    }
    match claims["nonce"].as_str() {
        Some(n) if nonce_matches(n) => {}
        _ => return Err("nonce"),
    }
    let sub = claims["sub"].as_str().ok_or("sub")?;
    if sub.is_empty() || sub.len() > 255 {
        return Err("sub");
    }
    let verified = match &claims["email_verified"] {
        Value::Bool(b) => *b,
        Value::String(s) => s == "true",
        _ => false,
    };
    if !verified {
        return Err("email_unverified");
    }
    let email = claims["email"]
        .as_str()
        .and_then(crate::normalize_email)
        .ok_or("email")?;
    Ok(Verified {
        sub: sub.to_owned(),
        email,
        name: claims["name"].as_str().and_then(clean_display_name),
    })
}

fn clean_display_name(raw: &str) -> Option<String> {
    let s: String = raw
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.chars().take(64).collect())
}

impl GoogleState {
    /// Full verification of an ID token: header, signature, then claims.
    async fn verify_id_token(
        &self,
        token: &str,
        nonce_matches: impl Fn(&str) -> bool,
    ) -> Result<Verified, &'static str> {
        let parts = split_token(token)?;
        // Only RS256: `none`, HMAC and everything else is refused before any key is looked at.
        if parts.header["alg"].as_str() != Some("RS256") {
            return Err("alg");
        }
        let kid = parts.header["kid"].as_str().ok_or("kid")?;
        let key = self.key_for(kid).await?;
        RsaPublicKeyComponents {
            n: &key.n,
            e: &key.e,
        }
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            parts.signing_input.as_bytes(),
            &parts.signature,
        )
        .map_err(|_| "signature")?;
        check_claims(
            &parts.claims,
            &self.cfg.client_id,
            nonce_matches,
            Utc::now().timestamp(),
        )
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP surface
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartQuery {
    /// Same-origin relative path to return to (single leading `/`); anything else is ignored.
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    /// Set by Google when the user refused or the request was rejected.
    pub error: Option<String>,
}

/// The caller's Google link, for the profile page.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GoogleLinkStatus {
    /// Google sign-in is configured on this server.
    pub enabled: bool,
    /// A Google account is linked to this customer.
    pub linked: bool,
    /// Unlinking is allowed: another sign-in method (available now) remains.
    pub can_unlink: bool,
}

pub(crate) fn status_example() -> Value {
    json!({"enabled": true, "linked": true, "can_unlink": true})
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "google_unavailable",
        "Google sign-in is not available",
    )
}

fn customer_required() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "customer_session_required",
        "Customer session required",
    )
}

fn state_hash(auth: &Auth, state: &str) -> Vec<u8> {
    crypto::keyed_hash(
        &auth.config().server_key,
        &[b"google-state", state.as_bytes()],
    )
}

fn nonce_hash(auth: &Auth, nonce: &str) -> Vec<u8> {
    crypto::keyed_hash(
        &auth.config().server_key,
        &[b"google-nonce", nonce.as_bytes()],
    )
}

/// `next` is accepted only as a same-origin relative path: one leading `/`, not `//` or `/\`,
/// no backslash, no control characters (browsers drop tabs and newlines inside URLs), no scheme.
pub(crate) fn safe_next(raw: &str) -> Option<String> {
    let n = raw.trim();
    let ok = n.len() <= 512
        && n.starts_with('/')
        && !n.starts_with("//")
        && !n.contains('\\')
        && !n.chars().any(char::is_control);
    ok.then(|| n.to_owned())
}

fn form_query(pairs: &[(&str, &str)]) -> String {
    let mut u = Url::parse("http://form.invalid/").expect("static URL");
    u.query_pairs_mut().extend_pairs(pairs.iter().copied());
    u.query().unwrap_or_default().to_owned()
}

/// `path` with `key=value` appended to its query (before any fragment).
fn with_param(path: &str, key: &str, value: &str) -> String {
    let (base, frag) = path
        .split_once('#')
        .map_or((path, None), |(b, f)| (b, Some(f)));
    let sep = if base.contains('?') { '&' } else { '?' };
    let mut out = format!("{base}{sep}{}", form_query(&[(key, value)]));
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn redirect(location: &str, cookies: Vec<HeaderValue>) -> Response {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(location) {
        h.insert(header::LOCATION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    for c in cookies {
        h.append(header::SET_COOKIE, c);
    }
    resp
}

/// Where the panel hears about the outcome: login errors on the login page, link results on the
/// page the customer came from (default: the profile).
fn error_location(link: bool, next: Option<&str>, code: &str) -> String {
    if link {
        with_param(next.unwrap_or("/panel/profile"), "google_error", code)
    } else {
        with_param("/panel/login", "error", code)
    }
}

pub(crate) async fn start<S>(State(state): State<S>, req: Request) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    begin(&Auth::from_ref(&state), req, false).await
}

pub(crate) async fn link_start<S>(
    State(state): State<S>,
    req: Request,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    begin(&Auth::from_ref(&state), req, true).await
}

async fn begin(auth: &Auth, req: Request, link: bool) -> Result<Response, ApiError> {
    let next = Query::<StartQuery>::try_from_uri(req.uri())
        .ok()
        .and_then(|q| q.0.next)
        .and_then(|n| safe_next(&n));
    // These two are browser navigations: when Google is off the panel gets a redirect with an
    // error code it can show, never a raw JSON body.
    let Some(g) = auth.0.google.as_ref() else {
        return Ok(redirect(
            &error_location(link, next.as_deref(), "google_unavailable"),
            vec![],
        ));
    };
    let user_id = if link {
        let info = req
            .extensions()
            .get::<SessionInfo>()
            .filter(|i| i.kind == "customer")
            .ok_or_else(customer_required)?;
        Some(info.user_id)
    } else {
        None
    };
    let ip = session::client_ip(auth, req.headers());
    if ratelimit::hit(auth.db(), &format!("google-start-ip:{ip}"), 3600, 30)
        .await
        .is_err()
    {
        return Ok(redirect(
            &error_location(link, next.as_deref(), "rate_limited"),
            vec![],
        ));
    }
    let (state, nonce, verifier, browser) = (
        crypto::new_token(),
        crypto::new_token(),
        crypto::new_token(),
        crypto::new_token(),
    );
    let challenge = URL_SAFE_NO_PAD.encode(crypto::sha256(verifier.as_bytes()));
    // Old rows are dead weight (expired or used): drop them with the next start.
    kit_db::sqlx::query(
        "DELETE FROM auth.google_logins WHERE expires_at < now() - interval '1 day'",
    )
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    kit_db::sqlx::query(
        "INSERT INTO auth.google_logins
            (id, state_hash, browser_hash, nonce_hash, verifier_sealed, purpose, user_id, next_path, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(kit_db::new_id())
    .bind(state_hash(auth, &state))
    .bind(crypto::sha256(browser.as_bytes()))
    .bind(nonce_hash(auth, &nonce))
    .bind(crypto::seal(&auth.config().server_key, verifier.as_bytes()))
    .bind(if link { "link" } else { "login" })
    .bind(user_id)
    .bind(next)
    .bind(Utc::now() + Duration::seconds(TTL_SECONDS))
    .execute(auth.db().pool())
    .await
    .map_err(session::db_err)?;
    let mut url = Url::parse(&g.cfg.auth_endpoint).map_err(|_| ApiError::internal())?;
    url.query_pairs_mut()
        .append_pair("client_id", &g.cfg.client_id)
        .append_pair("redirect_uri", &g.cfg.redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", "openid email profile")
        .append_pair("state", &state)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");
    let cookie = session::set_cookie(auth, BROWSER_COOKIE, &browser, TTL_SECONDS, true);
    Ok(redirect(url.as_str(), vec![cookie]))
}

/// A flow that reached the callback: what it was for and where to go back to.
struct Ctx {
    /// The state row was claimed: the binding cookie is spent and gets cleared.
    claimed: bool,
    link: bool,
    next: Option<String>,
}

enum Done {
    SignedIn(Uuid),
    Linked,
}

type FlowResult = Result<Done, &'static str>;

pub(crate) async fn callback<S>(
    State(state): State<S>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    if auth.0.google.is_none() {
        return Err(unavailable());
    }
    let mut ctx = Ctx {
        claimed: false,
        link: false,
        next: None,
    };
    let outcome = flow(&auth, &headers, q, &mut ctx).await;
    // A callback that never matched a state (forged, replayed, wrong browser) must not wipe the
    // cookie of the legitimate flow in the same browser.
    let clear: Vec<HeaderValue> = ctx
        .claimed
        .then(|| session::set_cookie(&auth, BROWSER_COOKIE, "", 0, true))
        .into_iter()
        .collect();
    Ok(match outcome {
        Ok(Done::SignedIn(user_id)) => {
            match session::create(&auth, user_id, "customer", &headers).await {
                Ok(token) => {
                    let [a, b] = session::session_cookies(&auth, &token).0;
                    let mut location = String::from("/panel/login/done");
                    if let Some(n) = &ctx.next {
                        location = with_param(&location, "next", n);
                    }
                    {
                        let mut cookies = vec![a.1, b.1];
                        cookies.extend(clear);
                        redirect(&location, cookies)
                    }
                }
                Err(_) => redirect(&error_location(false, None, "google_failed"), clear),
            }
        }
        Ok(Done::Linked) => redirect(
            &with_param(
                ctx.next.as_deref().unwrap_or("/panel/profile"),
                "google",
                "linked",
            ),
            clear,
        ),
        Err(code) => {
            tracing::info!(code, link = ctx.link, "google sign-in did not complete");
            redirect(&error_location(ctx.link, ctx.next.as_deref(), code), clear)
        }
    })
}

fn dbf(e: kit_db::sqlx::Error) -> &'static str {
    // Logged by `db_err`; the user only learns that it failed.
    let _ = session::db_err(e);
    "google_failed"
}

async fn flow(auth: &Auth, headers: &HeaderMap, q: CallbackQuery, ctx: &mut Ctx) -> FlowResult {
    let Some(g) = auth.0.google.as_ref() else {
        return Err("google_unavailable");
    };
    let ip = session::client_ip(auth, headers);
    ratelimit::hit(auth.db(), &format!("google-cb-ip:{ip}"), 3600, 60)
        .await
        .map_err(|_| "rate_limited")?;

    // Both halves of the binding are needed: the `state` and the cookie of the starting browser.
    let state = q
        .state
        .as_deref()
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or("google_state_invalid")?;
    let browser = session::cookie(headers, BROWSER_COOKIE).ok_or("google_state_invalid")?;
    // One statement claims the row: a second callback with the same state finds nothing.
    type Claimed = (String, Option<Uuid>, Vec<u8>, Vec<u8>, Option<String>);
    let claimed: Option<Claimed> = kit_db::sqlx::query_as(
        "UPDATE auth.google_logins SET consumed_at = now()
         WHERE state_hash = $1 AND browser_hash = $2 AND consumed_at IS NULL AND expires_at > now()
         RETURNING purpose, user_id, nonce_hash, verifier_sealed, next_path",
    )
    .bind(state_hash(auth, state))
    .bind(crypto::sha256(browser.as_bytes()))
    .fetch_optional(auth.db().pool())
    .await
    .map_err(dbf)?;
    let Some((purpose, link_user, nonce_digest, verifier_sealed, next)) = claimed else {
        return Err("google_state_invalid");
    };
    ctx.claimed = true;
    ctx.link = purpose == "link";
    ctx.next = next;

    // The user said no (or Google refused the request): nothing to exchange.
    if q.error.is_some() {
        return Err("google_denied");
    }
    let code = q
        .code
        .as_deref()
        .filter(|c| !c.is_empty() && c.len() <= 2048)
        .ok_or("google_failed")?;

    // A link must finish in the customer session that started it.
    if ctx.link {
        let token =
            session::cookie(headers, session::SESSION_COOKIE).ok_or("google_state_invalid")?;
        let same = match session::lookup(auth, token, headers).await {
            Ok(Some((info, _))) => info.kind == "customer" && Some(info.user_id) == link_user,
            _ => false,
        };
        if !same {
            return Err("google_state_invalid");
        }
    }

    let verifier = crypto::unseal(&auth.config().server_key, &verifier_sealed)
        .and_then(|v| String::from_utf8(v).ok())
        .ok_or("google_failed")?;
    let reply = g
        .http
        .post_form(
            &g.cfg.token_endpoint,
            &[
                ("code", code),
                ("client_id", &g.cfg.client_id),
                ("client_secret", &g.cfg.client_secret),
                ("redirect_uri", &g.cfg.redirect_uri),
                ("grant_type", "authorization_code"),
                ("code_verifier", &verifier),
            ],
        )
        .await
        .map_err(|_| {
            tracing::warn!("google token exchange failed (transport)");
            "google_failed"
        })?;
    if reply.status != 200 {
        tracing::warn!(status = reply.status, "google token exchange refused");
        return Err("google_failed");
    }
    let answer: Value = serde_json::from_slice(&reply.body).map_err(|_| "google_failed")?;
    let id_token = answer["id_token"].as_str().ok_or("google_failed")?;
    let who = g
        .verify_id_token(id_token, |n| {
            crypto::ct_eq(&nonce_hash(auth, n), &nonce_digest)
        })
        .await
        .map_err(|reason| {
            tracing::warn!(reason, "google id token refused");
            if reason == "email_unverified" {
                "google_email_unverified"
            } else {
                "google_failed"
            }
        })?;

    if let Some(user) = link_user.filter(|_| ctx.link) {
        link(auth, user, &who).await.map(|()| Done::Linked)
    } else {
        sign_in(auth, &who).await.map(Done::SignedIn)
    }
}

async fn has_staff(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
) -> Result<bool, &'static str> {
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id
                         WHERE ur.user_id = $1 AND r.staff)
             OR EXISTS (SELECT 1 FROM auth.staff_credentials sc WHERE sc.user_id = $1)",
    )
    .bind(user)
    .fetch_one(conn)
    .await
    .map_err(dbf)
}

/// Sign-in with a verified Google identity. The identity is the `sub`; the e-mail only seeds a
/// brand-new account and never attaches the Google identity to an existing one.
async fn sign_in(auth: &Auth, who: &Verified) -> Result<Uuid, &'static str> {
    let mut tx = auth.db().pool().begin().await.map_err(dbf)?;
    let existing: Option<(Uuid, String)> = kit_db::sqlx::query_as(
        "SELECT i.user_id, u.status FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
         WHERE i.kind = 'google' AND i.value = $1",
    )
    .bind(&who.sub)
    .fetch_optional(&mut *tx)
    .await
    .map_err(dbf)?;
    if let Some((user, status)) = existing {
        if status != "active" {
            return Err("account_blocked");
        }
        if has_staff(&mut tx, user).await? {
            return Err("staff_not_allowed");
        }
        tx.commit().await.map_err(dbf)?;
        return Ok(user);
    }
    // New sub. Any account (customer, blocked, staff) that already owns this e-mail keeps it:
    // the person signs in the usual way and links Google from the profile (decisions §63).
    let taken: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.identities WHERE kind = 'email' AND value = $1)
             OR EXISTS (SELECT 1 FROM auth.staff_credentials WHERE email = $1)",
    )
    .bind(&who.email)
    .fetch_one(&mut *tx)
    .await
    .map_err(dbf)?;
    if taken {
        return Err("google_account_exists");
    }
    let Some(user) =
        crate::account::find_or_create_customer(&mut tx, "google", &who.sub, who.name.as_deref())
            .await
            .map_err(|_| "google_failed")?
    else {
        return Err("account_blocked");
    };
    // The verified e-mail becomes the account's e-mail identity so the same address signing in
    // with a code later reaches this account, not a second one.
    let added = kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, 'email', $3, now()) ON CONFLICT (kind, value) DO NOTHING",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .bind(&who.email)
    .execute(&mut *tx)
    .await
    .map_err(dbf)?
    .rows_affected();
    if added == 0 {
        // Lost a race with another sign-up on the same address: nothing is kept.
        return Err("google_account_exists");
    }
    tx.commit().await.map_err(dbf)?;
    Ok(user)
}

/// Links a verified Google identity to a signed-in customer.
async fn link(auth: &Auth, user: Uuid, who: &Verified) -> Result<(), &'static str> {
    let mut tx = auth.db().pool().begin().await.map_err(dbf)?;
    let status: Option<String> =
        kit_db::sqlx::query_scalar("SELECT status FROM auth.users WHERE id = $1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(dbf)?;
    if status.as_deref() != Some("active") {
        return Err("account_blocked");
    }
    if has_staff(&mut tx, user).await? {
        return Err("staff_not_allowed");
    }
    let owner: Option<Uuid> = kit_db::sqlx::query_scalar(
        "SELECT user_id FROM auth.identities WHERE kind = 'google' AND value = $1",
    )
    .bind(&who.sub)
    .fetch_optional(&mut *tx)
    .await
    .map_err(dbf)?;
    match owner {
        Some(o) if o == user => return Ok(()),
        Some(_) => return Err("google_in_use"),
        None => {}
    }
    let has_other: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.identities WHERE user_id = $1 AND kind = 'google')",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await
    .map_err(dbf)?;
    if has_other {
        return Err("google_already_linked");
    }
    let added = kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, 'google', $3, now()) ON CONFLICT (kind, value) DO NOTHING",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .bind(&who.sub)
    .execute(&mut *tx)
    .await
    .map_err(dbf)?
    .rows_affected();
    if added == 0 {
        return Err("google_in_use");
    }
    tx.commit().await.map_err(dbf)?;
    tracing::info!(user_id = %user, "google account linked");
    Ok(())
}

/// Sign-in identities of `user` other than Google that work right now: a phone needs the SMS
/// channel, an e-mail the e-mail channel, Telegram its bot.
async fn other_methods(
    auth: &Auth,
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
) -> Result<usize, ApiError> {
    let kinds: Vec<String> = kit_db::sqlx::query_scalar(
        "SELECT kind FROM auth.identities
         WHERE user_id = $1 AND kind <> 'google' AND verified_at IS NOT NULL",
    )
    .bind(user)
    .fetch_all(conn)
    .await
    .map_err(session::db_err)?;
    let cfg = auth.config();
    let channel = |c: &str| cfg.otp_channels.iter().any(|x| x == c);
    Ok(kinds
        .iter()
        .filter(|k| match k.as_str() {
            "phone" => channel("sms"),
            "email" => channel("email"),
            "telegram" => cfg.telegram.is_some(),
            _ => false,
        })
        .count())
}

fn customer_session(req: &Request) -> Result<Uuid, ApiError> {
    req.extensions()
        .get::<SessionInfo>()
        .filter(|i| i.kind == "customer")
        .map(|i| i.user_id)
        .ok_or_else(customer_required)
}

pub(crate) async fn status<S>(
    State(state): State<S>,
    req: Request,
) -> Result<Json<GoogleLinkStatus>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let user = customer_session(&req)?;
    let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
    let linked: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.identities WHERE user_id = $1 AND kind = 'google')",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(session::db_err)?;
    let enabled = auth.0.google.is_some();
    let can_unlink = linked && other_methods(&auth, &mut conn, user).await? > 0;
    Ok(Json(GoogleLinkStatus {
        enabled,
        linked,
        can_unlink,
    }))
}

/// `DELETE /me/google`: refused (409 `last_sign_in_method`) when it is the only way left to
/// sign in. The user row is locked so two unlinks cannot both pass the check.
pub(crate) async fn unlink<S>(State(state): State<S>, req: Request) -> Result<StatusCode, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    if auth.0.google.is_none() {
        return Err(unavailable());
    }
    let user = customer_session(&req)?;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    kit_db::sqlx::query("SELECT 1 FROM auth.users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    let linked: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.identities WHERE user_id = $1 AND kind = 'google')",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await
    .map_err(session::db_err)?;
    if !linked {
        return Err(ApiError::not_found());
    }
    if other_methods(&auth, &mut tx, user).await? == 0 {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "last_sign_in_method",
            "Google is the only way to sign in to this account",
        ));
    }
    kit_db::sqlx::query("DELETE FROM auth.identities WHERE user_id = $1 AND kind = 'google'")
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(session::db_err)?;
    tx.commit().await.map_err(session::db_err)?;
    tracing::info!(user_id = %user, "google account unlinked");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_must_be_a_same_origin_path() {
        for ok in ["/", "/panel/orders?x=1", "/a#b"] {
            assert_eq!(safe_next(ok).as_deref(), Some(ok), "{ok}");
        }
        for bad in [
            "",
            "panel",
            "//evil.example",
            "/\\evil.example",
            "https://evil.example",
            "/\t/evil.example",
            "/a\nb",
            "/a\\b",
        ] {
            assert_eq!(safe_next(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn params_land_before_the_fragment() {
        assert_eq!(with_param("/p", "a", "b c"), "/p?a=b+c");
        assert_eq!(with_param("/p?x=1#f", "a", "b"), "/p?x=1&a=b#f");
    }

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
