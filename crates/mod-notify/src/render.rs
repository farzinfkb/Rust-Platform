//! Render-time lookup: the override of a message when one exists and is enabled, otherwise the
//! code default. Never fails: a broken override (hand-edited row, a variable removed from the
//! catalog) falls back to the default and logs the event key only.

use sqlx::PgPool;

use crate::catalog::{self, Channel, Entry, NotifyCatalog};

/// A stored override as the renderer sees it.
#[derive(Debug, Clone)]
pub struct StoredOverride {
    /// Event key.
    pub event: String,
    /// Channel name as stored, see [`Channel::key`].
    pub channel: String,
    /// Language: `fa`, `en` or `ar`.
    pub locale: String,
    /// Replacement subject; needed for e-mail, absent otherwise.
    pub subject: Option<String>,
    /// Replacement body, with `{{name}}` placeholders.
    pub body: String,
    /// A disabled override is ignored and the default is used.
    pub enabled: bool,
}

/// A message ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Single-line subject; `None` for channels without one.
    pub subject: Option<String>,
    /// Body with placeholders filled and trailing whitespace removed.
    pub body: String,
}

/// The overrides of one event and channel (every locale), loaded with a single indexed query.
#[derive(Debug, Clone, Default)]
pub struct Overrides(Vec<StoredOverride>);

impl Overrides {
    /// No overrides: everything renders with the defaults.
    pub fn none() -> Self {
        Overrides(Vec::new())
    }

    /// Overrides from rows the caller already has. Rows of other events, channels or locales are
    /// simply never matched.
    pub fn from_rows(rows: Vec<StoredOverride>) -> Self {
        Overrides(rows)
    }

    /// One query on the primary key prefix. A database error is logged (event key only) and
    /// answers "no overrides": a message must still go out.
    pub async fn load(pool: &PgPool, event: &str, channel: Channel) -> Self {
        let rows = sqlx::query_as::<_, (String, String, String, Option<String>, String, bool)>(
            "SELECT event, channel, locale, subject, body, enabled FROM notify.templates
              WHERE event = $1 AND channel = $2 AND enabled",
        )
        .bind(event)
        .bind(channel.key())
        .fetch_all(pool)
        .await;
        match rows {
            Ok(rows) => Overrides(
                rows.into_iter()
                    .map(
                        |(event, channel, locale, subject, body, enabled)| StoredOverride {
                            event,
                            channel,
                            locale,
                            subject,
                            body,
                            enabled,
                        },
                    )
                    .collect(),
            ),
            Err(e) => {
                tracing::error!(error = %kit_db::Redacted(&e), event, "template override lookup failed; using defaults");
                Overrides::none()
            }
        }
    }

    /// Renders one message. `None` only when the key is not in the catalog (a programming
    /// error: callers use catalog keys).
    pub fn render(
        &self,
        catalog: &NotifyCatalog,
        event: &str,
        channel: Channel,
        locale: &str,
        values: &[(&str, &str)],
    ) -> Option<Rendered> {
        Some(self.render_entry(catalog.find(event, channel, locale)?, values))
    }

    /// [`Overrides::render`] for one of the module's own messages (the login code).
    pub(crate) fn render_own(
        &self,
        event: &str,
        channel: Channel,
        locale: &str,
        values: &[(&str, &str)],
    ) -> Option<Rendered> {
        Some(self.render_entry(catalog::find_own(event, channel, locale)?, values))
    }

    fn render_entry(&self, entry: &Entry, values: &[(&str, &str)]) -> Rendered {
        let event = entry.event;
        let custom = self.0.iter().find(|o| {
            o.enabled
                && o.event == event
                && o.channel == entry.channel.key()
                && o.locale == entry.locale
        });
        if let Some(o) = custom {
            match render_override(entry, o, values) {
                Some(r) => return r,
                None => tracing::warn!(
                    event,
                    "template override does not render; using the default"
                ),
            }
        }
        render_default(entry, values)
    }
}

/// The override rendered, or `None` when it cannot be (unknown variable, missing required one,
/// syntax, empty body, subject missing where needed).
fn render_override(entry: &Entry, o: &StoredOverride, values: &[(&str, &str)]) -> Option<Rendered> {
    let checked = catalog::validate(entry, o.subject.as_deref(), &o.body).ok()?;
    let body = catalog::render(&checked.body, values).ok()?;
    let subject = match checked.subject {
        Some(s) => Some(single_line(&catalog::render(&s, values).ok()?)),
        None => None,
    };
    Some(Rendered {
        subject,
        body: body.trim_end().to_owned(),
    })
}

