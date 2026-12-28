//! Members: sign-in with a password, the code after it, and the reset by mail.

#[path = "support/source_roles.rs"]
mod source_roles;

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Router,
    body::Body,
    http::{HeaderMap, HeaderValue, Request, StatusCode, header},
    middleware::from_fn_with_state,
    response::IntoResponse,
    routing::get,
};
use kit_db::{
    Uuid,
    sqlx::{self, PgPool},
    testing::TestDb,
};
use kit_http::ApiError;
use mod_auth::{
    AppMeta, Auth, AuthConfig, BackupCodes, Branding, MEMBER_DEVICE_COOKIE,
    MEMBER_PASSWORD_RESET_REQUESTED, MEMBER_SECOND_STEP_LOCKED, MemberAuth, MemberPassword,
    MemberPasswordMail, MemberSession, MemberSignIn, MemorySender, OtpPolicy, SecondProof,
    SessionInfo,
};
use tower::ServiceExt;

const EMAIL: &str = "sara@example.com";
const PASSWORD: &str = "a long pássword";
/// The scrypt parameters of the import over "Pássword 12", computed with another implementation.
const IMPORTED: &str = "00112233445566778899aabbccddeeff:3032d35f6dd2bfc9a8f1556bf5ab2ca05c47109dcb373fa1a0e10604aaa7b1fb690571e84a47eed07e7f3c0b38052014a53de71a80f7e5ca1096ed638a178641";

struct Env {
    db: TestDb,
    auth: Auth,
    member: MemberAuth,
}

async fn env() -> Env {
    let db = source_roles::test_db().await;
    kit_jobs::migrate(db.db().pool()).await.expect("kit_jobs");
    let cfg = AuthConfig {
        server_key: [7u8; 32],
        production: false,
        secure_cookies: true,
        session_days: 30,
        otp: OtpPolicy::default(),
        otp_channels: vec!["email".into()],
        app: AppMeta {
            name: "Test".into(),
            version: "0".into(),
        },
        branding: Branding {
            name: "Test Brand".into(),
            logo: None,
        },
        locales: vec!["fa".into()],
        features: BTreeMap::new(),
        known_permissions: vec!["admin.access".into()],
        client_ip_header: "x-real-ip".into(),
        telegram: None,
    };
    let auth = Auth::new(db.db().clone(), cfg, Arc::new(MemorySender::default())).expect("auth");
    let member = MemberAuth::new(auth.clone());
    Env { db, auth, member }
}

