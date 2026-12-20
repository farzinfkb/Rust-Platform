#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `kyc.verified` / `kyc.rejected` consumed into customer e-mails (decisions §43, §44).

use std::sync::{Arc, Mutex};

use kit_db::{Uuid, testing::TestDb};
use mod_notify::{CustomerMail, CustomerMailer, MailOutcome, MailSink, NotifyError};
use ports::{
    PgConnection, PortError,
    fx::{FxRequestPort, FxRequestRef},
    kyc::KycPort,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::json;

const NATIONAL_ID: &str = "0013542419";
const CARD: &str = "6037991234567890";

#[derive(Default)]
struct Sink {
    sent: Mutex<Vec<(String, CustomerMail)>>,
    fail: Mutex<Option<NotifyError>>,
}

#[async_trait::async_trait]
impl MailSink for Sink {
    async fn send_mail(&self, to: &str, mail: &CustomerMail) -> Result<(), NotifyError> {
        if let Some(e) = self.fail.lock().unwrap().clone() {
            return Err(e);
        }
        self.sent.lock().unwrap().push((to.into(), mail.clone()));
        Ok(())
    }
}

struct Dir {
    user: Uuid,
    email: Option<String>,
    locale: Option<String>,
    status: String,
}

#[async_trait::async_trait]
impl UserDirectoryPort for Dir {
    async fn summaries(
        &self,
        _conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(ids
            .iter()
            .filter(|i| **i == self.user)
            .map(|id| UserSummary {
                id: *id,
                created_at: chrono::Utc::now(),
                status: self.status.clone(),
                verified_phone: Some("+989121234567".into()),
                display_name: Some("Some Name".into()),
                verified_email: self.email.clone(),
            })
            .collect())
    }

    async fn locale(&self, _c: &mut PgConnection, _u: Uuid) -> Result<Option<String>, PortError> {
        Ok(self.locale.clone())
    }

    async fn staff_with_permission(
        &self,
        _c: &mut PgConnection,
        _p: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

struct Kyc(Option<String>);

#[async_trait::async_trait]
impl KycPort for Kyc {
    async fn level(&self, _c: &mut PgConnection, _u: Uuid) -> Result<u8, PortError> {
        Ok(0)
    }

    async fn rejection_reason(
        &self,
        _c: &mut PgConnection,
        _u: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok(self.0.clone())
    }
}

struct Env {
    t: TestDb,
    sink: Arc<Sink>,
    user: Uuid,
}

impl Env {
    async fn new() -> Env {
        let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
        Env {
            t,
            sink: Arc::new(Sink::default()),
            user: Uuid::from_u128(7),
        }
    }

    fn mailer(
        &self,
        email: Option<&str>,
        locale: Option<&str>,
        reason: Option<&str>,
    ) -> CustomerMailer {
        CustomerMailer::new(
            self.t.db().pool().clone(),
            Arc::new(Dir {
                user: self.user,
                email: email.map(Into::into),
                locale: locale.map(Into::into),
                status: "active".into(),
            }),
            Arc::new(Kyc(reason.map(Into::into))),
            Some(self.sink.clone()),
            "Acme",
        )
    }

    fn payload(&self) -> serde_json::Value {
        json!({"user_id": self.user})
    }

    fn sent(&self) -> Vec<(String, CustomerMail)> {
        self.sink.sent.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn verified_event_sends_one_mail_in_the_users_locale() {
    for (locale, subject) in [
        (Some("fa"), "هویت شما در Acme تأیید شد"),
        (None, "هویت شما در Acme تأیید شد"),
        (Some("en"), "Your identity was verified on Acme"),
        (Some("ar"), "تم التحقق من هويتك في Acme"),
    ] {
        let env = Env::new().await;
        let m = env.mailer(Some("me@example.com"), locale, None);
        let out = m
            .handle_event("kyc.verified", &env.payload())
            .await
            .unwrap();
        assert_eq!(out, MailOutcome::Sent);
        let sent = env.sent();
        assert_eq!(sent.len(), 1, "{locale:?}");
        assert_eq!(sent[0].0, "me@example.com");
        assert_eq!(sent[0].1.subject, subject);
        assert!(sent[0].1.text.contains("Acme"));
    }
}

#[tokio::test]
async fn rejected_event_carries_the_reason_and_escapes_it_in_html() {
    let env = Env::new().await;
    let m = env.mailer(
        Some("me@example.com"),
        Some("en"),
        Some("Photo <b>blurry</b> & \"cropped\""),
    );
    let out = m
        .handle_event("kyc.rejected", &env.payload())
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::Sent);
    let sent = env.sent();
    assert_eq!(sent.len(), 1);
    let mail = &sent[0].1;
    assert!(mail.text.contains("Photo <b>blurry</b> & \"cropped\""));
    assert!(!mail.html.contains("<b>"));
    assert!(
        mail.html
            .contains("Photo &lt;b&gt;blurry&lt;/b&gt; &amp; &quot;cropped&quot;")
    );
    assert!(mail.html.contains("dir=\"ltr\""));
    assert!(mail.subject.contains("was not approved"));
}

#[tokio::test]
async fn rejected_without_a_reason_uses_the_fixed_sentence_and_arabic_is_rtl() {
    let env = Env::new().await;
    let m = env.mailer(Some("me@example.com"), Some("ar"), None);
    m.handle_event("kyc.rejected", &env.payload())
        .await
        .unwrap();
    let sent = env.sent();
    assert!(sent[0].1.text.contains("تعذّرت مطابقة البيانات"));
    assert!(sent[0].1.html.contains("dir=\"rtl\""));
}

#[tokio::test]
async fn no_email_means_no_send() {
    let env = Env::new().await;
    for e in [None, Some("  ")] {
        let m = env.mailer(e, Some("fa"), None);
        for kind in ["kyc.verified", "kyc.rejected"] {
            let out = m.handle_event(kind, &env.payload()).await.unwrap();
            assert_eq!(out, MailOutcome::NoEmail);
        }
    }
    // An unknown user is the same quiet skip.
    let m = env.mailer(Some("me@example.com"), None, None);
    let out = m
        .handle_event("kyc.verified", &json!({"user_id": Uuid::from_u128(99)}))
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::NoEmail);
    assert!(env.sent().is_empty());
}

#[tokio::test]
async fn no_provider_other_events_and_bad_payloads() {
    let env = Env::new().await;
    let no_sink = CustomerMailer::new(
        env.t.db().pool().clone(),
        Arc::new(Dir {
            user: env.user,
            email: Some("me@example.com".into()),
            locale: None,
            status: "active".into(),
        }),
        Arc::new(Kyc(None)),
        None,
        "Acme",
    );
    assert_eq!(
        no_sink
            .handle_event("kyc.verified", &env.payload())
            .await
            .unwrap(),
        MailOutcome::NoSink
    );
    let m = env.mailer(Some("me@example.com"), None, None);
    assert_eq!(
        m.handle_event("auth.contact_changed", &env.payload())
            .await
            .unwrap(),
        MailOutcome::Ignored
    );
    assert!(m.handle_event("kyc.verified", &json!({})).await.is_err());
    assert!(env.sent().is_empty());
}

#[tokio::test]
async fn provider_failures_retry_but_a_refused_recipient_does_not() {
    let env = Env::new().await;
    let m = env.mailer(Some("me@example.com"), None, None);
    *env.sink.fail.lock().unwrap() = Some(NotifyError::Unreachable);
    assert!(
        m.handle_event("kyc.verified", &env.payload())
            .await
            .is_err()
    );
    *env.sink.fail.lock().unwrap() = Some(NotifyError::Provider(550));
    assert_eq!(
        m.handle_event("kyc.verified", &env.payload())
            .await
            .unwrap(),
        MailOutcome::Undeliverable
    );
}

#[tokio::test]
async fn staff_override_is_used_and_never_carries_identity_data() {
    let env = Env::new().await;
    sqlx_exec(
        &env.t,
        "INSERT INTO notify.templates (event, channel, locale, subject, body, enabled, version, updated_by)
         VALUES ('kyc.rejected', 'email', 'en', 'No: {{reason}}', 'Hi {{site_name}}: {{reason}}', true, 1, gen_random_uuid())",
    )
    .await;
    let m = env.mailer(Some("me@example.com"), Some("en"), Some("<i>bad</i>"));
    m.handle_event("kyc.rejected", &env.payload())
        .await
        .unwrap();
    let sent = env.sent();
    assert_eq!(sent[0].1.subject, "No: <i>bad</i>");
    assert_eq!(sent[0].1.text, "Hi Acme: <i>bad</i>");
    assert!(sent[0].1.html.contains("&lt;i&gt;bad&lt;/i&gt;"));
    assert!(!sent[0].1.html.contains("<i>"));
    // An override naming a variable that does not exist falls back to the default.
    sqlx_exec(
        &env.t,
        "UPDATE notify.templates SET body = 'x {{national_id}}'",
    )
    .await;
    m.handle_event("kyc.rejected", &env.payload())
        .await
        .unwrap();
    let sent = env.sent();
    assert!(sent[1].1.text.contains("Sorry, your identity verification"));
    for (_, mail) in &sent {
        for secret in [NATIONAL_ID, CARD] {
            assert!(!mail.text.contains(secret) && !mail.html.contains(secret));
        }
    }
}

async fn sqlx_exec(t: &TestDb, sql: &'static str) {
    sqlx::query(sql).execute(t.db().pool()).await.unwrap();
}

// ------------------------------------------------------------------ FX request events (§54)

/// One FX request of `owner` with a number and an optional failure reason.
struct Fx {
    owner: Uuid,
    request: Uuid,
    reason: Option<String>,
}

#[async_trait::async_trait]
impl FxRequestPort for Fx {
    async fn find_owned(
        &self,
        _c: &mut PgConnection,
        user: Uuid,
        id: Uuid,
    ) -> Result<Option<FxRequestRef>, PortError> {
        Ok(
            (user == self.owner && id == self.request).then(|| FxRequestRef {
                id,
                number: "FX-100007".into(),
            }),
        )
    }

    async fn failure_reason(
        &self,
        _c: &mut PgConnection,
        _r: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok(self.reason.clone())
    }
}

impl Env {
    fn fx_mailer(&self, locale: Option<&str>, reason: Option<&str>) -> CustomerMailer {
        self.mailer(Some("me@example.com"), locale, None)
            .with_fx(Arc::new(Fx {
                owner: self.user,
                request: Uuid::from_u128(500),
                reason: reason.map(Into::into),
            }))
    }

    fn fx_payload(&self) -> serde_json::Value {
        json!({"request_id": Uuid::from_u128(500), "user_id": self.user})
    }
}

#[tokio::test]
async fn fx_events_mail_the_customer_with_the_request_number_in_their_locale() {
    for (kind, locale, subject) in [
        (
            "fx.request.paid",
            "fa",
            "پرداخت درخواست FX-100007 در Acme دریافت شد",
        ),
        (
            "fx.request.paid",
            "en",
            "Payment received for request FX-100007 on Acme",
        ),
        (
            "fx.request.done",
            "en",
            "Request FX-100007 on Acme is complete",
        ),
        (
            "fx.request.done",
            "ar",
            "تم تنفيذ الطلب FX-100007 في Acme",
        ),
        (
            "fx.request.failed",
            "fa",
            "درخواست FX-100007 در Acme انجام نشد",
        ),
    ] {
        let env = Env::new().await;
        let out = env
            .fx_mailer(Some(locale), None)
            .handle_event(kind, &env.fx_payload())
            .await
            .unwrap();
        assert_eq!(out, MailOutcome::Sent, "{kind} {locale}");
        let sent = env.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "me@example.com");
        assert_eq!(sent[0].1.subject, subject);
        assert!(sent[0].1.text.contains("FX-100007"));
        env.t.cleanup().await;
    }
}

#[tokio::test]
async fn a_failed_fx_request_mail_carries_the_staff_reason_escaped_in_html() {
    let env = Env::new().await;
    let m = env.fx_mailer(Some("en"), Some("Account <i>locked</i> & \"blocked\""));
    let out = m
        .handle_event("fx.request.failed", &env.fx_payload())
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::Sent);
    let mail = &env.sent()[0].1;
    assert!(mail.text.contains("Account <i>locked</i> & \"blocked\""));
    assert!(!mail.html.contains("<i>"));
    assert!(
        mail.html
            .contains("Account &lt;i&gt;locked&lt;/i&gt; &amp; &quot;blocked&quot;")
    );

    // No reason: the fixed sentence, never an empty hole. The reason is never in other mails.
    let env = Env::new().await;
    env.fx_mailer(Some("en"), None)
        .handle_event("fx.request.failed", &env.fx_payload())
        .await
        .unwrap();
    assert!(env.sent()[0].1.text.contains("contact support"));
    env.fx_mailer(Some("en"), Some("secret reason"))
        .handle_event("fx.request.done", &env.fx_payload())
        .await
        .unwrap();
    assert!(!env.sent()[1].1.text.contains("secret reason"));
}

#[tokio::test]
async fn fx_mail_skips_foreign_requests_missing_ports_and_missing_emails() {
    let env = Env::new().await;
    let m = env.fx_mailer(Some("en"), None);
    // Someone else's (or an unknown) request sends nothing.
    let other = json!({"request_id": Uuid::from_u128(501), "user_id": env.user});
    assert_eq!(
        m.handle_event("fx.request.paid", &other).await.unwrap(),
        MailOutcome::Ignored
    );
    // Without the port the event completes quietly.
    let no_port = env.mailer(Some("me@example.com"), None, None);
    assert_eq!(
        no_port
            .handle_event("fx.request.paid", &env.fx_payload())
            .await
            .unwrap(),
        MailOutcome::Ignored
    );
    // No verified e-mail: no send.
    let no_mail = env.mailer(None, None, None).with_fx(Arc::new(Fx {
        owner: env.user,
        request: Uuid::from_u128(500),
        reason: None,
    }));
    assert_eq!(
        no_mail
            .handle_event("fx.request.done", &env.fx_payload())
            .await
            .unwrap(),
        MailOutcome::NoEmail
    );
    // A payload without a request id is malformed (fatal, not retried forever).
    assert!(
        m.handle_event("fx.request.paid", &env.payload())
            .await
            .is_err()
    );
    assert!(env.sent().is_empty());
}

#[tokio::test]
async fn referral_reward_mails_only_the_inviter_without_amounts_or_other_ids() {
    let env = Env::new().await;
    let referee = Uuid::from_u128(8);
    // The inviter is `env.user`; the referee has no entry in the directory, so a mail to them
    // would not even find an address.
    let payload =
        json!({"referee_id": referee, "inviter_id": env.user, "invoice_id": Uuid::from_u128(9)});
    let m = env.mailer(Some("inviter@example.com"), Some("en"), None);
    let out = m.handle_event("referral.rewarded", &payload).await.unwrap();
    assert_eq!(out, MailOutcome::Sent);
    let sent = env.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "inviter@example.com");
    assert_eq!(sent[0].1.subject, "Your referral reward on Acme was paid");
    assert!(sent[0].1.text.contains("Acme"));
    let all = format!(
        "{} {} {}",
        sent[0].1.subject, sent[0].1.text, sent[0].1.html
    );
    assert!(!all.contains(&referee.to_string()) && !all.contains("{{"));

    // Persian by default, Arabic on request.
    for (locale, word) in [(None, "پاداش دعوت"), (Some("ar"), "مكافأة دعوتك")] {
        let env = Env::new().await;
        let m = env.mailer(Some("i@example.com"), locale, None);
        m.handle_event("referral.rewarded", &payload).await.unwrap();
        assert!(env.sent()[0].1.subject.contains(word), "{locale:?}");
    }

    // No e-mail: a quiet success. A payload without an inviter is fatal. Replays send again only
    // when the job itself is retried (the dedupe lives in the queue, not here).
    let env = Env::new().await;
    let m = env.mailer(None, Some("en"), None);
    assert_eq!(
        m.handle_event("referral.rewarded", &payload).await.unwrap(),
        MailOutcome::NoEmail
    );
    assert!(
        m.handle_event("referral.rewarded", &json!({"referee_id": referee}))
            .await
            .is_err()
    );
}

