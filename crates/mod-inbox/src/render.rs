//! Read-time rendering: kind + params + locale -> title and body.

use kit_http::i18n::Locale;
use ports::orders::{self, LocalizedName};
use serde_json::Value;

use crate::messages::MESSAGES;
use crate::model::NotificationKind;

fn text(code: &str, locale: Locale) -> String {
    MESSAGES
        .iter()
        .find(|m| m.code == code)
        .map(|m| m.get(locale).to_owned())
        .unwrap_or_else(|| code.to_owned())
}

fn param<'a>(params: &'a Value, key: &str) -> &'a str {
    params.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Rial decimal string -> toman with thousands separators; a non-numeric value is shown as is.
pub fn toman(rial: &str) -> String {
    let int_part = rial.split('.').next().unwrap_or("");
    let Ok(n) = int_part.parse::<i128>() else {
        return rial.to_owned();
    };
    let t = (n / 10).unsigned_abs();
    let digits = t.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

fn fill(template: String, vars: &[(&str, String)]) -> String {
    vars.iter()
        .fold(template, |acc, (k, v)| acc.replace(&format!("{{{k}}}"), v))
}

/// Title and body of a notification in `locale`.
pub fn render(kind: NotificationKind, params: &Value, locale: Locale) -> (String, String) {
    let k = kind.as_str();
    let title = text(&format!("inbox_{k}_title"), locale);
    let mut vars: Vec<(&str, String)> = vec![("number", param(params, "number").to_owned())];
    match kind {
        NotificationKind::InvoicePaid => vars.push(("total", toman(param(params, "total")))),
        NotificationKind::OrderStatusChanged => {
            let s = param(params, "status");
            let label = if s.is_empty() {
                String::new()
            } else {
                let code = format!("inbox_status_{s}");
                if MESSAGES.iter().any(|m| m.code == code) {
                    text(&code, locale)
                } else {
                    s.to_owned()
                }
            };
            vars.push(("status", label));
        }
        NotificationKind::OrderRefunded | NotificationKind::WalletTopupSucceeded => {
            vars.push(("amount", toman(param(params, "amount"))));
        }
        NotificationKind::OrderExpiryReminder => {
            let code = locale.code();
            let product: LocalizedName = params
                .get("product")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or(LocalizedName {
                    fa: String::new(),
                    en: String::new(),
                    ar: String::new(),
                });
            let date = params
                .get("expires_at")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok())
                .map(|at| orders::date_text(at, code))
                .unwrap_or_default();
            let days = params.get("days_left").and_then(Value::as_i64).unwrap_or(1);
            vars.push(("product", product.get(code).to_owned()));
            vars.push(("days", orders::days_text(days, code)));
            vars.push(("date", date));
        }
        NotificationKind::OrderDelivered
        | NotificationKind::TicketReplied
        | NotificationKind::FxPaid
        | NotificationKind::FxDone
        | NotificationKind::FxFailed
        | NotificationKind::ReferralInviterRewarded
        | NotificationKind::ReferralRefereeRewarded
        | NotificationKind::WelcomeVoucher => {}
        // The text names the kind (phone or e-mail) only; never a value.
        NotificationKind::ContactChangedByStaff => {
            let word = match (param(params, "kind"), locale) {
                ("phone", Locale::Fa) => "شمارهٔ موبایل",
                ("phone", Locale::Ar) => "رقم الجوال",
                ("phone", Locale::En) => "phone number",
                (_, Locale::Fa) => "نشانی ایمیل",
                (_, Locale::Ar) => "عنوان البريد الإلكتروني",
                (_, Locale::En) => "e-mail address",
            };
            vars.push(("contact", word.to_owned()));
        }
        // Staff names and ISO dates, written by mod-hr when the event was handled (§101).
        NotificationKind::HrLeaveRequested | NotificationKind::HrLeaveCancelled => {
            vars.push(("name", param(params, "name").to_owned()));
            vars.push(("from", param(params, "starts_on").to_owned()));
            vars.push(("to", param(params, "ends_on").to_owned()));
        }
        NotificationKind::HrLeaveDecided => {
            let approved = param(params, "status") == "approved";
            let word = match (approved, locale) {
                (true, Locale::Fa) => "تأیید شد",
                (true, Locale::Ar) => "تمت الموافقة عليه",
                (true, Locale::En) => "approved",
                (false, Locale::Fa) => "رد شد",
                (false, Locale::Ar) => "تم رفضه",
                (false, Locale::En) => "rejected",
            };
            vars.push(("status", word.to_owned()));
            vars.push(("from", param(params, "starts_on").to_owned()));
            vars.push(("to", param(params, "ends_on").to_owned()));
        }
        NotificationKind::HrAnnouncement => {
            vars.push(("title", param(params, "title").to_owned()));
            vars.push(("name", param(params, "name").to_owned()));
        }
        NotificationKind::ProposalDecided => {
            let word = match (param(params, "status"), locale) {
                ("applied", Locale::Fa) => "تأیید و اعمال شد",
                ("applied", Locale::Ar) => "تمت الموافقة عليه وتطبيقه",
                ("applied", Locale::En) => "approved and applied",
                ("failed", Locale::Fa) => "تأیید شد اما اعمال نشد",
                ("failed", Locale::Ar) => "تمت الموافقة عليه لكن لم يُطبَّق",
                ("failed", Locale::En) => "approved but could not be applied",
                ("rejected", Locale::Fa) => "رد شد",
                ("rejected", Locale::Ar) => "تم رفضه",
                ("rejected", Locale::En) => "rejected",
                (_, Locale::Fa) => "منقضی شد",
                (_, Locale::Ar) => "انتهت مهلته",
                (_, Locale::En) => "expired",
            };
            vars.push(("status", word.to_owned()));
            vars.push(("kind", param(params, "proposal_kind").to_owned()));
        }
        // Broadcasts carry their own text and never reach this renderer (see api.rs).
        NotificationKind::Broadcast => return (String::new(), String::new()),
        // The author's plain text, stored in the params when it was sent (decisions §90).
        NotificationKind::StaffMessage => {
            return (
                param(params, "title").to_owned(),
                param(params, "body").to_owned(),
            );
        }
    }
    let body = fill(text(&format!("inbox_{k}_body"), locale), &vars);
    (title, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_reply_text_in_every_locale() {
        let p = serde_json::json!({"number": "T-1001"});
        for (locale, want) in [
            (Locale::Fa, "پاسخ پشتیبانی به تیکت T-1001"),
            (Locale::Ar, "رد الدعم على التذكرة T-1001"),
            (Locale::En, "Support replied to ticket T-1001"),
        ] {
            assert_eq!(render(NotificationKind::TicketReplied, &p, locale).1, want);
        }
    }

    #[test]
    fn contact_change_text_names_the_kind_never_a_value() {
        let phone = serde_json::json!({"kind": "phone"});
        let email = serde_json::json!({"kind": "email"});
        let (title, body) = render(NotificationKind::ContactChangedByStaff, &phone, Locale::En);
        assert_eq!(title, "Your contact details were changed");
        assert!(body.starts_with("Support changed the phone number on your account"));
        let (_, body) = render(NotificationKind::ContactChangedByStaff, &email, Locale::En);
        assert!(
            body.contains("the e-mail address on your account"),
            "{body}"
        );
        let (_, body) = render(NotificationKind::ContactChangedByStaff, &phone, Locale::Fa);
        assert!(body.starts_with("شمارهٔ موبایل حساب شما"), "{body}");
        let (_, body) = render(NotificationKind::ContactChangedByStaff, &email, Locale::Ar);
        assert!(body.contains("عنوان البريد الإلكتروني"), "{body}");
        assert!(!body.contains('{'));
    }

    #[test]
    fn expiry_reminder_text_in_every_locale() {
        let p = serde_json::json!({
            "number": "48213907",
            "product": {"fa": "اسپاتیفای", "en": "Spotify", "ar": ""},
            "expires_at": "2026-12-17T21:00:00Z",
            "days_left": 3,
        });
        for (locale, want) in [
            (
                Locale::Fa,
                "سفارش 48213907 (اسپاتیفای) 3 روز دیگر، در تاریخ 1405/09/27 منقضی می‌شود.",
            ),
            (
                Locale::En,
                "Order 48213907 (Spotify) expires in 3 days, on 2026-12-18.",
            ),
            (
                Locale::Ar,
                "ينتهي الطلب 48213907 (اسپاتیفای) بعد 3 أيام، بتاريخ 2026-12-18.",
            ),
        ] {
            assert_eq!(
                render(NotificationKind::OrderExpiryReminder, &p, locale).1,
                want
            );
        }
    }

    #[test]
    fn hr_texts_in_every_locale() {
        let req =
            serde_json::json!({"name": "Sara", "starts_on": "2026-12-20", "ends_on": "2026-12-22"});
        let dec = serde_json::json!({"status": "rejected", "starts_on": "2026-12-20", "ends_on": "2026-12-22"});
        let ann = serde_json::json!({"title": "Holiday rota", "name": "Sara"});
        for locale in [Locale::Fa, Locale::Ar, Locale::En] {
            for (kind, p) in [
                (NotificationKind::HrLeaveRequested, &req),
                (NotificationKind::HrLeaveCancelled, &req),
                (NotificationKind::HrLeaveDecided, &dec),
                (NotificationKind::HrAnnouncement, &ann),
            ] {
                let (t, b) = render(kind, p, locale);
                assert!(
                    !t.is_empty() && !b.is_empty() && !b.contains('{'),
                    "{kind:?} {b}"
                );
            }
        }
        assert_eq!(
            render(NotificationKind::HrLeaveRequested, &req, Locale::En).1,
            "Sara requested leave from 2026-12-20 to 2026-12-22."
        );
        assert_eq!(
            render(NotificationKind::HrLeaveDecided, &dec, Locale::En).1,
            "Your leave request from 2026-12-20 to 2026-12-22 was rejected."
        );
    }

    #[test]
    fn proposal_decided_text_in_every_locale() {
        for status in ["applied", "failed", "rejected", "expired"] {
            let p = serde_json::json!({"status": status, "proposal_kind": "catalog.product_text"});
            for locale in [Locale::Fa, Locale::Ar, Locale::En] {
                let (t, b) = render(NotificationKind::ProposalDecided, &p, locale);
                assert!(
                    !t.is_empty() && !b.is_empty() && !b.contains('{'),
                    "{status} {b}"
                );
                assert!(b.contains("catalog.product_text"), "{b}");
            }
        }
        let p = serde_json::json!({"status": "rejected", "proposal_kind": "catalog.product_text"});
        assert_eq!(
            render(NotificationKind::ProposalDecided, &p, Locale::En).1,
            "Your proposal \"catalog.product_text\" was rejected."
        );
    }

    #[test]
    fn toman_formats() {
        assert_eq!(toman("12500000"), "1,250,000");
        assert_eq!(toman("10"), "1");
        assert_eq!(toman("5"), "0");
        assert_eq!(toman("12500000.00"), "1,250,000");
        assert_eq!(toman("abc"), "abc");
        assert_eq!(toman("-1000"), "-100");
    }
}