/// The headers of a browser at `ip` with these cookies.
fn from(ip: &str, cookies: &[(String, String)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-real-ip", ip.parse().expect("ip"));
    if !cookies.is_empty() {
        let pairs: Vec<String> = cookies.iter().map(|(k, v)| format!("{k}={v}")).collect();
        headers.insert(header::COOKIE, pairs.join("; ").parse().expect("cookie"));
    }
    headers
}

fn home() -> HeaderMap {
    from("203.0.113.5", &[])
}

/// The cookies of a new session, by name.
fn cookies(session: MemberSession) -> Vec<(String, String)> {
    let response = session.into_cookies().into_response();
    let of = |v: &HeaderValue| {
        let text = v.to_str().expect("ascii").to_owned();
        let (pair, attributes) = text.split_once("; ").expect("attributes");
        let (name, value) = pair.split_once('=').expect("a pair");
        assert!(attributes.contains("Secure") && attributes.contains("SameSite=Lax"));
        assert_eq!(
            attributes.contains("HttpOnly"),
            name != "csrftoken",
            "{name}"
        );
        (name.to_owned(), value.to_owned())
    };
    let all = response.headers().get_all(header::SET_COOKIE);
    all.iter().map(of).collect()
}

fn signed_in(step: MemberSignIn) -> MemberSession {
    match step {
        MemberSignIn::Session(session) => session,
        MemberSignIn::SecondStep { .. } => panic!("asks for a code"),
    }
}

fn challenge(step: MemberSignIn) -> String {
    match step {
        MemberSignIn::SecondStep {
            challenge,
            expires_in,
        } => {
            assert_eq!(expires_in, 600);
            challenge
        }
        MemberSignIn::Session(_) => panic!("asks for no code"),
    }
}

/// Status and code of a refusal, with the code of the field if it names one.
fn refusal<T: std::fmt::Debug>(r: Result<T, ApiError>) -> (StatusCode, String) {
    let e = r.expect_err("refused");
    let field = e.fields.values().flatten().next();
    let code = field.cloned().unwrap_or_else(|| e.code.to_owned());
    (e.status, code)
}

fn unprocessable(code: &str) -> (StatusCode, String) {
    (StatusCode::UNPROCESSABLE_ENTITY, code.to_owned())
}

fn limited() -> (StatusCode, String) {
    (StatusCode::TOO_MANY_REQUESTS, "rate_limited".to_owned())
}

impl Env {
    fn pool(&self) -> &PgPool {
        self.db.db().pool()
    }

    async fn run(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(self.pool()).await.expect(sql);
    }

    async fn number(&self, sql: &'static str) -> i64 {
        let n = sqlx::query_scalar(sql).fetch_one(self.pool()).await;
        n.expect(sql)
    }

    async fn register(&self, email: &str, password: &MemberPassword) -> Uuid {
        let mut tx = self.pool().begin().await.expect("tx");
        let made = self.member.register(&mut tx, email, Some("Sara"), password);
        let user = made.await.expect("register").expect("a new address");
        tx.commit().await.expect("commit");
        user
    }

    async fn sara(&self) -> Uuid {
        let password = MemberPassword::new(PASSWORD).await.expect("hash");
        self.register(EMAIL, &password).await
    }

    async fn sign_in(&self, password: &str) -> Result<MemberSignIn, ApiError> {
        self.member.sign_in(EMAIL, password, &home()).await
    }

    /// Signs in without a code and returns what the session layer makes of the cookies.
    async fn session(&self) -> SessionInfo {
        let session = signed_in(self.sign_in(PASSWORD).await.expect("sign in"));
        self.whoami(&cookies(session)).await.expect("a session")
    }

    async fn whoami(&self, cookies: &[(String, String)]) -> Option<SessionInfo> {
        let seen: Arc<std::sync::Mutex<Option<SessionInfo>>> = Arc::default();
        let kept = seen.clone();
        let handler = move |info: Option<Extension<SessionInfo>>| async move {
            *kept.lock().expect("kept") = info.map(|i| i.0);
        };
        let app: Router = Router::new()
            .route("/", get(handler))
            .layer(from_fn_with_state(
                self.auth.clone(),
                mod_auth::session_layer,
            ));
        let mut request = Request::builder().body(Body::empty()).expect("request");
        *request.headers_mut() = from("203.0.113.5", cookies);
        app.oneshot(request).await.expect("response");
        seen.lock().expect("seen").take()
    }

    /// Turns the authenticator on; the secret and the backup codes.
    async fn enrol(&self, session: &SessionInfo) -> (Vec<u8>, Vec<String>) {
        let begun = self.member.begin_totp(session, PASSWORD).await;
        let secret = base32_decode(&begun.expect("begin").secret);
        let codes = self.member.confirm_totp(session, &totp(&secret)).await;
        // The code that confirmed it is spent; the tests do not wait for the next one.
        self.forget_step().await;
        (secret, codes.map(BackupCodes::into_codes).expect("confirm"))
    }

    async fn forget_step(&self) {
        self.run("UPDATE auth.member_totp SET last_step = 0").await;
    }

    async fn second_step(
        &self,
        challenge: &str,
        proof: SecondProof,
    ) -> Result<MemberSession, ApiError> {
        self.member
            .second_step(challenge, &proof, false, &home())
            .await
    }

    async fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        sqlx::query_scalar("SELECT payload FROM kit_jobs.jobs WHERE kind = $1 ORDER BY id")
            .bind(kind)
            .fetch_all(self.pool())
            .await
            .expect("events")
    }

    /// Asks for a reset and makes its mail, as the host's handler does.
    async fn reset_mail(&self) -> MemberPasswordMail {
        let asked = self.member.request_password_reset(EMAIL, &home()).await;
        asked.expect("request");
        let events = self.events(MEMBER_PASSWORD_RESET_REQUESTED).await;
        let (user, at) = request_of(events.last().expect("an event"));
        let mail = self.member.password_reset_mail(user, at).await;
        mail.expect("mail").expect("a token")
    }
}

type Time = chrono::DateTime<chrono::Utc>;

fn request_of(event: &serde_json::Value) -> (Uuid, Time) {
    let text = |key: &str| event[key].as_str().expect("text").to_owned();
    let at = text("requested_at").parse().expect("time");
    (text("user_id").parse().expect("id"), at)
}

/// Independent TOTP implementation (RFC 6238).
fn totp(secret: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let step = chrono::Utc::now().timestamp() / 30;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("key");
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let at = usize::from(h[19] & 0xf);
    let word = u32::from_be_bytes([h[at] & 0x7f, h[at + 1], h[at + 2], h[at + 3]]);
    format!("{:06}", word % 1_000_000)
}

/// Six digits that are not accepted now, nor in the steps around it.
fn wrong_totp(secret: &[u8]) -> SecondProof {
    // The right codes of three steps leave plenty of others; this one is as far away as can be.
    let right: u32 = totp(secret).parse().expect("digits");
    SecondProof::Totp(format!("{:06}", (right + 500_000) % 1_000_000))
}

fn base32_decode(text: &str) -> Vec<u8> {
    let (mut bits, mut buffer, mut out) = (0u32, 0u32, Vec::new());
    for c in text.bytes() {
        let digits = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let v = digits.iter().position(|d| *d == c).expect("base32");
        buffer = (buffer << 5) | u32::try_from(v).expect("small");
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buffer >> bits) & 0xff).expect("a byte"));
        }
    }
    out
}

// ------------------------------------------------------------------ password

