//! From the `Authorization` header to the caller of a route.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use kit_api::Principal;
use kit_db::{Db, Uuid};
use kit_http::{ApiError, ErrorCode, client_ip, client_network};
use kit_kv::{KeyValue, KvError};
use kit_tenant::{GrantIssuer, ScopeGrant};
use ports::tenancy::{Holder, ScopeId, WorkspaceStatus};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tracing::Instrument as _;

use crate::core::KeyFormat;
use crate::keys::{Key, Surface};
use crate::log::{Line, Outcome, fit_action};
use crate::{AccessKeys, KeyError};

/// The window of every limit.
const WINDOW: Duration = Duration::from_secs(60);
const LIMIT: HeaderName = HeaderName::from_static("ratelimit-limit");
const REMAINING: HeaderName = HeaderName::from_static("ratelimit-remaining");
const RESET: HeaderName = HeaderName::from_static("ratelimit-reset");

/// Calls per minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyLimits {
    /// Of one key.
    pub per_key: u32,
    /// Of all keys of a workspace together. Only the calls count that a key may make: a key that is over its own limit
    /// or does not work takes nothing from the others.
    pub per_workspace: u32,
    /// With tokens that name no key, from one address, or one /64 network. A key that works is never refused for what
    /// others at its address do.
    pub unknown_per_client: u32,
}

/// 120, 600 and 20.
impl Default for KeyLimits {
    fn default() -> Self {
        Self {
            per_key: 120,
            per_workspace: 600,
            unknown_per_client: 20,
        }
    }
}

/// Lets programs with a key into the routes of one [`Surface`]; the state of [`key_layer`]. Cheap to clone.
#[derive(Clone)]
pub struct KeyGuard(Arc<Inner>);

struct Inner {
    keys: AccessKeys,
    db: Db,
    counters: Arc<dyn KeyValue>,
    limits: KeyLimits,
    surface: Surface,
    client_ip_header: String,
    issuer: GrantIssuer,
}

impl std::fmt::Debug for KeyGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyGuard")
            .field("surface", &self.0.surface)
            .field("limits", &self.0.limits)
            .finish_non_exhaustive()
    }
}

/// The key behind a request, in its extensions.
#[derive(Clone)]
#[non_exhaustive]
pub struct KeyCaller {
    /// The key.
    pub key: Uuid,
    /// Where it works.
    pub workspace: ScopeId,
    /// In whose name.
    pub creator: Uuid,
    /// The surface of the route.
    pub surface: Surface,
    /// The name of the key.
    pub name: String,
    grant: Arc<ScopeGrant>,
}

/// Without the name, which people chose.
impl std::fmt::Debug for KeyCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyCaller")
            .field("key", &self.key)
            .field("workspace", &self.workspace)
            .field("surface", &self.surface)
            .finish_non_exhaustive()
    }
}

impl KeyCaller {
    /// Opens tenant transactions of the workspace.
    #[must_use]
    pub fn grant(&self) -> &ScopeGrant {
        &self.grant
    }
}

/// What a handler adds to the line of its call in the log. Without it the line has the method and the route, and an
/// outcome that follows from the status.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Note {
    /// Instead of the method and the route: `tools/call contacts_list`. No text of the caller. An empty one does not
    /// count.
    pub action: Option<String>,
    /// What was asked. Values under names of secrets and tokens of keys are taken out before it is stored.
    pub args: Option<Value>,
    /// What was there before a change; cleaned in the same way.
    pub before: Option<Value>,
    /// What it was done to, for [`AccessKeys::erase_target`].
    pub target_id: Option<String>,
    /// How it ended, if the status does not say so.
    pub outcome: Option<Outcome>,
    /// The code of the error, if the answer is no `ApiError`.
    pub error_code: Option<String>,
}

/// Without what was asked and what was there before, which can be personal data.
impl std::fmt::Debug for Note {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Note")
            .field("action", &self.action)
            .field("outcome", &self.outcome)
            .field("error_code", &self.error_code)
            .finish_non_exhaustive()
    }
}