// ------------------------------------------------------------------ staff contact change (§64)

/// (id, user, kind, address, done).
type NoticeRow = (Uuid, Uuid, String, Option<String>, bool);

/// The notice store of the tests: one pending notice per id, erased on completion.
#[derive(Default)]
struct Notices {
    rows: Mutex<Vec<NoticeRow>>,
}

impl Notices {
    fn add(&self, id: Uuid, user: Uuid, kind: &str, email: Option<&str>) {
        self.rows
            .lock()
            .unwrap()
            .push((id, user, kind.into(), email.map(Into::into), false));
    }
    fn state(&self, id: Uuid) -> (Option<String>, bool) {
        let rows = self.rows.lock().unwrap();
        let r = rows.iter().find(|r| r.0 == id).unwrap();
        (r.3.clone(), r.4)
    }
}

#[async_trait::async_trait]
impl ports::users::ContactNoticePort for Notices {
    async fn pending(
        &self,
        _c: &mut PgConnection,
        notice_id: Uuid,
        user: Uuid,
    ) -> Result<Option<ports::users::ContactNotice>, PortError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.0 == notice_id && r.1 == user && !r.4)
            .map(|r| ports::users::ContactNotice {
                user_id: r.1,
                kind: r.2.clone(),
                email: r.3.clone(),
            }))
    }

    async fn complete(&self, _c: &mut PgConnection, notice_id: Uuid) -> Result<(), PortError> {
        for r in self.rows.lock().unwrap().iter_mut() {
            if r.0 == notice_id {
                r.3 = None;
                r.4 = true;
            }
        }
        Ok(())
    }
}

