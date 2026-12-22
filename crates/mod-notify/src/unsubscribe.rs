//! One-click marketing unsubscribe (RFC 8058).
//!
//! The link in every campaign mail carries a signed token `u1.<payload>.<mac>`: the payload is the
//! customer id and the campaign id (16 bytes each), the mac an HMAC-SHA256 over a fixed label and
//! the payload, under a key derived from the server key. Tokens do not expire (an old mail must
//! still work) and carry no address. Verification is constant time; any malformed, truncated or
//! altered token is the same `invalid_unsubscribe_link` answer.
//!
//! * `GET` shows a small confirmation page and changes nothing (mail scanners open links).
//! * `POST` switches the `marketing` e-mail consent off. It is what the `List-Unsubscribe-Post`
//!   header points to (the body is `List-Unsubscribe=One-Click`) and what the page's button sends
//!   (it adds `confirm=1`, which makes the answer a page instead of JSON). Repeating it is a
//!   no-op that answers the same.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRef, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use kit_db::Uuid;
use kit_http::{ApiError, Path};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::Notify;
use crate::mail::escape_html;
use crate::preferences::{CAT_MARKETING, DeliveryChannel};
use crate::util::db_err;

type HmacSha256 = Hmac<Sha256>;

const PREFIX: &str = "u1.";
/// Longer than any token we sign (3 + 43 + 1 + 43), so junk is refused before it is decoded.
const MAX_TOKEN_LEN: usize = 128;

/// The two domain-separation labels of an app's tokens: `key` derives the signing key from the
/// server secret, `mac` prefixes every signed payload. Use two different, app-specific byte
/// strings and never change them: a new label invalidates every link already mailed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignerLabels {
    /// Input of the signing-key derivation.
    pub key: &'static [u8],
    /// Prefix of every signed payload.
    pub mac: &'static [u8],
}

/// Signs and verifies unsubscribe tokens.
#[derive(Clone)]
pub struct UnsubscribeSigner {
    key: [u8; 32],
    mac_label: &'static [u8],
}

impl std::fmt::Debug for UnsubscribeSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnsubscribeSigner(..)")
    }
}

#[allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "HMAC takes a key of any length"
)]
impl UnsubscribeSigner {
    /// Derives the signing key from a server secret (never used directly, so the secret's other
    /// uses cannot be turned into valid tokens): `HMAC-SHA256(master, labels.key)`.
    pub fn derive(master: &[u8], labels: SignerLabels) -> Self {
        let mut mac = HmacSha256::new_from_slice(master).expect("any key length is accepted");
        mac.update(labels.key);
        UnsubscribeSigner {
            key: mac.finalize().into_bytes().into(),
            mac_label: labels.mac,
        }
    }

    fn mac(&self, payload: &[u8; 32]) -> HmacSha256 {
        let mut m = HmacSha256::new_from_slice(&self.key).expect("any key length is accepted");
        m.update(self.mac_label);
        m.update(payload);
        m
    }

    /// The token for `user` and `campaign` (a test mail names the real campaign too).
    pub fn sign(&self, user: Uuid, campaign: Uuid) -> String {
        let mut payload = [0u8; 32];
        payload[..16].copy_from_slice(user.as_bytes());
        payload[16..].copy_from_slice(campaign.as_bytes());
        let tag = self.mac(&payload).finalize().into_bytes();
        format!(
            "{PREFIX}{}.{}",
            URL_SAFE_NO_PAD.encode(payload),
            URL_SAFE_NO_PAD.encode(tag)
        )
    }

    /// `(user, campaign)` of a genuine token; `None` for anything else.
    pub fn verify(&self, token: &str) -> Option<(Uuid, Uuid)> {
        if token.len() > MAX_TOKEN_LEN {
            return None;
        }
        let rest = token.strip_prefix(PREFIX)?;
        let (payload, tag) = rest.split_once('.')?;
        let payload: [u8; 32] = URL_SAFE_NO_PAD.decode(payload).ok()?.try_into().ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        // `verify_slice` compares in constant time.
        self.mac(&payload).verify_slice(&tag).ok()?;
        let user = Uuid::from_slice(&payload[..16]).ok()?;
        let campaign = Uuid::from_slice(&payload[16..]).ok()?;
        Some((user, campaign))
    }
}

