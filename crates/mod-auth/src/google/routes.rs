//! The HTTP surface: start, callback, link status and unlink.

use super::{
    next::{safe_next, with_param},
    *,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct StartQuery {
    /// Same-origin relative path to return to (single leading `/`); anything else is ignored.
    pub next: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    /// Set by Google when the user refused or the request was rejected.
    pub error: Option<String>,
}

crate::model::redacted_debug! {
    CallbackQuery { error }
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
    let next = axum::extract::Query::<StartQuery>::try_from_uri(req.uri())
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
        Some(session::customer(&req)?.user_id)
    } else {
        None
    };
    if ratelimit::hit_client(auth, req.headers(), "google-start", 3600, 30)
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
    let id = kit_db::new_id();
    let sealed = crypto::seal_verifier(&auth.config().server_key, id, &verifier).map_err(|e| {
        tracing::error!(error = %e, "google sign-in could not be sealed");
        ApiError::internal()
    })?;
    kit_db::sqlx::query(
        "INSERT INTO auth.google_logins
            (id, state_hash, browser_hash, nonce_hash, verifier_sealed, purpose, user_id, next_path, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(state_hash(auth, &state))
    .bind(crypto::sha256(browser.as_bytes()))
    .bind(nonce_hash(auth, &nonce))
    .bind(sealed)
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
    /// The raw token of the new session.
    SignedIn(String),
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
        Ok(Done::SignedIn(token)) => {
            let [a, b] = session::session_cookies(&auth, &token, "customer").0;
            let mut location = String::from("/panel/login/done");
            if let Some(n) = &ctx.next {
                location = with_param(&location, "next", n);
            }
            let mut cookies = vec![a.1, b.1];
            cookies.extend(clear);
            redirect(&location, cookies)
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
    let ip = ratelimit::client_tag(auth, headers);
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
    type Claimed = (Uuid, String, Option<Uuid>, Vec<u8>, Vec<u8>, Option<String>);
    let claimed: Option<Claimed> = kit_db::sqlx::query_as(
        "UPDATE auth.google_logins SET consumed_at = now()
         WHERE state_hash = $1 AND browser_hash = $2 AND consumed_at IS NULL AND expires_at > now()
         RETURNING id, purpose, user_id, nonce_hash, verifier_sealed, next_path",
    )
    .bind(state_hash(auth, state))
    .bind(crypto::sha256(browser.as_bytes()))
    .fetch_optional(auth.db().pool())
    .await
    .map_err(dbf)?;
    let Some((id, purpose, link_user, nonce_digest, verifier_sealed, next)) = claimed else {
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

    // A link must finish in a session of the customer who started it.
    let linking = if ctx.link {
        let token =
            session::cookie(headers, session::SESSION_COOKIE).ok_or("google_state_invalid")?;
        match session::lookup(auth, token, headers).await {
            Ok(Some((info, _))) if info.kind == "customer" && Some(info.user_id) == link_user => {
                Some(info)
            }
            _ => return Err("google_state_invalid"),
        }
    } else {
        None
    };

    let verifier = crypto::open_verifier(&auth.config().server_key, id, &verifier_sealed)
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

    if let Some(session) = linking {
        link(auth, &session, &who).await.map(|()| Done::Linked)
    } else {
        sign_in(auth, headers, &who).await.map(Done::SignedIn)
    }
}

/// Sign-in with a verified Google identity. The identity is the `sub`; the e-mail only seeds a
/// brand-new account (when Google hosts it) and never attaches the Google identity to an existing one. Returns the raw
/// token of the session, opened on the same transaction.
async fn sign_in(auth: &Auth, headers: &HeaderMap, who: &Verified) -> Result<String, &'static str> {
    let mut tx = auth.db().pool().begin().await.map_err(dbf)?;
    // A statement of its own: the next one must see an unlink that this lock waited for.
    crate::account::lock_owner(&mut tx, "google", &who.sub)
        .await
        .map_err(|_| "google_failed")?;
    let existing: Option<(Uuid, String)> = kit_db::sqlx::query_as(
        "SELECT i.user_id, u.status FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
         WHERE i.kind = 'google' AND i.value = $1 FOR SHARE OF u",
    )
    .bind(&who.sub)
    .fetch_optional(&mut *tx)
    .await
    .map_err(dbf)?;
    if let Some((user, status)) = existing {
        if status != "active" {
            return Err("account_blocked");
        }
        if crate::account::is_staff(&mut tx, user).await.map_err(dbf)? {
            return Err("staff_not_allowed");
        }
        return open_session(auth, headers, tx, user).await;
    }
    // New sub. Any account (customer, blocked, staff) that already owns this e-mail keeps it:
    // the person signs in the usual way and links Google from the profile. An account that has this
    // `sub` by now was made by the same person's sign-in on another device.
    let taken = email_taken(&mut tx, &who.email, &who.sub)
        .await
        .map_err(dbf)?;
    if taken {
        return Err("google_account_exists");
    }
    let Some((user, created)) =
        crate::account::find_or_create_customer(&mut tx, "google", &who.sub, who.name.as_deref())
            .await
            .map_err(|_| "google_failed")?
    else {
        return Err("account_blocked");
    };
    // An account found after all was made or linked by another request of the same person meanwhile: it
    // has the e-mail that request gave it.
    if !created || !who.email_hosted {
        return open_session(auth, headers, tx, user).await;
    }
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
    open_session(auth, headers, tx, user).await
}

/// Whether `email` belongs to an account that does not have the Google account `sub`.
async fn email_taken(
    conn: &mut kit_db::sqlx::PgConnection,
    email: &str,
    sub: &str,
) -> Result<bool, kit_db::sqlx::Error> {
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.identities e WHERE e.kind = 'email' AND e.value = $1
                          AND NOT EXISTS (SELECT 1 FROM auth.identities g WHERE g.user_id = e.user_id
                                             AND g.kind = 'google' AND g.value = $2))
             OR EXISTS (SELECT 1 FROM auth.staff_credentials WHERE email = $1)",
    )
    .bind(email)
    .bind(sub)
    .fetch_one(conn)
    .await
}

/// Opens the customer session on the sign-in's transaction and commits both.
async fn open_session(
    auth: &Auth,
    headers: &HeaderMap,
    mut tx: kit_db::sqlx::Transaction<'static, kit_db::sqlx::Postgres>,
    user: Uuid,
) -> Result<String, &'static str> {
    let token = session::create(&mut tx, auth, user, "customer", headers)
        .await
        .map_err(|_| "google_failed")?;
    tx.commit().await.map_err(dbf)?;
    Ok(token)
}