fn render_default(entry: &Entry, values: &[(&str, &str)]) -> Rendered {
    let body = catalog::render(entry.body, values).unwrap_or_else(|_| entry.body.to_owned());
    let subject = entry
        .subject
        .map(|s| single_line(&catalog::render(s, values).unwrap_or_else(|_| s.to_owned())));
    Rendered {
        subject,
        body: body.trim_end().to_owned(),
    }
}

/// A subject is one line whatever the variable values hold.
fn single_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]

    use super::*;
    use crate::catalog::AUTH_OTP;

    fn ov(
        event: &str,
        channel: &str,
        locale: &str,
        subject: Option<&str>,
        body: &str,
    ) -> StoredOverride {
        StoredOverride {
            event: event.into(),
            channel: channel.into(),
            locale: locale.into(),
            subject: subject.map(Into::into),
            body: body.into(),
            enabled: true,
        }
    }

    const V: &[(&str, &str)] = &[("brand", "B"), ("code", "123456"), ("valid_minutes", "2")];

    #[test]
    fn default_when_no_override_and_override_when_present() {
        let none = Overrides::none();
        let d = none.render_own(AUTH_OTP, Channel::Email, "en", V).unwrap();
        assert_eq!(d.subject.as_deref(), Some("B sign-in code"));
        assert!(d.body.starts_with("Your B sign-in code:\n\n123456"));
        let o = Overrides::from_rows(vec![ov(
            AUTH_OTP,
            "email",
            "en",
            Some("Hello {{brand}}"),
            "Code {{code}} for {{valid_minutes}}m",
        )]);
        let r = o.render_own(AUTH_OTP, Channel::Email, "en", V).unwrap();
        assert_eq!(r.subject.as_deref(), Some("Hello B"));
        assert_eq!(r.body, "Code 123456 for 2m");
        // Another locale keeps its default.
        assert_eq!(
            o.render_own(AUTH_OTP, Channel::Email, "fa", V).unwrap(),
            none.render_own(AUTH_OTP, Channel::Email, "fa", V).unwrap()
        );
    }

    #[test]
    fn disabled_or_broken_overrides_fall_back() {
        let none = Overrides::none()
            .render_own(AUTH_OTP, Channel::Email, "en", V)
            .unwrap();
        let mut disabled = ov(AUTH_OTP, "email", "en", Some("s"), "{{code}}");
        disabled.enabled = false;
        let broken = [
            ov(AUTH_OTP, "email", "en", Some("s"), "{{nope}} {{code}}"),
            ov(AUTH_OTP, "email", "en", Some("s"), "no code"),
            ov(AUTH_OTP, "email", "en", Some("s"), "{{code"),
            ov(AUTH_OTP, "email", "en", Some("{{code}}"), "{{code}}"),
            ov(AUTH_OTP, "email", "en", None, "{{code}}"),
            ov(AUTH_OTP, "email", "en", Some("s"), ""),
        ];
        for o in std::iter::once(disabled).chain(broken) {
            let r = Overrides::from_rows(vec![o.clone()])
                .render_own(AUTH_OTP, Channel::Email, "en", V)
                .unwrap();
            assert_eq!(r, none, "{o:?}");
        }
    }

    #[test]
    fn subject_is_one_line_and_body_trimmed() {
        let o = Overrides::from_rows(vec![ov(
            AUTH_OTP,
            "email",
            "en",
            Some("a {{brand}} b"),
            "{{code}}\n\n",
        )]);
        let r = o
            .render_own(
                AUTH_OTP,
                Channel::Email,
                "en",
                &[
                    ("brand", "X\r\nBcc: e@x"),
                    ("code", "1"),
                    ("valid_minutes", "2"),
                ],
            )
            .unwrap();
        assert_eq!(r.subject.as_deref(), Some("a X  Bcc: e@x b"));
        assert_eq!(r.body, "1");
    }

    #[test]
    fn unknown_key_is_none() {
        static EMPTY: NotifyCatalog = NotifyCatalog {
            entries: &[],
            categories: &[],
            category_of: |_| None,
        };
        let none = Overrides::none();
        assert!(
            none.render(&EMPTY, "nope", Channel::Email, "fa", &[])
                .is_none()
        );
        assert!(none.render_own("nope", Channel::Email, "fa", &[]).is_none());
        // The login code is the module's own entry, found through any catalog.
        assert!(
            none.render(&EMPTY, AUTH_OTP, Channel::Email, "fa", V)
                .is_some()
        );
        // Telegram has no login-code entry.
        assert!(
            none.render_own(AUTH_OTP, Channel::Telegram, "fa", V)
                .is_none()
        );
    }
}