/// Switches the customer's marketing e-mail consent off and notes it on the campaign row.
/// Idempotent: a repeat writes nothing new.
pub(crate) async fn apply(
    pool: &sqlx::PgPool,
    user: Uuid,
    campaign: Uuid,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO notify.notification_preferences (user_id, category, channel, enabled)
         VALUES ($1, $2, $3, false)
         ON CONFLICT (user_id, category, channel)
         DO UPDATE SET enabled = false, updated_at = now()
         WHERE notify.notification_preferences.enabled",
    )
    .bind(user)
    .bind(CAT_MARKETING)
    .bind(DeliveryChannel::Email.key())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE notify.campaign_recipients SET unsubscribed_at = now()
          WHERE campaign_id = $1 AND user_id = $2 AND unsubscribed_at IS NULL",
    )
    .bind(campaign)
    .bind(user)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// The answer of `POST /public/unsubscribe/{token}`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UnsubscribeResult {
    /// Always true: marketing e-mail is off for this customer now (and was before, on a repeat).
    pub unsubscribed: bool,
}

pub(crate) fn result_example() -> Value {
    json!({"unsubscribed": true})
}

fn invalid() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_unsubscribe_link",
        "This unsubscribe link is not valid",
    )
}

struct Page {
    title: &'static str,
    text: &'static str,
    button: Option<&'static str>,
}

fn page_text(locale: kit_http::i18n::Locale, state: &str) -> Page {
    use kit_http::i18n::Locale::{Ar, En};
    match (state, locale) {
        ("ask", En) => Page {
            title: "Unsubscribe",
            text: "Stop receiving marketing e-mail from us? Order and security messages are not affected.",
            button: Some("Unsubscribe"),
        },
        ("ask", Ar) => Page {
            title: "إلغاء الاشتراك",
            text: "هل تريد التوقف عن تلقي رسائلنا التسويقية؟ رسائل الطلبات والأمان لن تتأثر.",
            button: Some("إلغاء الاشتراك"),
        },
        ("ask", _) => Page {
            title: "لغو دریافت ایمیل تبلیغاتی",
            text: "می‌خواهید دیگر ایمیل تبلیغاتی دریافت نکنید؟ پیام‌های سفارش و امنیت حساب ادامه می‌یابد.",
            button: Some("لغو دریافت"),
        },
        ("done", En) => Page {
            title: "Unsubscribed",
            text: "You will not receive marketing e-mail from us any more.",
            button: None,
        },
        ("done", Ar) => Page {
            title: "تم إلغاء الاشتراك",
            text: "لن تصلك رسائلنا التسويقية بعد الآن.",
            button: None,
        },
        ("done", _) => Page {
            title: "لغو شد",
            text: "دیگر ایمیل تبلیغاتی برای شما ارسال نمی‌شود.",
            button: None,
        },
        (_, En) => Page {
            title: "Link not valid",
            text: "This unsubscribe link is not valid.",
            button: None,
        },
        (_, Ar) => Page {
            title: "الرابط غير صالح",
            text: "رابط إلغاء الاشتراك هذا غير صالح.",
            button: None,
        },
        (_, _) => Page {
            title: "پیوند نامعتبر",
            text: "این پیوند لغو دریافت معتبر نیست.",
            button: None,
        },
    }
}

fn html_response(status: StatusCode, state: &str) -> Response {
    let locale = kit_http::i18n::current();
    let p = page_text(locale, state);
    let dir = if matches!(locale, kit_http::i18n::Locale::En) {
        "ltr"
    } else {
        "rtl"
    };
    let form = p.button.map_or_else(String::new, |b| {
        format!(
            "<form method=\"post\" action=\"\"><input type=\"hidden\" name=\"confirm\" value=\"1\"><button type=\"submit\" style=\"font-size:16px;padding:10px 20px\">{}</button></form>",
            escape_html(b)
        )
    });
    let html = format!(
        "<!DOCTYPE html><html dir=\"{dir}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"robots\" content=\"noindex\"><title>{t}</title></head><body style=\"font-family:Tahoma,Arial,sans-serif;max-width:480px;margin:48px auto;padding:0 16px\"><h1 style=\"font-size:22px\">{t}</h1><p>{x}</p>{form}</body></html>",
        t = escape_html(p.title),
        x = escape_html(p.text),
    );
    let mut resp = (status, html).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    // The token is in the URL: keep it out of caches, referrers and search indexes.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    resp
}

pub(crate) async fn confirm_page<S>(State(s): State<S>, Path(token): Path<String>) -> Response
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let ok = n
        .campaign_deps()
        .and_then(|d| d.signer.verify(&token))
        .is_some();
    if ok {
        html_response(StatusCode::OK, "ask")
    } else {
        html_response(StatusCode::BAD_REQUEST, "invalid")
    }
}

