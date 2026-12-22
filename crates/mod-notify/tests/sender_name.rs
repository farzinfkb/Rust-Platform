#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! The mailer reads the `From` display name through `MailSenderPort` and falls back to
//! `MAIL_FROM_NAME`. The address never changes.

use std::sync::Arc;

use async_trait::async_trait;
use kit_db::testing::TestDb;
use kit_egress::Secret;
use mod_notify::{Smtp, SmtpConfig, SmtpTls};
use ports::settings::MailSenderPort;
use ports::{PgConnection, PortError};

struct Fake;

#[async_trait]
impl MailSenderPort for Fake {
    async fn sender_name(
        &self,
        _conn: &mut PgConnection,
        locale: &str,
    ) -> Result<Option<String>, PortError> {
        match locale {
            "en" => Ok(Some("Staff Chosen".into())),
            "ar" => Ok(Some("   ".into())),
            "fa" => Err(PortError("boom".into())),
            _ => Ok(None),
        }
    }
}

fn smtp() -> Smtp {
    Smtp::new(SmtpConfig {
        host: "smtp.example.com".into(),
        port: 587,
        tls: SmtpTls::StartTls,
        username: None,
        password: Some(Secret::new("pw")),
        from_address: "no-reply@example.com".into(),
        from_name: "Env Name".into(),
        brand: "Brand".into(),
        fallback: None,
    })
    .unwrap()
}

#[tokio::test]
async fn staff_name_wins_and_every_failure_falls_back_to_env() {
    let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
    let plain = smtp();
    assert_eq!(
        plain.from_mailbox("en").await.name.as_deref(),
        Some("Env Name")
    );

    let wired = smtp().with_sender_port(Arc::new(Fake), t.db().pool().clone());
    let en = wired.from_mailbox("en").await;
    assert_eq!(en.name.as_deref(), Some("Staff Chosen"));
    assert_eq!(en.email.to_string(), "no-reply@example.com");
    // Blank name, port error and "no name" all keep the environment default.
    for locale in ["ar", "fa", "zz"] {
        let m = wired.from_mailbox(locale).await;
        assert_eq!(m.name.as_deref(), Some("Env Name"), "{locale}");
        assert_eq!(m.email.to_string(), "no-reply@example.com", "{locale}");
    }
}