#[tokio::test]
async fn a_password_opens_a_customer_session() {
    let e = env().await;
    let user = e.sara().await;
    // The address in another case, and the same characters typed in another way.
    let typed = "a long pa\u{301}ssword";
    let step = e.member.sign_in(" Sara@Example.com ", typed, &home()).await;
    let session = signed_in(step.expect("sign in"));
    assert_eq!(session.user(), user);
    let cookies = cookies(session);
    assert_eq!(cookies.len(), 2, "no trusted device");
    let info = e.whoami(&cookies).await.expect("a session");
    assert_eq!((info.user_id, info.kind.as_str()), (user, "customer"));
    assert_eq!(e.events(mod_auth::CUSTOMER_REGISTERED).await.len(), 1);
}

#[tokio::test]
async fn nothing_tells_why_a_sign_in_was_refused() {
    let e = env().await;
    e.sara().await;
    let invalid = unprocessable("credentials_invalid");
    assert_eq!(refusal(e.sign_in("another password").await), invalid);
    assert_eq!(refusal(e.sign_in(&"x".repeat(2000)).await), invalid);
    for unknown in ["nobody@example.com", "no address"] {
        let step = e.member.sign_in(unknown, PASSWORD, &home()).await;
        assert_eq!(refusal(step), invalid);
    }
    for sql in [
        "UPDATE auth.users SET status = 'blocked'",
        "UPDATE auth.users SET status = 'active'; UPDATE auth.identities SET verified_at = NULL",
        "UPDATE auth.identities SET verified_at = now(); DELETE FROM auth.member_passwords",
    ] {
        e.run(sql).await;
        assert_eq!(refusal(e.sign_in(PASSWORD).await), invalid, "{sql}");
    }
}

#[tokio::test]
async fn an_address_has_one_account() {
    let e = env().await;
    e.sara().await;
    let other = MemberPassword::new("some other password")
        .await
        .expect("hash");
    let mut tx = e.pool().begin().await.expect("tx");
    let again = e.member.register(&mut tx, "SARA@example.com", None, &other);
    assert_eq!(again.await.expect("register"), None);
    let bad = e.member.register(&mut tx, "sara", None, &other).await;
    assert_eq!(refusal(bad), unprocessable("email_invalid"));
    tx.commit().await.expect("commit");
    let _ = signed_in(e.sign_in(PASSWORD).await.expect("the first password"));
    let short = MemberPassword::new("1234567").await;
    assert_eq!(refusal(short), unprocessable("password_length"));
}

#[tokio::test]
async fn an_imported_hash_is_replaced_at_the_first_sign_in() {
    let e = env().await;
    let imported = MemberPassword::from_scrypt_hex(IMPORTED).expect("a hash");
    e.register(EMAIL, &imported).await;
    let hash = "SELECT count(*) FROM auth.member_passwords WHERE imported";
    let invalid = unprocessable("credentials_invalid");
    assert_eq!(refusal(e.sign_in("Pássword 13").await), invalid);
    // An address without an account, while there are imported hashes.
    let unknown = e
        .member
        .sign_in("nobody@example.com", PASSWORD, &home())
        .await;
    assert_eq!(refusal(unknown), invalid);
    assert!(e.events(mod_auth::CUSTOMER_REGISTERED).await.is_empty());
    assert_eq!(e.number(hash).await, 1);
    // A wide two and a wide space count as the plain ones.
    let _ = signed_in(e.sign_in("Pássword\u{3000}1２").await.expect("sign in"));
    assert_eq!(e.number(hash).await, 0);
    let argon = "SELECT count(*) FROM auth.member_passwords
                  WHERE password_hash LIKE '$argon2id$%' AND version = 1";
    assert_eq!(e.number(argon).await, 1);
    let _ = signed_in(e.sign_in("Pássword 12").await.expect("with the new hash"));
}

#[tokio::test]
async fn wrong_passwords_are_limited_per_client_and_right_ones_do_not_count() {
    let e = env().await;
    let user = e.sara().await;
    for _ in 0..3 {
        let _ = signed_in(e.sign_in(PASSWORD).await.expect("right"));
    }
    let counted = "SELECT COALESCE(sum(count), 0) FROM auth.rate_limits WHERE key LIKE 'member:%'";
    assert_eq!(e.number(counted).await, 0);
    for _ in 0..10 {
        let wrong = refusal(e.sign_in("wrong password").await);
        assert_eq!(wrong, unprocessable("credentials_invalid"));
    }
    let refused = e.sign_in(PASSWORD).await.expect_err("limited");
    assert_eq!(refused.code, "rate_limited");
    assert!(refused.retry_after.is_some_and(|s| s > 0 && s <= 900));
    // Another client is not held up, and a refused attempt has not counted for it either.
    let elsewhere = from("198.51.100.9", &[]);
    let step = e.member.sign_in(EMAIL, PASSWORD, &elsewhere).await;
    let _ = signed_in(step.expect("from elsewhere"));
    // A new password forgets them.
    let new = MemberPassword::new("a brand new password")
        .await
        .expect("hash");
    let mut tx = e.pool().begin().await.expect("tx");
    let ended = e.member.set_password(&mut tx, user, &new, None).await;
    assert_eq!(ended.expect("set"), 4);
    tx.commit().await.expect("commit");
    let _ = signed_in(e.sign_in("a brand new password").await.expect("again"));
}