pub(crate) async fn unsubscribe<S>(
    State(s): State<S>,
    Path(token): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    // The page's own button posts `confirm=1`; mail clients post `List-Unsubscribe=One-Click`.
    let from_page = body.len() <= 256 && body.windows(9).any(|w| w == b"confirm=1");
    let verified = n.campaign_deps().and_then(|d| d.signer.verify(&token));
    let Some((user, campaign)) = verified else {
        return if from_page {
            Ok(html_response(StatusCode::BAD_REQUEST, "invalid"))
        } else {
            Err(invalid())
        };
    };
    apply(n.db().pool(), user, campaign).await.map_err(db_err)?;
    tracing::info!("marketing unsubscribe applied");
    if from_page {
        Ok(html_response(StatusCode::OK, "done"))
    } else {
        Ok(Json(UnsubscribeResult { unsubscribed: true }).into_response())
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

    const LABELS: SignerLabels = SignerLabels {
        key: b"test.notify.unsubscribe.key.v1",
        mac: b"test.notify.unsubscribe.mac.v1",
    };

    /// The token layout, rebuilt by hand: `u1.` + base64url(user || campaign) + `.` +
    /// base64url(HMAC(HMAC(master, key label), mac label || payload)). Apps rely on it: links
    /// already mailed must keep verifying after an upgrade.
    #[test]
    fn the_token_is_the_documented_hmac_construction() {
        let master = b"fixture-master-key-0123456789abcdef";
        let user = Uuid::parse_str("0190f2a4-7b1c-7d3e-8f00-123456789abc").unwrap();
        let campaign = Uuid::parse_str("0190f2a4-7b1c-7d3e-8f00-cba987654321").unwrap();
        let mut k = HmacSha256::new_from_slice(master).unwrap();
        k.update(LABELS.key);
        let key = k.finalize().into_bytes();
        let mut payload = Vec::from(*user.as_bytes());
        payload.extend_from_slice(campaign.as_bytes());
        let mut m = HmacSha256::new_from_slice(&key).unwrap();
        m.update(LABELS.mac);
        m.update(&payload);
        let expected = format!(
            "u1.{}.{}",
            URL_SAFE_NO_PAD.encode(&payload),
            URL_SAFE_NO_PAD.encode(m.finalize().into_bytes())
        );
        let s = UnsubscribeSigner::derive(master, LABELS);
        assert_eq!(s.sign(user, campaign), expected);
        assert_eq!(s.verify(&expected), Some((user, campaign)));
        // Each label matters: swapping either refuses the token.
        for labels in [
            SignerLabels {
                key: b"other",
                ..LABELS
            },
            SignerLabels {
                mac: b"other",
                ..LABELS
            },
        ] {
            assert_eq!(
                UnsubscribeSigner::derive(master, labels).verify(&expected),
                None
            );
        }
    }

    #[test]
    fn token_round_trip_and_tampering() {
        let s = UnsubscribeSigner::derive(b"test master key 0123456789abcdef", LABELS);
        let (u, c) = (Uuid::from_u128(7), Uuid::from_u128(9));
        let t = s.sign(u, c);
        assert!(t.len() <= MAX_TOKEN_LEN, "{}", t.len());
        assert_eq!(s.verify(&t), Some((u, c)));
        // Another key refuses it.
        let other = UnsubscribeSigner::derive(b"another master key 0123456789ab", LABELS);
        assert_eq!(other.verify(&t), None);
        // Every single-character change is refused (payload, mac, prefix, separators).
        for i in 0..t.len() {
            let mut bytes = t.clone().into_bytes();
            bytes[i] = if bytes[i] == b'A' { b'B' } else { b'A' };
            let bad = String::from_utf8(bytes).unwrap();
            if bad != t {
                assert_eq!(s.verify(&bad), None, "changed at {i}");
            }
        }
        // Truncation, extension, junk.
        assert_eq!(s.verify(&t[..t.len() - 1]), None);
        assert_eq!(s.verify(&format!("{t}A")), None);
        assert_eq!(s.verify(""), None);
        assert_eq!(s.verify("u1."), None);
        assert_eq!(s.verify("u1.a.b"), None);
        assert_eq!(s.verify(&"x".repeat(500)), None);
        // A payload re-signed with the user swapped does not carry the old mac.
        let swapped = s.sign(Uuid::from_u128(8), c);
        let mixed = format!(
            "{}.{}",
            swapped.rsplit_once('.').unwrap().0,
            t.rsplit_once('.').unwrap().1
        );
        assert_eq!(s.verify(&mixed), None);
    }
}