/// The [`Note`] of a request, in its extensions.
#[derive(Clone, Default)]
pub struct CallNote(Arc<Mutex<Note>>);

/// Without the note: it can hold personal data.
impl std::fmt::Debug for CallNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CallNote(..)")
    }
}

impl CallNote {
    /// Changes the note.
    pub fn set(&self, change: impl FnOnce(&mut Note)) {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn take(&self) -> Note {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The state of a limit, for the headers.
#[derive(Clone, Copy)]
struct Quota {
    limit: u32,
    used: i64,
    reset: u64,
}

impl Quota {
    fn is_over(self) -> bool {
        self.used > i64::from(self.limit)
    }

    fn put(self, headers: &mut HeaderMap) {
        let left = i64::from(self.limit).saturating_sub(self.used).max(0);
        headers.insert(LIMIT, HeaderValue::from(self.limit));
        headers.insert(REMAINING, HeaderValue::from(left));
        headers.insert(RESET, HeaderValue::from(self.reset));
    }
}

/// Why a known key was refused.
#[derive(Clone, Copy)]
enum Refusal {
    Revoked,
    Expired,
    Orphaned,
    Suspended,
    Limited(Quota),
    Surface,
    Permission,
}

impl Refusal {
    fn outcome(self) -> Outcome {
        match self {
            Self::Revoked | Self::Expired | Self::Orphaned | Self::Suspended => Outcome::AuthFailed,
            Self::Limited(_) => Outcome::RateLimited,
            Self::Surface | Self::Permission => Outcome::Denied,
        }
    }

    fn error(self) -> ApiError {
        let (status, code, text) = match self {
            Self::Revoked => (401, "api_key_revoked", "This API key was revoked"),
            Self::Expired => (401, "api_key_expired", "This API key has expired"),
            Self::Orphaned => (
                401,
                "api_key_orphaned",
                "The creator of this API key lost access",
            ),
            Self::Suspended => (403, "workspace_suspended", "The workspace is suspended"),
            Self::Limited(quota) => return limited(quota),
            Self::Surface => (
                403,
                "key_surface_not_allowed",
                "This API key does not work here",
            ),
            Self::Permission => (403, "insufficient_scope", "This API key may not do this"),
        };
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
        ApiError::new(status, code, text)
    }
}

fn limited(quota: Quota) -> ApiError {
    ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "Too many requests",
    )
    .retry_after(quota.reset)
}

/// What the guard found out before the handler.
enum Checked {
    /// The creator, and what is left of the key's own limit.
    Passed(Holder, Quota),
    /// And the limit to tell of: the one that is used up, or the key's own.
    Refused(Refusal, Quota),
}

impl KeyGuard {
    /// The guard of the routes of one surface. `counters` holds the limits, so that every process counts together.
    /// `client_ip_header` is the header in which the reverse proxy sets the address of the client.
    #[must_use]
    pub fn new(
        keys: AccessKeys,
        db: Db,
        counters: Arc<dyn KeyValue>,
        surface: Surface,
        limits: KeyLimits,
        client_ip_header: impl Into<String>,
    ) -> Self {
        Self(Arc::new(Inner {
            keys,
            db,
            counters,
            limits,
            surface,
            client_ip_header: client_ip_header.into(),
            issuer: GrantIssuer::new_for_guard(),
        }))
    }

    async fn count(&self, what: &str, who: &str, limit: u32) -> Result<Quota, ApiError> {
        let (window, reset) = window();
        let used = self
            .0
            .counters
            .incr(&format!("access_keys:{what}:{who}:{window}"), 1, WINDOW * 2)
            .await
            .map_err(kv_error)?;
        Ok(Quota { limit, used, reset })
    }

    /// The answer to a token that names no key. It writes no line: there is no key to write it for.
    async fn unknown(&self, ip: &str) -> Result<Response, ApiError> {
        let limit = self.0.limits.unknown_per_client;
        let quota = self.count("unknown", &client_network(ip), limit).await?;
        if quota.is_over() {
            return Err(limited(quota));
        }
        let error = ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Invalid API key",
        );
        Ok(challenge(error.into_response()))
    }

    async fn find(&self, hash: &[u8; 32]) -> Result<Option<Key>, ApiError> {
        let mut conn = self.0.db.pool().acquire().await.map_err(db_error)?;
        self.0.keys.find(&mut conn, hash).await.map_err(db_error)
    }

    async fn creator(&self, key: &Key) -> Result<Option<Holder>, ApiError> {
        let mut conn = self.0.db.pool().acquire().await.map_err(db_error)?;
        let access = &self.0.keys.access;
        let found = access
            .holders(&mut conn, key.workspace, &[key.created_by])
            .await;
        let mut found = found.map_err(|error| failure(&error.into()))?;
        Ok(found.remove(&key.created_by))
    }

    /// Everything about a key that needs no route. Its own limit comes first, so that a program that goes on with an
    /// ended key is slowed down too, and the limit of the workspace last, so that keys that do not work use up nothing
    /// of it. No connection is held while it counts: the counters can need one themselves.
    async fn check(&self, key: &Key) -> Result<Checked, ApiError> {
        let limits = self.0.limits;
        let id = key.id.to_string();
        let own = self.count("key", &id, limits.per_key).await?;
        if own.is_over() {
            return Ok(Checked::Refused(Refusal::Limited(own), own));
        }
        if key.revoked_at.is_some() {
            return Ok(Checked::Refused(Refusal::Revoked, own));
        }
        if key.expires_at <= Utc::now() {
            return Ok(Checked::Refused(Refusal::Expired, own));
        }
        let creator = self.creator(key).await?;
        let Some(creator) = creator.filter(|creator| self.0.keys.manages(creator)) else {
            return Ok(Checked::Refused(Refusal::Orphaned, own));
        };
        if creator.status == WorkspaceStatus::Suspended {
            return Ok(Checked::Refused(Refusal::Suspended, own));
        }
        if !key.surfaces.contains(&self.0.surface) {
            return Ok(Checked::Refused(Refusal::Surface, own));
        }
        let workspace = key.workspace.as_uuid().to_string();
        let all = self
            .count("workspace", &workspace, limits.per_workspace)
            .await?;
        if all.is_over() {
            return Ok(Checked::Refused(Refusal::Limited(all), all));
        }
        Ok(Checked::Passed(creator, own))
    }

    fn line(&self, key: &Key, action: String, ip: String) -> Line {
        Line {
            workspace: key.workspace,
            key: key.id,
            actor: key.created_by,
            surface: self.0.surface,
            action,
            outcome: Outcome::Error,
            error_code: None,
            status: None,
            args: None,
            before: None,
            target_id: None,
            took: Duration::ZERO,
            ip,
        }
    }

    /// Writes a line in a task of its own: a caller who hangs up meanwhile does not take it along. A line for which
    /// there is a `said` is written only by the first who says it within a minute.
    async fn record(&self, line: Line, said: Option<String>) {
        let inner = self.0.clone();
        let write = async move {
            if let Some(said) = said {
                let first = inner.counters.set_if_absent(&said, b"1", WINDOW * 2).await;
                if !first.unwrap_or(true) {
                    return;
                }
            }
            inner.keys.write(inner.db.pool(), &line).await;
        };
        if let Err(error) = tokio::spawn(write.in_current_span()).await {
            tracing::error!(%error, "a call with a key was not logged");
        }
    }

    /// Answers a refusal, and writes one line for all that are alike within a minute.
    async fn refuse(&self, mut line: Line, refusal: Refusal) -> Response {
        let error = refusal.error();
        line.outcome = refusal.outcome();
        line.error_code = Some(error.code.to_owned());
        line.status = Some(error.status.as_u16());
        let (window, _) = window();
        let mut said = format!("access_keys:said:{}:{}:{window}", line.key, error.code);
        if line.outcome == Outcome::Denied {
            // Each thing that was tried has its line. The key's own limit bounds how many: it was counted before.
            let digest = Sha256::digest(fit_action(&line.action).as_bytes());
            let _ = write!(said, ":{}", URL_SAFE_NO_PAD.encode(digest));
        }
        self.record(line, Some(said)).await;
        let response = error.into_response();
        if response.status() == StatusCode::UNAUTHORIZED {
            return challenge(response);
        }
        response
    }

    /// Notes the use, at most once a minute. The call goes on if that fails.
    async fn touch(&self, key: &Key, ip: &str) {
        let recent = |at| Utc::now().signed_duration_since(at).num_seconds() < 60;
        if key.last_used_at.is_some_and(recent) {
            return;
        }
        let done = kit_db::sqlx::query(
            "UPDATE access_keys.keys SET last_used_at = now(), last_used_ip = $2
              WHERE id = $1 AND NOT creator_gone
                AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
        )
        .bind(key.id)
        .bind(ip)
        .execute(self.0.db.pool())
        .await;
        if let Err(error) = done {
            let error = kit_db::Redacted(&error);
            tracing::warn!(key = %key.id, %error, "the use of a key was not noted");
        }
    }

    async fn pass(
        &self,
        key: Key,
        permissions: BTreeSet<String>,
        line: Line,
        mut req: Request,
        next: Next,
    ) -> Response {
        self.touch(&key, &line.ip).await;
        let note = CallNote::default();
        req.extensions_mut().insert(note.clone());
        req.extensions_mut().insert(Principal {
            user_id: Some(key.created_by.to_string()),
            permissions,
            via_token: true,
        });
        req.extensions_mut().insert(KeyCaller {
            key: key.id,
            workspace: key.workspace,
            creator: key.created_by,
            surface: self.0.surface,
            name: key.name,
            grant: Arc::new(ScopeGrant::issue(&self.0.issuer, key.workspace)),
        });
        let mut call = Running {
            guard: self.clone(),
            note,
            started: Instant::now(),
            line: Some(line),
        };
        let response = next.run(req).await;
        let code = response.extensions().get::<ErrorCode>().map(|code| code.0);
        if matches!(code, Some("permission_denied" | "session_required"))
            && let Some(line) = call.noted(Outcome::Denied)
        {
            return self.refuse(line, Refusal::Permission).await;
        }
        if let Some(line) = call.finish(response.status(), code) {
            // Before the answer leaves: what a program was told has happened can be read in the log.
            self.record(line, None).await;
        }
        response
    }
}

/// A call that has begun. Dropped without an answer, because the caller hung up or the handler panicked, it still
/// writes its line: the handler may have changed something by then.
struct Running {
    guard: KeyGuard,
    note: CallNote,
    started: Instant,
    line: Option<Line>,
}

impl Running {
    fn finish(&mut self, status: StatusCode, code: Option<&'static str>) -> Option<Line> {
        let mut line = self.noted(outcome_of(status))?;
        line.status = Some(status.as_u16());
        line.error_code = line.error_code.or_else(|| code.map(str::to_owned));
        Some(line)
    }