#[tokio::test]
async fn many_clients_together_reach_a_limit_that_a_known_network_does_not_feel() {
    let e = env().await;
    e.sara().await;
    let _ = signed_in(e.sign_in(PASSWORD).await.expect("from home"));
    let away = from("198.51.100.9", &[]);
    let step = e.member.sign_in(EMAIL, "wrong password", &away).await;
    assert_eq!(refusal(step), unprocessable("credentials_invalid"));
    // The counter of the address is the one without a client.
    e.run("UPDATE auth.rate_limits SET count = 100 WHERE key ~ '^member:[0-9a-f]+$'")
        .await;
    let third = from("192.0.2.77", &[]);
    let step = e.member.sign_in(EMAIL, PASSWORD, &third).await;
    assert_eq!(refusal(step), limited());
    let _ = signed_in(e.sign_in(PASSWORD).await.expect("from home"));
    // The refused attempt was taken back from the client's own counter.
    let left = "SELECT count(*) FROM auth.rate_limits WHERE key LIKE 'member:%:%' AND count > 0";
    assert_eq!(e.number(left).await, 1);

    // A neighbour at home has a counter of its own, and one with the whole network.
    let neighbour = from("203.0.113.6", &[]);
    let step = e.member.sign_in(EMAIL, "wrong password", &neighbour).await;
    assert_eq!(refusal(step), unprocessable("credentials_invalid"));
    e.run("UPDATE auth.rate_limits SET count = 100 WHERE key LIKE 'member:%:%' AND count > 0")
        .await;
    assert_eq!(refusal(e.sign_in(PASSWORD).await), limited());
}

#[tokio::test]
async fn a_member_changes_the_password_and_keeps_this_session_only() {
    let e = env().await;
    e.sara().await;
    let (here, there) = (e.session().await, e.session().await);
    let new = "a brand new password";
    let change =
        |current: &'static str, new: &'static str| e.member.change_password(&here, current, new);
    assert_eq!(
        refusal(change("wrong one", new).await),
        unprocessable("password_invalid")
    );
    assert_eq!(
        refusal(change(PASSWORD, "short").await),
        unprocessable("password_length")
    );
    assert_eq!(change(PASSWORD, new).await.expect("change"), 1);
    let late = e.member.change_password(&there, new, PASSWORD).await;
    let ended = (StatusCode::UNAUTHORIZED, "not_authenticated".to_owned());
    assert_eq!(refusal(late), ended);
    assert_eq!(
        refusal(e.sign_in(PASSWORD).await),
        unprocessable("credentials_invalid")
    );
    let _ = signed_in(e.sign_in(new).await.expect("sign in"));
    let staff = SessionInfo {
        kind: "staff".into(),
        ..here.clone()
    };
    let refused = refusal(e.member.confirm_password(&staff, new).await);
    assert_eq!(refused.1, "customer_session_required");
}

#[tokio::test]
async fn checks_inside_a_session_are_limited() {
    let e = env().await;
    e.sara().await;
    let here = e.session().await;
    for _ in 0..10 {
        let wrong = e.member.confirm_password(&here, "wrong password").await;
        assert_eq!(refusal(wrong), unprocessable("password_invalid"));
    }
    let right = e.member.confirm_password(&here, PASSWORD).await;
    assert_eq!(refusal(right), limited());
}

#[tokio::test]
async fn only_an_active_account_gets_a_password() {
    let e = env().await;
    let user = e.sara().await;
    e.run("UPDATE auth.users SET status = 'blocked'").await;
    let new = MemberPassword::new("a brand new password")
        .await
        .expect("hash");
    let mut conn = e.pool().acquire().await.expect("conn");
    for id in [user, kit_db::new_id()] {
        let set = e.member.set_password(&mut conn, id, &new, None).await;
        assert_eq!(refusal(set).0, StatusCode::NOT_FOUND);
        let import = e.member.import_totp(&mut conn, id, &[1; 20], &[]).await;
        assert_eq!(refusal(import).0, StatusCode::NOT_FOUND);
    }
}

// ------------------------------------------------------------------ second step

