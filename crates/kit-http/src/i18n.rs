//! Localized messages for error codes. Modules register their messages at startup; the
//! `localize` middleware picks the request locale from `Accept-Language` (fa default).

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use axum::{extract::Request, http::header::ACCEPT_LANGUAGE, middleware::Next, response::Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Locale {
    #[default]
    Fa,
    Ar,
    En,
}

impl Locale {
    pub fn code(self) -> &'static str {
        match self {
            Locale::Fa => "fa",
            Locale::Ar => "ar",
            Locale::En => "en",
        }
    }

    /// Picks the first supported language from an `Accept-Language` header value.
    pub fn negotiate(header: &str) -> Self {
        let mut langs: Vec<(f32, &str)> = header
            .split(',')
            .filter_map(|part| {
                let mut it = part.trim().split(';');
                let tag = it.next()?.trim();
                let q: f32 = match it.find_map(|p| p.trim().strip_prefix("q=")) {
                    Some(q) => q.parse().ok()?,
                    None => 1.0,
                };
                // RFC 9110: `q=0` means "not acceptable"; NaN and values above 1 are malformed.
                (q > 0.0 && q <= 1.0).then_some((q, tag))
            })
            .collect();
        langs.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, tag) in langs {
            let primary = tag.split('-').next().unwrap_or("").to_ascii_lowercase();
            match primary.as_str() {
                "fa" => return Locale::Fa,
                "ar" => return Locale::Ar,
                "en" => return Locale::En,
                _ => {}
            }
        }
        Locale::Fa
    }
}

/// One message in the three locales.
#[derive(Debug, Clone, Copy)]
pub struct Message {
    pub code: &'static str,
    pub fa: &'static str,
    pub ar: &'static str,
    pub en: &'static str,
}

impl Message {
    pub fn get(&self, l: Locale) -> &'static str {
        match l {
            Locale::Fa => self.fa,
            Locale::Ar => self.ar,
            Locale::En => self.en,
        }
    }
}

fn catalog() -> &'static RwLock<HashMap<&'static str, Message>> {
    static C: OnceLock<RwLock<HashMap<&'static str, Message>>> = OnceLock::new();
    C.get_or_init(|| {
        let mut m = HashMap::new();
        for msg in KIT_MESSAGES {
            m.insert(msg.code, *msg);
        }
        RwLock::new(m)
    })
}

/// Registers a module's messages (call once at startup). Later registrations override.
pub fn register(messages: &[Message]) {
    if let Ok(mut c) = catalog().write() {
        for m in messages {
            c.insert(m.code, *m);
        }
    }
}

/// Every registered code (for tests checking that all declared error codes are translated).
pub fn registered_codes() -> Vec<&'static str> {
    catalog()
        .read()
        .map(|c| c.keys().copied().collect())
        .unwrap_or_default()
}

/// The message for `code` in `locale`, if registered.
pub fn lookup(code: &str, locale: Locale) -> Option<&'static str> {
    catalog().read().ok()?.get(code).map(|m| m.get(locale))
}

tokio::task_local! {
    static LOCALE: Locale;
}

/// The current request's locale (fa outside a request).
pub fn current() -> Locale {
    LOCALE.try_with(|l| *l).unwrap_or_default()
}

/// Middleware: sets the request locale from `Accept-Language`.
pub async fn localize(req: Request, next: Next) -> Response {
    let locale = req
        .headers()
        .get(ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(Locale::negotiate)
        .unwrap_or_default();
    LOCALE.scope(locale, next.run(req)).await
}

/// Messages for the codes the kit itself emits.
pub const KIT_MESSAGES: &[Message] = &[
    Message {
        code: "not_found",
        fa: "پیدا نشد.",
        ar: "غير موجود.",
        en: "Not found.",
    },
    Message {
        code: "not_authenticated",
        fa: "ابتدا وارد حساب شوید.",
        ar: "يرجى تسجيل الدخول أولاً.",
        en: "Please sign in first.",
    },
    Message {
        code: "permission_denied",
        fa: "اجازهٔ این کار را ندارید.",
        ar: "ليس لديك إذن للقيام بذلك.",
        en: "You are not allowed to do this.",
    },
    Message {
        code: "session_required",
        fa: "برای این کار باید با حساب خود وارد شوید؛ توکن API پذیرفته نیست.",
        ar: "يتطلب هذا الإجراء تسجيل الدخول؛ لا يُقبل رمز API.",
        en: "This needs a signed-in session, not an API token.",
    },
    Message {
        code: "payload_too_large",
        fa: "حجم درخواست بیش از حد مجاز است.",
        ar: "حجم الطلب أكبر من المسموح.",
        en: "The request is too large.",
    },
    Message {
        code: "account_deleted",
        fa: "این حساب حذف شده است.",
        ar: "تم حذف هذا الحساب.",
        en: "This account has been deleted.",
    },
    Message {
        code: "csrf_failed",
        fa: "نشست منقضی شده؛ صفحه را دوباره بارگذاری کنید.",
        ar: "انتهت الجلسة؛ أعد تحميل الصفحة.",
        en: "Session check failed; reload the page.",
    },
    Message {
        code: "validation_failed",
        fa: "اطلاعات واردشده معتبر نیست.",
        ar: "البيانات المدخلة غير صالحة.",
        en: "The submitted data is invalid.",
    },
    Message {
        code: "rate_limited",
        fa: "تعداد درخواست‌ها زیاد است؛ کمی بعد دوباره تلاش کنید.",
        ar: "طلبات كثيرة؛ حاول لاحقاً.",
        en: "Too many requests; try again later.",
    },
    Message {
        code: "precondition_required",
        fa: "نسخهٔ فعلی (If-Match) ارسال نشده است.",
        ar: "لم يتم إرسال الإصدار الحالي (If-Match).",
        en: "If-Match header is required.",
    },
    Message {
        code: "precondition_failed",
        fa: "این مورد در این فاصله تغییر کرده؛ دوباره بارگذاری کنید.",
        ar: "تم تعديل هذا العنصر؛ أعد التحميل.",
        en: "This item changed meanwhile; reload it.",
    },
    Message {
        code: "idempotency_conflict",
        fa: "همین درخواست در حال انجام است.",
        ar: "هذا الطلب قيد التنفيذ.",
        en: "The same request is already in progress.",
    },
    Message {
        code: "idempotency_mismatch",
        fa: "این کلید یکتا قبلاً با دادهٔ دیگری استفاده شده است.",
        ar: "تم استخدام هذا المفتاح مع بيانات مختلفة.",
        en: "This Idempotency-Key was used with a different body.",
    },
    Message {
        code: "internal_error",
        fa: "خطای داخلی؛ لطفاً دوباره تلاش کنید.",
        ar: "خطأ داخلي؛ حاول مرة أخرى.",
        en: "Internal error; please try again.",
    },
];

#[cfg(test)]
mod tests {
    use super::Locale;

    #[test]
    fn negotiation_follows_quality_values() {
        assert_eq!(Locale::negotiate("en;q=0.5, ar;q=0.9"), Locale::Ar);
        assert_eq!(Locale::negotiate("fr, en-US;q=0.8"), Locale::En);
        // "Not acceptable", malformed and out-of-range values are skipped.
        assert_eq!(Locale::negotiate("ar;q=0, en;q=0.1"), Locale::En);
        assert_eq!(Locale::negotiate("ar;q=NaN, en;q=0.1"), Locale::En);
        assert_eq!(Locale::negotiate("ar;q=7, en;q=0.1"), Locale::En);
        assert_eq!(Locale::negotiate(""), Locale::Fa);
    }
}
