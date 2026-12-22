//! Marketing campaign types, validation and the mail they become.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mail::{CustomerMail, html_shell};
use crate::markdown;
use crate::smtp::escape_html;

/// Longest campaign subject, in characters.
pub(crate) const MAX_SUBJECT: usize = 150;
/// Longest campaign body, in characters.
pub(crate) const MAX_BODY: usize = 20_000;
/// Widest `paid_within_days`.
pub(crate) const MAX_PAID_DAYS: i32 = 730;

/// How the body text is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MarketingFormat {
    /// The small safe subset: headings, lists, bold, italic, code, http(s) links. No raw HTML.
    Markdown,
    /// Paragraphs only; everything is shown as written.
    Plain,
}

impl MarketingFormat {
    /// Stable name, as serialized and stored.
    pub fn key(self) -> &'static str {
        match self {
            MarketingFormat::Markdown => "markdown",
            MarketingFormat::Plain => "plain",
        }
    }

    /// Inverse of [`MarketingFormat::key`]; `None` for any other string.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "markdown" => Some(MarketingFormat::Markdown),
            "plain" => Some(MarketingFormat::Plain),
            _ => None,
        }
    }
}

/// Where a campaign is in its life: `draft` (editable), `scheduled` (waits for its time),
/// `sending` (the job is working through the audience), `sent` (done) or `canceled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MarketingStatus {
    /// Saved but not sent; can be edited.
    Draft,
    /// A send was accepted and waits for its start time.
    Scheduled,
    /// Messages are going out to the audience.
    Sending,
    /// No recipient is left to try. Some may have failed or been skipped, see the counts.
    Sent,
    /// Stopped, nothing more is sent. Done by staff, or by the system when the audience is over the
    /// limit at start time.
    Canceled,
}

impl MarketingStatus {
    /// Stable name, as serialized and stored.
    pub fn key(self) -> &'static str {
        match self {
            MarketingStatus::Draft => "draft",
            MarketingStatus::Scheduled => "scheduled",
            MarketingStatus::Sending => "sending",
            MarketingStatus::Sent => "sent",
            MarketingStatus::Canceled => "canceled",
        }
    }

    /// Inverse of [`MarketingStatus::key`]; `None` for any other string.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => MarketingStatus::Draft,
            "scheduled" => MarketingStatus::Scheduled,
            "sending" => MarketingStatus::Sending,
            "sent" => MarketingStatus::Sent,
            "canceled" => MarketingStatus::Canceled,
            _ => return None,
        })
    }
}

/// Who gets the campaign: always and only customers who switched marketing e-mail on, then
/// narrowed by these optional filters (both must hold when both are set).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarketingAudience {
    /// Only customers whose preferred language is this (`fa`, `en` or `ar`; a customer who never
    /// chose one counts as `fa`).
    #[serde(default)]
    pub locale: Option<String>,
    /// Only customers with an invoice paid in the last N days (1 to 730).
    #[serde(default)]
    pub paid_within_days: Option<i32>,
}

/// Body of create and update (a full replacement of the draft's content).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarketingCampaignInput {
    /// One line, 1 to 150 characters.
    pub subject: String,
    /// 1 to 20000 characters, in `format`.
    pub body: String,
    /// How `body` is written.
    pub format: MarketingFormat,
    /// Language of the text (`fa`, `en` or `ar`): decides the direction and the footer.
    pub locale: String,
    /// Filters that narrow who receives it; omitted means every customer who opted in.
    #[serde(default)]
    pub audience: MarketingAudience,
}

/// Delivery counts of one campaign (counts only, never addresses).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MarketingCampaignStats {
    /// Size of the audience frozen when the send started (0 before that).
    pub total: i64,
    /// Not sent yet (including the batch being sent).
    pub pending: i64,
    /// Accepted by the mail provider.
    pub sent: i64,
    /// Refused by the provider or not delivered after the retries.
    pub failed: i64,
    /// Dropped at send time: consent withdrawn since, no e-mail address, account not active.
    pub skipped: i64,
    /// Recipients of this campaign who used its unsubscribe link.
    pub unsubscribed: i64,
}