#[tokio::test]
async fn a_code_is_asked_for_once_the_authenticator_is_confirmed() {
    let e = env().await;
    let user = e.sara().await;
    let here = e.session().await;
    let invalid = unprocessable("totp_invalid");
    // Nothing waits for a code yet.
    assert_eq!(
        refusal(e.member.confirm_totp(&here, "123456").await),
        invalid
    );
    let wrong = e.member.begin_totp(&here, "wrong password").await;
    assert_eq!(refusal(wrong), unprocessable("password_invalid"));
    let first = e.member.begin_totp(&here, PASSWORD).await.expect("begin");
    assert!(
        first
            .otpauth_uri
            .starts_with("otpauth://totp/Test%20Brand:sara@example.com?")
    );
    assert!(first.otpauth_uri.contains(&first.secret));
    // Beginning again replaces the secret, and an unconfirmed one is not asked for.
    let second = e.member.begin_totp(&here, PASSWORD).await.expect("again");
    let _ = signed_in(e.sign_in(PASSWORD).await.expect("no code yet"));
    let (first, second) = (base32_decode(&first.secret), base32_decode(&second.secret));
    assert_eq!(
        refusal(e.member.confirm_totp(&here, &totp(&first)).await),
        invalid
    );
    let first_code = totp(&second);
    let codes = e.member.confirm_totp(&here, &first_code).await;
    let codes = codes.expect("confirm").into_codes();
    assert_eq!(codes.len(), 10);
    let taken = refusal(e.member.begin_totp(&here, PASSWORD).await);
    assert_eq!(taken, (StatusCode::CONFLICT, "totp_enabled".to_owned()));

    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    // The code that confirmed it is used up.
    let used = e.second_step(&waiting, SecondProof::Totp(first_code)).await;
    assert_eq!(refusal(used), invalid);
    e.forget_step().await;
    let persian: String = totp(&second)
        .bytes()
        .filter_map(|d| char::from_u32(0x06F0 + u32::from(d - b'0')))
        .collect();
    let done = e.second_step(&waiting, SecondProof::Totp(persian)).await;
    assert_eq!(done.expect("second step").user(), user);
    e.forget_step().await;
    let again = e
        .second_step(&waiting, SecondProof::Totp(totp(&second)))
        .await;
    assert_eq!(refusal(again), unprocessable("challenge_expired"));
}

#[tokio::test]
async fn a_backup_code_works_once() {
    let e = env().await;
    let user = e.sara().await;
    let here = e.session().await;
    let (_, codes) = e.enrol(&here).await;
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let code = SecondProof::BackupCode(codes[0].clone());
    let _ = e
        .second_step(&waiting, code.clone())
        .await
        .expect("first use");
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let invalid = unprocessable("totp_invalid");
    assert_eq!(refusal(e.second_step(&waiting, code).await), invalid);
    let empty = SecondProof::BackupCode("-".into());
    assert_eq!(refusal(e.second_step(&waiting, empty).await), invalid);
    let mut conn = e.pool().acquire().await.expect("conn");
    let status = e.member.totp_status(&mut conn, user).await.expect("status");
    assert_eq!((status.enabled, status.backup_codes_left), (true, 9));

    let fresh = e.member.new_backup_codes(&here, PASSWORD).await;
    let fresh = fresh.expect("new codes").into_codes();
    let old = SecondProof::BackupCode(codes[1].clone());
    assert_eq!(refusal(e.second_step(&waiting, old).await), invalid);
    // Without its dash.
    let new = SecondProof::BackupCode(fresh[0].replace('-', " "));
    let _ = e.second_step(&waiting, new).await.expect("a new code");
}

#[tokio::test]
async fn a_trusted_browser_is_asked_for_the_password_only() {
    let e = env().await;
    let user = e.sara().await;
    let here = e.session().await;
    let (secret, _) = e.enrol(&here).await;
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let proof = SecondProof::Totp(totp(&secret));
    let session = e.member.second_step(&waiting, &proof, true, &home()).await;
    let mut device = cookies(session.expect("second step"));
    device.retain(|(name, _)| name == MEMBER_DEVICE_COOKIE);
    assert_eq!(device.len(), 1);
    let browser = from("198.51.100.9", &device);
    let sign_in = |password: &'static str| e.member.sign_in(EMAIL, password, &browser);
    let _ = signed_in(sign_in(PASSWORD).await.expect("no code"));
    let wrong = refusal(sign_in("wrong password").await);
    assert_eq!(wrong, unprocessable("credentials_invalid"));
    // The trust is for this account.
    let password = MemberPassword::new(PASSWORD).await.expect("hash");
    let other = e.register("omid@example.com", &password).await;
    e.run("UPDATE auth.member_devices SET user_id = (SELECT user_id FROM auth.identities WHERE value = 'omid@example.com')").await;
    challenge(sign_in(PASSWORD).await.expect("a code"));
    e.run("UPDATE auth.member_devices SET user_id = (SELECT user_id FROM auth.identities WHERE value = 'sara@example.com')").await;
    let _ = signed_in(sign_in(PASSWORD).await.expect("no code"));
    // It ends with time, and when the member says so.
    e.run("UPDATE auth.member_devices SET expires_at = now()")
        .await;
    challenge(sign_in(PASSWORD).await.expect("a code"));
    e.run("UPDATE auth.member_devices SET expires_at = now() + interval '1 day'")
        .await;
    let mut conn = e.pool().acquire().await.expect("conn");
    for (account, trusted) in [(other, 0), (user, 1)] {
        let gone = e.member.forget_devices(&mut conn, account).await;
        assert_eq!(gone.expect("forget"), trusted);
    }
    challenge(sign_in(PASSWORD).await.expect("a code"));
}