const NOTICE: u128 = 70;

fn notice_payload(env: &Env, kind: &str) -> serde_json::Value {
    json!({"notice_id": Uuid::from_u128(NOTICE), "user_id": env.user, "kind": kind})
}

#[tokio::test]
async fn contact_change_notice_goes_to_the_stored_old_address_not_the_current_one() {
    for (locale, kind, subject, word) in [
        (
            None,
            "email",
            "اطلاعات تماس حساب شما در Acme تغییر کرد",
            "نشانی ایمیل",
        ),
        (
            Some("fa"),
            "phone",
            "اطلاعات تماس حساب شما در Acme تغییر کرد",
            "شمارهٔ موبایل",
        ),
        (
            Some("en"),
            "email",
            "Your contact details on Acme were changed",
            "e-mail address",
        ),
        (
            Some("en"),
            "phone",
            "Your contact details on Acme were changed",
            "phone number",
        ),
        (
            Some("ar"),
            "email",
            "تم تغيير بيانات الاتصال بحسابك في Acme",
            "عنوان البريد الإلكتروني",
        ),
    ] {
        let env = Env::new().await;
        let notices = Arc::new(Notices::default());
        notices.add(
            Uuid::from_u128(NOTICE),
            env.user,
            kind,
            Some("old@example.com"),
        );
        // The customer's CURRENT e-mail is the new one: the mail must not go there.
        let m = env
            .mailer(Some("new@example.com"), locale, None)
            .with_contact_notices(notices.clone());
        let out = m
            .handle_event("auth.contact_changed_by_staff", &notice_payload(&env, kind))
            .await
            .unwrap();
        assert_eq!(out, MailOutcome::Sent, "{locale:?} {kind}");
        let sent = env.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "old@example.com");
        assert_eq!(sent[0].1.subject, subject);
        assert!(sent[0].1.text.contains(word), "{}", sent[0].1.text);
        // Neither value is in the mail, and the stored address is erased.
        let all = format!(
            "{} {} {}",
            sent[0].1.subject, sent[0].1.text, sent[0].1.html
        );
        assert!(!all.contains("example.com") && !all.contains("{{"), "{all}");
        assert_eq!(notices.state(Uuid::from_u128(NOTICE)), (None, true));
        // A replay (a retried job) sends nothing more.
        let again = m
            .handle_event("auth.contact_changed_by_staff", &notice_payload(&env, kind))
            .await
            .unwrap();
        assert_eq!(again, MailOutcome::Ignored);
        assert_eq!(env.sent().len(), 1);
    }
}