    /// The line with what the handler said. `None` when it was taken before.
    fn noted(&mut self, outcome: Outcome) -> Option<Line> {
        let mut line = self.line.take()?;
        let note = self.note.take();
        let action = note.action.filter(|said| !fit_action(said).is_empty());
        line.action = action.unwrap_or(line.action);
        line.outcome = note.outcome.unwrap_or(outcome);
        line.error_code = note.error_code;
        line.args = note.args;
        line.before = note.before;
        line.target_id = note.target_id;
        line.took = self.started.elapsed();
        Some(line)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(mut line) = self.noted(Outcome::Error) else {
            return;
        };
        line.error_code = Some("no_answer".to_owned());
        let guard = self.guard.clone();
        // No runtime: the server is stopping, and there is nothing to write with.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { guard.record(line, None).await });
        }
    }
}

const fn outcome_of(status: StatusCode) -> Outcome {
    match status.as_u16() {
        ..400 => Outcome::Ok,
        403 => Outcome::Denied,
        429 => Outcome::RateLimited,
        _ => Outcome::Error,
    }
}

/// Middleware for the routes of one surface: only a request with a key that works there gets through.
///
/// It sets the [`Principal`] of the creator with what the key may do now, a [`KeyCaller`] and a [`CallNote`], and
/// writes a line to the log before the answer leaves. A route that names a permission the key does not have answers
/// `insufficient_scope`. Put it on the router with `layer`, so that the line can name the matched route.
///
/// - The permissions of the [`Principal`] are those in the workspace of the key. Routes that check a permission of the
///   same name for the whole application, such as those of staff, do not belong under it.
/// - The layer also covers the answer to unknown paths of its router. Merge that router into the one for people and not
///   the other way round, or give the application a fallback of its own: else a browser at an unknown path is asked for
///   a key.
pub async fn key_layer(State(guard): State<KeyGuard>, req: Request, next: Next) -> Response {
    match admit(&guard, req, next).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn admit(guard: &KeyGuard, req: Request, next: Next) -> Result<Response, ApiError> {
    let ip = client_ip(req.headers(), &guard.0.client_ip_header);
    let format = guard.0.keys.policy.format;
    let Some(hash) = bearer(req.headers()).and_then(|token| format.hash(token)) else {
        return guard.unknown(&ip).await;
    };
    let Some(key) = guard.find(&hash).await? else {
        return guard.unknown(&ip).await;
    };
    let line = guard.line(&key, action_of(&req), ip);
    match guard.check(&key).await? {
        Checked::Refused(refusal, quota) => {
            Ok(with_quota(guard.refuse(line, refusal).await, quota))
        }
        Checked::Passed(creator, quota) => {
            let permissions = guard.0.keys.effective(&key, &creator);
            let passed = guard.pass(key, permissions, line, req, next).await;
            Ok(with_quota(passed, quota))
        }
    }
}

fn with_quota(mut response: Response, quota: Quota) -> Response {
    quota.put(response.headers_mut());
    response
}

/// Middleware for every other route: a request with a key of this application answers 403 `token_not_allowed`, so
/// that a program learns at once that it calls the wrong place. Other bearer tokens pass.
pub async fn refuse_keys(State(format): State<KeyFormat>, req: Request, next: Next) -> Response {
    let claims = |value: &HeaderValue| {
        value
            .to_str()
            .ok()
            .and_then(bearer_of)
            .is_some_and(|token| format.claims(token))
    };
    if req
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .any(claims)
    {
        let text = "API keys do not work here";
        return ApiError::new(StatusCode::FORBIDDEN, "token_not_allowed", text).into_response();
    }
    next.run(req).await
}

/// The one bearer token of a request.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut sent = headers.get_all(header::AUTHORIZATION).iter();
    match (sent.next(), sent.next()) {
        (Some(only), None) => bearer_of(only.to_str().ok()?),
        _ => None,
    }
}

fn bearer_of(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Method and matched route. Never the path itself, which can hold personal data.
fn action_of(req: &Request) -> String {
    let route = req.extensions().get::<MatchedPath>();
    let route = route.map_or("(no route)", MatchedPath::as_str);
    format!("{} {route}", req.method())
}

/// Says with a 401 which kind of credentials is wanted.
fn challenge(mut response: Response) -> Response {
    const WANTED: HeaderValue =
        HeaderValue::from_static(r#"Bearer realm="api", error="invalid_token""#);
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, WANTED);
    response
}

/// The number of the current minute and the seconds until the next one.
fn window() -> (u64, u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let length = WINDOW.as_secs();
    (now / length, length - now % length)
}

fn failure(error: &KeyError) -> ApiError {
    ApiError::logged("access keys error", error)
}

fn db_error(error: kit_db::sqlx::Error) -> ApiError {
    failure(&error.into())
}

fn kv_error(error: KvError) -> ApiError {
    // Its `Debug` leaves out what the database quoted; its `Display` says less.
    ApiError::logged("access keys counter error", format!("{error:?}"))
}