#[tokio::test]
async fn a_right_password_stays_counted_until_the_code_is_right() {
    let e = env().await;
    e.sara().await;
    let here = e.session().await;
    let (secret, _) = e.enrol(&here).await;
    let mut waiting = String::new();
    for _ in 0..10 {
        waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    }
    assert_eq!(refusal(e.sign_in(PASSWORD).await), limited());
    let proof = SecondProof::Totp(totp(&secret));
    let _ = e.second_step(&waiting, proof).await.expect("second step");
    // One attempt came back.
    challenge(e.sign_in(PASSWORD).await.expect("password"));
    assert_eq!(refusal(e.sign_in(PASSWORD).await), limited());
}

#[tokio::test]
async fn wrong_codes_lock_the_second_step_of_the_account() {
    let e = env().await;
    let user = e.sara().await;
    let here = e.session().await;
    let (secret, codes) = e.enrol(&here).await;
    let invalid = unprocessable("totp_invalid");
    // Over several sign-ins.
    for _ in 0..5 {
        let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
        assert_eq!(
            refusal(e.second_step(&waiting, wrong_totp(&secret)).await),
            invalid
        );
    }
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let right = || SecondProof::Totp(totp(&secret));
    assert_eq!(refusal(e.second_step(&waiting, right()).await), limited());
    let backup = SecondProof::BackupCode(codes[0].clone());
    assert_eq!(refusal(e.second_step(&waiting, backup).await), limited());

    // The next quarter of an hour, and 19 wrong codes in the day so far.
    e.run(
        "DELETE FROM auth.rate_limits WHERE key LIKE 'member-2fa:%';
         UPDATE auth.rate_limits SET count = 19 WHERE key LIKE 'member-2fa-day:%'",
    )
    .await;
    assert!(e.events(MEMBER_SECOND_STEP_LOCKED).await.is_empty());
    assert_eq!(
        refusal(e.second_step(&waiting, wrong_totp(&secret)).await),
        invalid
    );
    let events = e.events(MEMBER_SECOND_STEP_LOCKED).await;
    assert_eq!(events, [serde_json::json!({"user_id": user})]);
    assert_eq!(refusal(e.second_step(&waiting, right()).await), limited());
    assert_eq!(e.events(MEMBER_SECOND_STEP_LOCKED).await.len(), 1);

    // Support turns it off.
    let mut tx = e.pool().begin().await.expect("tx");
    assert!(
        e.member
            .reset_second_step(&mut tx, user)
            .await
            .expect("reset")
    );
    tx.commit().await.expect("commit");
    let gone = e.second_step(&waiting, right()).await;
    assert_eq!(refusal(gone), unprocessable("challenge_expired"));
    let mut conn = e.pool().acquire().await.expect("conn");
    assert!(
        !e.member
            .reset_second_step(&mut conn, user)
            .await
            .expect("again")
    );
    let keys = "SELECT count(*) FROM auth.rate_limits WHERE key LIKE 'member-2fa%'";
    assert_eq!(e.number(keys).await, 0);
}

#[tokio::test]
async fn an_unfinished_sign_in_ends_with_what_it_was_built_on() {
    let e = env().await;
    let user = e.sara().await;
    let here = e.session().await;
    let (secret, _) = e.enrol(&here).await;
    let expired = unprocessable("challenge_expired");
    let unknown = e
        .second_step("no such challenge", wrong_totp(&secret))
        .await;
    assert_eq!(refusal(unknown), expired);
    for (before, after) in [
        ("UPDATE auth.member_challenges SET expires_at = now()", ""),
        (
            "UPDATE auth.users SET status = 'blocked'",
            "UPDATE auth.users SET status = 'active'",
        ),
    ] {
        let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
        e.run(before).await;
        let late = e
            .second_step(&waiting, SecondProof::Totp(totp(&secret)))
            .await;
        assert_eq!(refusal(late), expired, "{before}");
        e.run(after).await;
    }
    // Whoever knew the old password is out, and the trusted browsers are too.
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    e.run(
        "INSERT INTO auth.member_devices (token_hash, user_id, expires_at)
           SELECT 'x', id, now() + interval '1 day' FROM auth.users",
    )
    .await;
    let password = MemberPassword::new("a brand new password")
        .await
        .expect("hash");
    let mut tx = e.pool().begin().await.expect("tx");
    let set = e
        .member
        .set_password(&mut tx, user, &password, Some(here.id));
    assert_eq!(set.await.expect("set"), 0, "the one session is kept");
    tx.commit().await.expect("commit");
    let late = e
        .second_step(&waiting, SecondProof::Totp(totp(&secret)))
        .await;
    assert_eq!(refusal(late), expired);
    assert_eq!(
        e.number("SELECT count(*) FROM auth.member_devices").await,
        0
    );
    challenge(
        e.sign_in("a brand new password")
            .await
            .expect("still asks for a code"),
    );
}