/// A campaign with its content and delivery counts.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MarketingCampaign {
    /// Id of the campaign.
    pub id: Uuid,
    /// Subject line of the mail.
    pub subject: String,
    /// Text of the mail, written in `format`.
    pub body: String,
    /// How `body` is written.
    pub format: MarketingFormat,
    /// Language of the text (`fa`, `en` or `ar`).
    pub locale: String,
    /// Filters that narrow who receives it.
    pub audience: MarketingAudience,
    /// Where the campaign is in its life.
    pub status: MarketingStatus,
    /// The ETag (`If-Match` of update and send).
    pub version: i32,
    /// Time the send was set for (the acceptance time for an immediate send); `null` if no send was
    /// requested.
    pub scheduled_at: Option<DateTime<Utc>>,
    /// When the audience was frozen and sending began; `null` before that.
    pub started_at: Option<DateTime<Utc>>,
    /// When sending finished; `null` unless the status is `sent`.
    pub finished_at: Option<DateTime<Utc>>,
    /// When the campaign was canceled; `null` otherwise.
    pub canceled_at: Option<DateTime<Utc>>,
    /// Staff member who created the draft.
    pub created_by: Uuid,
    /// Staff member who requested the send; `null` if no send was requested.
    pub sent_by: Option<Uuid>,
    /// When the draft was created.
    pub created_at: DateTime<Utc>,
    /// When the campaign last changed.
    pub updated_at: DateTime<Utc>,
    /// Delivery counts.
    pub stats: MarketingCampaignStats,
}

/// A row of the list (no body).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MarketingCampaignSummary {
    /// Id of the campaign.
    pub id: Uuid,
    /// Subject line of the mail.
    pub subject: String,
    /// How the body is written.
    pub format: MarketingFormat,
    /// Language of the text (`fa`, `en` or `ar`).
    pub locale: String,
    /// Filters that narrow who receives it.
    pub audience: MarketingAudience,
    /// Where the campaign is in its life.
    pub status: MarketingStatus,
    /// The ETag (`If-Match` of update and send).
    pub version: i32,
    /// Time the send was set for; `null` if no send was requested.
    pub scheduled_at: Option<DateTime<Utc>>,
    /// When sending began; `null` before that.
    pub started_at: Option<DateTime<Utc>>,
    /// When sending finished; `null` unless the status is `sent`.
    pub finished_at: Option<DateTime<Utc>>,
    /// Staff member who created the draft.
    pub created_by: Uuid,
    /// When the draft was created.
    pub created_at: DateTime<Utc>,
    /// Delivery counts.
    pub stats: MarketingCampaignStats,
}

/// Filter and paging of the campaign list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct MarketingCampaignQuery {
    /// Which page of the list to return.
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    /// Only campaigns in this status; all when omitted.
    pub status: Option<MarketingStatus>,
}

/// Body of the send request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarketingSendBody {
    /// When to start (at most 90 days ahead); absent or just past means now.
    #[serde(default)]
    pub scheduled_at: Option<DateTime<Utc>>,
}

/// How many customers a campaign would reach, counted now. No list of people is ever returned.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MarketingAudienceCount {
    /// Customers who switched marketing e-mail on (before the filters).
    pub consented: i64,
    /// Of them, those who pass the filters, are active and have a verified e-mail address.
    pub recipients: i64,
}

/// Result of a test send.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MarketingTestResult {
    /// The test mail was handed to the mail provider (it goes to the caller's own address only).
    pub sent: bool,
}

pub(crate) fn campaign_example() -> Value {
    json!({
        "id": "0197c0de-0000-7000-8000-00000000c001",
        "subject": "Winter offers",
        "body": "# Winter offers\n\nUp to **20%** off. [See the offers](https://example.com/offers)",
        "format": "markdown",
        "locale": "en",
        "audience": {"locale": "en", "paid_within_days": 180},
        "status": "draft",
        "version": 1,
        "scheduled_at": null,
        "started_at": null,
        "finished_at": null,
        "canceled_at": null,
        "created_by": "0197c0de-0000-7000-8000-00000000a001",
        "sent_by": null,
        "created_at": "2026-12-15T08:00:00Z",
        "updated_at": "2026-12-15T08:00:00Z",
        "stats": {"total": 0, "pending": 0, "sent": 0, "failed": 0, "skipped": 0, "unsubscribed": 0}
    })
}