/// Links a verified Google identity to a signed-in customer.
///
/// A linked account is a way in, like a phone or an e-mail, so the rules of the contact change
/// apply: the session is checked again under the user row's lock (talking to Google took time, and
/// the owner may have ended it), a customer at KYC level 2 is refused, the other sessions end, and
/// the e-mail on file gets a notice.
async fn link(auth: &Auth, by: &SessionInfo, who: &Verified) -> Result<(), &'static str> {
    let user = by.user_id;
    let mut tx = auth.db().pool().begin().await.map_err(dbf)?;
    session::lock_open(auth, &mut tx, user, by.id)
        .await
        .map_err(|e| {
            if e.status == StatusCode::UNAUTHORIZED {
                "google_state_invalid"
            } else {
                "google_failed"
            }
        })?;
    if crate::account::is_staff(&mut tx, user).await.map_err(dbf)? {
        return Err("staff_not_allowed");
    }
    crate::contact::ensure_unlocked(auth, &mut tx, user)
        .await
        .map_err(|e| e.code)?;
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
    session::end(auth, &mut tx, user, Some(by.id))
        .await
        .map_err(|_| "google_failed")?;
    crate::contact::queue_notice(&mut tx, user, "google", None)
        .await
        .map_err(|_| "google_failed")?;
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
            "telegram" => auth.sign_in_bot().is_some(),
            _ => false,
        })
        .count())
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
    let user = session::customer(&req)?.user_id;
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
/// sign in. The user row is locked so two unlinks cannot both pass the check. The other sessions
/// end: one of them may have been opened with the Google account.
pub(crate) async fn unlink<S>(State(state): State<S>, req: Request) -> Result<StatusCode, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    if auth.0.google.is_none() {
        return Err(unavailable());
    }
    let who = session::customer(&req)?;
    let user = who.user_id;
    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    session::lock_open(&auth, &mut tx, user, who.id).await?;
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
    session::end(&auth, &mut tx, user, Some(who.id)).await?;
    tx.commit().await.map_err(session::db_err)?;
    tracing::info!(user_id = %user, "google account unlinked");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, reason = "a failed test should panic")]
    use super::*;

    #[tokio::test]
    async fn an_email_is_not_taken_by_the_account_of_the_same_google_user() {
        let t = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let mut conn = t.db().pool().acquire().await.expect("connection");
        kit_db::sqlx::raw_sql(
            "WITH u AS (INSERT INTO auth.users (id) VALUES (gen_random_uuid()) RETURNING id)
             INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
             SELECT gen_random_uuid(), u.id, k, v, now()
               FROM u, (VALUES ('google', 'sub-1'), ('email', 'ana@example.com')) i (k, v)",
        )
        .execute(&mut *conn)
        .await
        .expect("account");
        for (email, sub, taken) in [
            ("ana@example.com", "sub-1", false),
            ("ana@example.com", "sub-2", true),
            ("new@example.com", "sub-2", false),
        ] {
            let got = email_taken(&mut conn, email, sub).await.expect("lookup");
            assert_eq!(got, taken, "{email} {sub}");
        }
    }
}