#[tokio::test]
async fn a_member_turns_the_authenticator_off() {
    let e = env().await;
    e.sara().await;
    let here = e.session().await;
    let none = e.member.new_backup_codes(&here, PASSWORD).await;
    assert_eq!(refusal(none).0, StatusCode::NOT_FOUND);
    e.enrol(&here).await;
    let wrong = e.member.disable_totp(&here, "wrong password").await;
    assert_eq!(refusal(wrong), unprocessable("password_invalid"));
    assert!(e.member.disable_totp(&here, PASSWORD).await.expect("off"));
    assert!(!e.member.disable_totp(&here, PASSWORD).await.expect("again"));
    let _ = signed_in(e.sign_in(PASSWORD).await.expect("no code"));
    assert_eq!(
        e.number("SELECT count(*) FROM auth.member_backup_codes")
            .await,
        0
    );
}

#[tokio::test]
async fn an_authenticator_of_another_system_goes_on_working() {
    let e = env().await;
    let user = e.sara().await;
    let secret = b"a secret as another system made it";
    let codes = ["abcDE-12345".to_owned()];
    let mut conn = e.pool().acquire().await.expect("conn");
    let short = e
        .member
        .import_totp(&mut conn, user, b"short", &codes)
        .await;
    assert_eq!(refusal(short), unprocessable("totp_invalid"));
    let empty = e
        .member
        .import_totp(&mut conn, user, secret, &["--".to_owned()])
        .await;
    assert_eq!(refusal(empty), unprocessable("backup_code_invalid"));
    let import = e.member.import_totp(&mut conn, user, secret, &codes).await;
    import.expect("import");
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let proof = SecondProof::Totp(totp(secret));
    let _ = e.second_step(&waiting, proof).await.expect("the code");
    let waiting = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let proof = SecondProof::BackupCode(codes[0].clone());
    let _ = e
        .second_step(&waiting, proof)
        .await
        .expect("the backup code");
}

#[tokio::test]
async fn attempts_at_once_do_not_get_past_the_limit() {
    let e = env().await;
    e.sara().await;
    let here = e.session().await;
    let (secret, _) = e.enrol(&here).await;
    let one = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let two = challenge(e.sign_in(PASSWORD).await.expect("password"));
    let mut tries = tokio::task::JoinSet::new();
    for i in 0..12 {
        let waiting = if i % 2 == 0 { &one } else { &two }.clone();
        let (member, proof) = (e.member.clone(), wrong_totp(&secret));
        tries.spawn(async move {
            let step = member.second_step(&waiting, &proof, false, &home()).await;
            refusal(step).1
        });
    }
    let answers = tries.join_all().await;
    let checked = answers.iter().filter(|a| *a == "totp_invalid").count();
    assert_eq!(checked, 5, "{answers:?}");
}

// ------------------------------------------------------------------ reset

#[tokio::test]
async fn a_forgotten_password_is_set_again_by_mail() {
    let e = env().await;
    let user = e.sara().await;
    let here = e.session().await;
    let (secret, _) = e.enrol(&here).await;
    let mail = e.reset_mail().await;
    assert_eq!((mail.to.as_str(), mail.locale.as_deref()), (EMAIL, None));
    assert!(!format!("{mail:?}").contains(&mail.token) && !format!("{mail:?}").contains(EMAIL));
    let new = "a brand new password";
    let member = &e.member;
    let reset = |token: String, new: &'static str| async move {
        member.reset_password(&token, new, &home()).await
    };
    let short = reset(mail.token.clone(), "short").await;
    assert_eq!(refusal(short), unprocessable("password_length"));
    let wrong = reset("another token".into(), new).await;
    assert_eq!(refusal(wrong), unprocessable("reset_token_invalid"));
    assert_eq!(reset(mail.token.clone(), new).await.expect("reset"), user);
    let twice = reset(mail.token.clone(), new).await;
    assert_eq!(refusal(twice), unprocessable("reset_token_invalid"));
    // It proves the mailbox and not the authenticator, and it ends the sessions.
    let waiting = challenge(e.sign_in(new).await.expect("sign in"));
    let proof = SecondProof::Totp(totp(&secret));
    let _ = e.second_step(&waiting, proof).await.expect("second step");
    let late = refusal(e.member.confirm_totp(&here, "123456").await);
    assert_eq!(late.1, "not_authenticated");
}

#[tokio::test]
async fn a_reset_is_answered_the_same_for_everybody() {
    let e = env().await;
    e.sara().await;
    let member = &e.member;
    let headers = home();
    for email in ["nobody@example.com", EMAIL] {
        let asked = member.request_password_reset(email, &headers).await;
        asked.expect("the same answer");
    }
    assert_eq!(e.events(MEMBER_PASSWORD_RESET_REQUESTED).await.len(), 1);
    e.run("UPDATE auth.users SET status = 'blocked'").await;
    let blocked = member.request_password_reset(EMAIL, &headers).await;
    blocked.expect("the same answer");
    assert_eq!(e.events(MEMBER_PASSWORD_RESET_REQUESTED).await.len(), 1);
    let bad = member.request_password_reset("sara", &headers).await;
    assert_eq!(refusal(bad), unprocessable("email_invalid"));
    // The third request for this address was the last one from here in this hour.
    member
        .request_password_reset(EMAIL, &headers)
        .await
        .expect("third");
    let fourth = member.request_password_reset(EMAIL, &headers).await;
    assert_eq!(refusal(fourth), limited());
}