pub(crate) fn list_example() -> Value {
    json!({
        "results": [{
            "id": "0197c0de-0000-7000-8000-00000000c001",
            "subject": "Winter offers",
            "format": "markdown",
            "locale": "en",
            "audience": {"locale": "en", "paid_within_days": 180},
            "status": "sent",
            "version": 3,
            "scheduled_at": "2026-12-16T09:00:00Z",
            "started_at": "2026-12-16T09:00:05Z",
            "finished_at": "2026-12-16T09:41:00Z",
            "created_by": "0197c0de-0000-7000-8000-00000000a001",
            "created_at": "2026-12-15T08:00:00Z",
            "stats": {"total": 1200, "pending": 0, "sent": 1187, "failed": 3, "skipped": 10, "unsubscribed": 4}
        }],
        "count": 1
    })
}

pub(crate) fn count_example() -> Value {
    json!({"consented": 1500, "recipients": 1200})
}

pub(crate) fn test_example() -> Value {
    json!({"sent": true})
}

/// Field problems collected before anything is written.
#[derive(Default)]
pub(crate) struct Problems(pub(crate) Vec<(&'static str, &'static str)>);

impl Problems {
    pub(crate) fn done(self) -> Result<(), kit_http::ApiError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(self
                .0
                .into_iter()
                .fold(kit_http::ApiError::validation(), |e, (f, c)| e.field(f, c)))
        }
    }
}

pub(crate) fn valid_locale(l: &str) -> bool {
    matches!(l, "fa" | "en" | "ar")
}

/// A validated, trimmed campaign content.
pub(crate) struct Clean {
    pub subject: String,
    pub body: String,
    pub format: MarketingFormat,
    pub locale: String,
    pub audience_locale: Option<String>,
    pub paid_days: Option<i32>,
}

pub(crate) fn validate_audience(
    p: &mut Problems,
    a: &MarketingAudience,
) -> (Option<String>, Option<i32>) {
    let locale = a
        .locale
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned);
    if locale.as_deref().is_some_and(|l| !valid_locale(l)) {
        p.0.push(("audience.locale", "field_invalid"));
    }
    if a.paid_within_days
        .is_some_and(|d| !(1..=MAX_PAID_DAYS).contains(&d))
    {
        p.0.push(("audience.paid_within_days", "field_invalid"));
    }
    (locale, a.paid_within_days)
}

pub(crate) fn validate(input: &MarketingCampaignInput) -> Result<Clean, kit_http::ApiError> {
    let mut p = Problems::default();
    let subject = input.subject.trim().to_owned();
    match subject.chars().count() {
        0 => p.0.push(("subject", "field_required")),
        n if n > MAX_SUBJECT => p.0.push(("subject", "field_too_long")),
        _ if subject.chars().any(char::is_control) => p.0.push(("subject", "field_invalid")),
        _ => {}
    }
    let body = input.body.trim().to_owned();
    match body.chars().count() {
        0 => p.0.push(("body", "field_required")),
        n if n > MAX_BODY => p.0.push(("body", "field_too_long")),
        _ if body
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
        {
            p.0.push(("body", "field_invalid"));
        }
        _ => {}
    }
    let locale = input.locale.trim().to_owned();
    if !valid_locale(&locale) {
        p.0.push(("locale", "field_invalid"));
    }
    let (audience_locale, paid_days) = validate_audience(&mut p, &input.audience);
    p.done()?;
    Ok(Clean {
        subject,
        body,
        format: input.format,
        locale,
        audience_locale,
        paid_days,
    })
}

/// The sentence above the unsubscribe link.
fn footer_text(locale: &str) -> &'static str {
    match locale {
        "en" => {
            "You receive this because you agreed to promotional e-mail. Unsubscribe in one click:"
        }
        "ar" => "تصلك هذه الرسالة لأنك وافقت على تلقي الرسائل الترويجية. إلغاء الاشتراك بنقرة واحدة:",
        _ => {
            "این ایمیل را به‌دلیل موافقت شما با دریافت پیشنهادهای تبلیغاتی می‌گیرید. لغو دریافت با یک کلیک:"
        }
    }
}