#[tokio::test]
async fn contact_change_notice_edge_cases() {
    // No address stored: nothing is sent, the notice is closed.
    let env = Env::new().await;
    let notices = Arc::new(Notices::default());
    notices.add(Uuid::from_u128(NOTICE), env.user, "phone", None);
    let m = env
        .mailer(Some("new@example.com"), None, None)
        .with_contact_notices(notices.clone());
    let out = m
        .handle_event(
            "auth.contact_changed_by_staff",
            &notice_payload(&env, "phone"),
        )
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::NoEmail);
    assert!(env.sent().is_empty());
    assert!(notices.state(Uuid::from_u128(NOTICE)).1);

    // Another user's id with a real notice id finds nothing.
    let env = Env::new().await;
    let notices = Arc::new(Notices::default());
    notices.add(
        Uuid::from_u128(NOTICE),
        Uuid::from_u128(999),
        "email",
        Some("o@example.com"),
    );
    let m = env
        .mailer(None, None, None)
        .with_contact_notices(notices.clone());
    let out = m
        .handle_event(
            "auth.contact_changed_by_staff",
            &notice_payload(&env, "email"),
        )
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::Ignored);
    assert!(env.sent().is_empty());
    assert!(!notices.state(Uuid::from_u128(NOTICE)).1);

    // Malformed payloads are fatal; without the port the event is ignored; a refused recipient
    // is final (and erased), an unreachable provider retries (and keeps the address).
    let env = Env::new().await;
    let notices = Arc::new(Notices::default());
    notices.add(
        Uuid::from_u128(NOTICE),
        env.user,
        "email",
        Some("o@example.com"),
    );
    let m = env
        .mailer(None, None, None)
        .with_contact_notices(notices.clone());
    for bad in [
        json!({"user_id": env.user, "kind": "email"}),
        json!({"notice_id": Uuid::from_u128(NOTICE), "kind": "email"}),
        notice_payload(&env, "sms"),
    ] {
        assert!(
            m.handle_event("auth.contact_changed_by_staff", &bad)
                .await
                .is_err()
        );
    }
    let bare = env.mailer(None, None, None);
    assert_eq!(
        bare.handle_event(
            "auth.contact_changed_by_staff",
            &notice_payload(&env, "email")
        )
        .await
        .unwrap(),
        MailOutcome::Ignored
    );
    *env.sink.fail.lock().unwrap() = Some(NotifyError::Unreachable);
    assert!(
        m.handle_event(
            "auth.contact_changed_by_staff",
            &notice_payload(&env, "email")
        )
        .await
        .is_err()
    );
    assert_eq!(
        notices.state(Uuid::from_u128(NOTICE)),
        (Some("o@example.com".into()), false)
    );
    *env.sink.fail.lock().unwrap() = Some(NotifyError::BadRecipient);
    let out = m
        .handle_event(
            "auth.contact_changed_by_staff",
            &notice_payload(&env, "email"),
        )
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::Undeliverable);
    assert_eq!(notices.state(Uuid::from_u128(NOTICE)), (None, true));
}