#[tokio::test]
async fn a_new_request_does_not_bring_an_old_link_back() {
    let e = env().await;
    e.sara().await;
    let old = e.reset_mail().await;
    e.run(
        "UPDATE auth.member_password_resets
            SET token_expires_at = now() - interval '1 minute', expires_at = now() - interval '1 minute'",
    )
    .await;
    let asked = e.member.request_password_reset(EMAIL, &home()).await;
    asked.expect("request");
    let new = "a brand new password";
    let late = e.member.reset_password(&old.token, new, &home()).await;
    assert_eq!(refusal(late), unprocessable("reset_token_invalid"));
}

#[tokio::test]
async fn first_codes_of_an_authenticator_are_limited() {
    let e = env().await;
    e.sara().await;
    let here = e.session().await;
    e.member.begin_totp(&here, PASSWORD).await.expect("begin");
    for _ in 0..10 {
        // No code has letters.
        let wrong = e.member.confirm_totp(&here, "abcdef").await;
        assert_eq!(refusal(wrong), unprocessable("totp_invalid"));
    }
    let eleventh = e.member.confirm_totp(&here, "abcdef").await;
    assert_eq!(refusal(eleventh), limited());
}

#[tokio::test]
async fn a_reset_request_makes_a_mail_only_while_it_stands() {
    let e = env().await;
    let user = e.sara().await;
    let old = e.reset_mail().await;
    let first = request_of(&e.events(MEMBER_PASSWORD_RESET_REQUESTED).await[0]);
    // A handler that runs again: only the newest link works.
    let again = e.member.password_reset_mail(first.0, first.1).await;
    let again = again.expect("mail").expect("a token");
    let new = "a brand new password";
    let headers = home();
    let used = e.member.reset_password(&old.token, new, &headers).await;
    assert_eq!(refusal(used), unprocessable("reset_token_invalid"));
    // A newer request takes the place of the first, whose link works until the new mail is made.
    let asked = e.member.request_password_reset(EMAIL, &headers).await;
    asked.expect("request");
    let late = e.member.password_reset_mail(first.0, first.1).await;
    assert!(late.expect("no error").is_none());
    let done = e.member.reset_password(&again.token, new, &headers).await;
    assert_eq!(done.expect("reset"), user);

    // The change has ended the second request.
    let events = e.events(MEMBER_PASSWORD_RESET_REQUESTED).await;
    let second = request_of(&events[1]);
    let gone = e.member.password_reset_mail(second.0, second.1).await;
    assert!(gone.expect("no error").is_none());

    let mail = e.reset_mail().await;
    e.run("UPDATE auth.users SET status = 'blocked'").await;
    let blocked = e.member.reset_password(&mail.token, new, &headers).await;
    assert_eq!(refusal(blocked), unprocessable("reset_token_invalid"));
}

#[tokio::test]
async fn an_account_without_a_password_gets_one_by_mail() {
    let e = env().await;
    e.sara().await;
    e.run("DELETE FROM auth.member_passwords").await;
    let mail = e.reset_mail().await;
    let done = e
        .member
        .reset_password(&mail.token, PASSWORD, &home())
        .await;
    done.expect("reset");
    let _ = signed_in(e.sign_in(PASSWORD).await.expect("sign in"));
}

// ------------------------------------------------------------------ secrets

#[tokio::test]
async fn debug_output_and_tables_hold_no_secret() {
    let e = env().await;
    e.sara().await;
    let password = MemberPassword::from_scrypt_hex(IMPORTED).expect("a hash");
    assert!(!format!("{password:?}").contains("3032d35f"));
    let step = e.sign_in(PASSWORD).await.expect("sign in");
    let shown = format!("{step:?}");
    let kept = cookies(signed_in(step));
    assert!(
        kept.iter().all(|(_, value)| !shown.contains(value)),
        "{shown}"
    );
    let here = e.whoami(&kept).await.expect("a session");
    let begun = e.member.begin_totp(&here, PASSWORD).await.expect("begin");
    assert!(!format!("{begun:?}").contains(&begun.secret));
    let secret = base32_decode(&begun.secret);
    let codes = e
        .member
        .confirm_totp(&here, &totp(&secret))
        .await
        .expect("confirm");
    let shown = format!("{codes:?}");
    assert!(codes.into_codes().iter().all(|c| !shown.contains(c)));
    let step = e.sign_in(PASSWORD).await.expect("password");
    let shown = format!("{step:?}");
    assert!(!shown.contains(&challenge(step)), "{shown}");
    let clear: bool =
        sqlx::query_scalar("SELECT position($1 IN secret_sealed) > 0 FROM auth.member_totp")
            .bind(secret)
            .fetch_one(e.pool())
            .await
            .expect("sealed");
    assert!(!clear);
}