/// What a campaign needs to be turned into a mail.
pub(crate) struct Content<'a> {
    pub subject: &'a str,
    pub body: &'a str,
    pub format: MarketingFormat,
    pub locale: &'a str,
}

/// The mail of a campaign in the shared mail template: the body rendered safely (nothing a staff
/// member types can inject markup) and, after it, the footer with the unsubscribe link. `test`
/// marks the subject so a test is never mistaken for the real send.
pub(crate) fn render_mail(c: &Content<'_>, unsubscribe_url: &str, test: bool) -> CustomerMail {
    render_mail_with(&render_body(c), c, unsubscribe_url, test)
}

/// The part of the mail that is the same for every recipient.
pub(crate) fn render_body(c: &Content<'_>) -> markdown::Body {
    match c.format {
        MarketingFormat::Markdown => markdown::render_markdown(c.body),
        MarketingFormat::Plain => markdown::render_plain(c.body),
    }
}

/// [`render_mail`] around a body rendered before.
pub(crate) fn render_mail_with(
    body: &markdown::Body,
    c: &Content<'_>,
    unsubscribe_url: &str,
    test: bool,
) -> CustomerMail {
    let footer = footer_text(c.locale);
    let html = html_shell(
        &format!(
            "{}<hr style=\"border:0;border-top:1px solid #dddddd;margin:20px 0\"><p style=\"margin:0;font-size:12px;color:#555555\">{} <a href=\"{url}\" style=\"color:#555555\">{url}</a></p>",
            body.html,
            escape_html(footer),
            url = escape_html(unsubscribe_url),
        ),
        c.locale,
    );
    let text = format!("{}\n\n--\n{footer}\n{unsubscribe_url}\n", body.text);
    let subject: String = c.subject.chars().filter(|ch| !ch.is_control()).collect();
    CustomerMail {
        subject: if test {
            format!("[TEST] {subject}")
        } else {
            subject
        },
        text,
        html,
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;

    #[test]
    fn mail_has_footer_link_and_no_injection() {
        let c = Content {
            subject: "Hi\r\nBcc: x@y.z",
            body: "<script>x</script> [go](https://example.com)",
            format: MarketingFormat::Markdown,
            locale: "en",
        };
        let m = render_mail(
            &c,
            "https://app.test/api/v1/public/unsubscribe/u1.abc.def",
            false,
        );
        assert!(!m.subject.contains('\n') && !m.subject.contains('\r'));
        assert!(!m.html.contains("<script"), "{}", m.html);
        assert!(
            m.html
                .contains("href=\"https://app.test/api/v1/public/unsubscribe/u1.abc.def\"")
        );
        assert!(
            m.text
                .contains("https://app.test/api/v1/public/unsubscribe/u1.abc.def")
        );
        assert!(m.html.contains("dir=\"ltr\""));
        let t = render_mail(&c, "https://x.test/u", true);
        assert!(t.subject.starts_with("[TEST] "));
        let fa = render_mail(&Content { locale: "fa", ..c }, "https://x.test/u", false);
        assert!(fa.html.contains("dir=\"rtl\""));
    }

    #[test]
    fn validation_collects_field_codes() {
        let bad = MarketingCampaignInput {
            subject: "  ".into(),
            body: "x".repeat(MAX_BODY + 1),
            format: MarketingFormat::Plain,
            locale: "de".into(),
            audience: MarketingAudience {
                locale: Some("xx".into()),
                paid_within_days: Some(0),
            },
        };
        let e = validate(&bad).err().expect("must fail");
        for f in [
            "subject",
            "body",
            "locale",
            "audience.locale",
            "audience.paid_within_days",
        ] {
            assert!(e.fields.contains_key(f), "{f}: {:?}", e.fields);
        }
        let ok = MarketingCampaignInput {
            subject: " Hello ".into(),
            body: " text ".into(),
            format: MarketingFormat::Plain,
            locale: "fa".into(),
            audience: MarketingAudience {
                locale: Some(" ".into()),
                paid_within_days: Some(730),
            },
        };
        let Ok(c) = validate(&ok) else {
            panic!("valid input");
        };
        assert_eq!((c.subject.as_str(), c.body.as_str()), ("Hello", "text"));
        assert_eq!((c.audience_locale, c.paid_days), (None, Some(730)));
    }
}