// ------------------------------------------------------------------ order expiry reminders (§58)

fn expiry() -> ports::orders::ExpiryReminder {
    ports::orders::ExpiryReminder {
        order_id: Uuid::from_u128(5),
        number: "48213907".into(),
        product: ports::orders::LocalizedName {
            fa: "اسپاتیفای".into(),
            en: "Spotify <Premium>".into(),
            ar: "سبوتيفاي".into(),
        },
        expires_at: "2026-12-17T21:00:00Z".parse().unwrap(),
        days_left: 3,
    }
}

#[tokio::test]
async fn expiry_reminder_mails_the_customer_in_their_locale_with_escaped_html() {
    for (locale, subject, date) in [
        (
            Some("fa"),
            "سفارش 48213907 در Acme 3 روز دیگر منقضی می‌شود",
            "1405/09/27",
        ),
        (
            Some("en"),
            "Order 48213907 on Acme expires in 3 days",
            "2026-12-18",
        ),
        (
            Some("ar"),
            "ينتهي الطلب 48213907 في Acme بعد 3 أيام",
            "2026-12-18",
        ),
        (
            None,
            "سفارش 48213907 در Acme 3 روز دیگر منقضی می‌شود",
            "1405/09/27",
        ),
    ] {
        let env = Env::new().await;
        let m = env.mailer(Some("me@example.com"), locale, None);
        let out = m.send_expiry_reminder(env.user, &expiry()).await.unwrap();
        assert_eq!(out, MailOutcome::Sent);
        let sent = env.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "me@example.com");
        assert_eq!(sent[0].1.subject, subject);
        assert!(sent[0].1.text.contains(date), "{locale:?}");
        assert!(sent[0].1.text.contains("48213907"));
        assert!(!sent[0].1.html.contains("<Premium>"));
    }
    let env = Env::new().await;
    env.mailer(Some("me@example.com"), Some("en"), None)
        .send_expiry_reminder(env.user, &expiry())
        .await
        .unwrap();
    let mail = &env.sent()[0].1;
    assert!(mail.text.contains("Spotify <Premium>"));
    assert!(mail.html.contains("Spotify &lt;Premium&gt;"));
}

#[tokio::test]
async fn expiry_reminder_skips_without_email_or_provider_and_retries_provider_trouble() {
    let env = Env::new().await;
    for e in [None, Some("  ")] {
        let out = env
            .mailer(e, Some("fa"), None)
            .send_expiry_reminder(env.user, &expiry())
            .await
            .unwrap();
        assert_eq!(out, MailOutcome::NoEmail);
    }
    let out = env
        .mailer(Some("me@example.com"), None, None)
        .send_expiry_reminder(Uuid::from_u128(99), &expiry())
        .await
        .unwrap();
    assert_eq!(out, MailOutcome::NoEmail);
    let no_sink = CustomerMailer::new(
        env.t.db().pool().clone(),
        Arc::new(Dir {
            user: env.user,
            email: Some("me@example.com".into()),
            locale: None,
            status: "active".into(),
        }),
        Arc::new(Kyc(None)),
        None,
        "Acme",
    );
    assert_eq!(
        no_sink
            .send_expiry_reminder(env.user, &expiry())
            .await
            .unwrap(),
        MailOutcome::NoSink
    );
    assert!(env.sent().is_empty());

    let m = env.mailer(Some("me@example.com"), None, None);
    *env.sink.fail.lock().unwrap() = Some(NotifyError::Unreachable);
    assert!(m.send_expiry_reminder(env.user, &expiry()).await.is_err());
    *env.sink.fail.lock().unwrap() = Some(NotifyError::Provider(550));
    assert_eq!(
        m.send_expiry_reminder(env.user, &expiry()).await.unwrap(),
        MailOutcome::Undeliverable
    );
}
