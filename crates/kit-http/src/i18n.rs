//! Localized messages for error codes. Modules register their messages at startup; the
//! `localize` middleware picks the request locale from `Accept-Language` (fa default).

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use axum::{
    extract::Request,
    http::{
        HeaderValue,
        header::{ACCEPT_LANGUAGE, VARY},
    },
    middleware::Next,
    response::Response,
};

/// A language error messages are available in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Locale {
    /// Persian, used when a request asks for none of the supported languages.
    #[default]
    Fa,
    /// Arabic.
    Ar,
    /// English.
    En,
}

impl Locale {
    /// The two-letter language code: `fa`, `ar` or `en`.
    pub fn code(self) -> &'static str {
        match self {
            Locale::Fa => "fa",
            Locale::Ar => "ar",
            Locale::En => "en",
        }
    }

    /// Picks the first supported language from an `Accept-Language` header value.
    pub fn negotiate(header: &str) -> Self {
        let mut best = (0.0, Locale::Fa);
        for part in header.split(',') {
            let mut params = part.split(';').map(str::trim);
            let Some(locale) = params.next().and_then(Self::of_tag) else {
                continue;
            };
            let q = params.find_map(|p| p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")));
            // RFC 9110: `q=0` means "not acceptable"; NaN and values above 1 are malformed.
            let q: f32 = q.map_or(Ok(1.0), str::parse).unwrap_or(0.0);
            // Of equals the first one counts.
            if q <= 1.0 && q > best.0 {
                best = (q, locale);
            }
        }
        best.1
    }

    /// The locale of a language tag such as `en-US`, if it is one of the three.
    fn of_tag(tag: &str) -> Option<Self> {
        let primary = tag.split('-').next()?;
        [Locale::Fa, Locale::Ar, Locale::En]
            .into_iter()
            .find(|l| primary.eq_ignore_ascii_case(l.code()))
    }
}

/// One message in the three locales.
#[derive(Debug, Clone, Copy)]
pub struct Message {
    /// The error code or field message code this text belongs to.
    pub code: &'static str,
    /// Persian text.
    pub fa: &'static str,
    /// Arabic text.
    pub ar: &'static str,
    /// English text.
    pub en: &'static str,
}

impl Message {
    /// The text in locale `l`.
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
        for msg in KIT_MESSAGES.iter().chain(KIT_FIELD_MESSAGES) {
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

/// A message whose texts are read at startup, such as from a file of translations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedMessage {
    /// The error code or field message code this text belongs to.
    pub code: String,
    /// Persian text.
    pub fa: String,
    /// Arabic text.
    pub ar: String,
    /// English text.
    pub en: String,
}

/// [`register`] for messages that are not constants. The texts are kept until the process ends, also when a later
/// registration replaces them: call it once at startup.
pub fn register_owned(messages: impl IntoIterator<Item = OwnedMessage>) {
    let messages: Vec<Message> = messages
        .into_iter()
        .map(|m| Message {
            code: m.code.leak(),
            fa: m.fa.leak(),
            ar: m.ar.leak(),
            en: m.en.leak(),
        })
        .collect();
    register(&messages);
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

/// Runs `f` as part of a request in this locale: for work that a request hands to a task of its own, which does not know
/// what [`current`] was.
pub async fn with_locale<F: Future>(locale: Locale, f: F) -> F::Output {
    LOCALE.scope(locale, f).await
}

/// Middleware: sets the request locale from `Accept-Language`, and says so in `Vary`: a cache must not
/// give one visitor's language to the next.
pub async fn localize(req: Request, next: Next) -> Response {
    let locale = req
        .headers()
        .get(ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(Locale::negotiate)
        .unwrap_or_default();
    let mut resp = LOCALE.scope(locale, next.run(req)).await;
    resp.headers_mut()
        .append(VARY, HeaderValue::from_static("accept-language"));
    resp
}

/// Messages for the error codes the kits themselves emit. Every one of them is in the `ErrorCode` of
/// every app's OpenAPI document, so codes of single input fields are in [`KIT_FIELD_MESSAGES`].
pub const KIT_MESSAGES: &[Message] = &[
    Message {
        code: "not_found",
        fa: "پیدا نشد.",
        ar: "غير موجود.",
        en: "Not found.",
    },
    Message {
        code: "method_not_allowed",
        fa: "این عملیات برای این نشانی ممکن نیست.",
        ar: "هذه العملية غير متاحة لهذا العنوان.",
        en: "This method is not allowed here.",
    },
    Message {
        code: "not_authenticated",
        fa: "ابتدا وارد حساب شوید.",
        ar: "يرجى تسجيل الدخول أولاً.",
        en: "Please sign in first.",
    },
    Message {
        code: "ambiguous_credentials",
        fa: "هم کوکی نشست و هم توکن ارسال شده است؛ فقط یکی را بفرستید.",
        ar: "تم إرسال ملف تعريف الارتباط والرمز معاً؛ أرسل أحدهما فقط.",
        en: "A session cookie and a bearer token were both sent; send only one.",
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

/// Messages for the codes the kits put on single fields (`error.fields`), which are never an
/// `error.code`. The `field_*` codes are common to all modules: one that registers them again uses
/// these texts, or the text would depend on the order of registration.
pub const KIT_FIELD_MESSAGES: &[Message] = &[
    Message {
        code: "field_required",
        fa: "این فیلد الزامی است.",
        ar: "هذا الحقل مطلوب.",
        en: "This field is required.",
    },
    Message {
        code: "field_invalid",
        fa: "مقدار واردشده معتبر نیست.",
        ar: "القيمة المدخلة غير صالحة.",
        en: "The value is not valid.",
    },
    Message {
        code: "field_too_long",
        fa: "متن واردشده بلندتر از حد مجاز است.",
        ar: "النص المدخل أطول من الحد المسموح.",
        en: "The text is longer than allowed.",
    },
    Message {
        code: "body_content_type",
        fa: "نوع محتوای درخواست باید application/json باشد.",
        ar: "يجب أن يكون نوع محتوى الطلب application/json.",
        en: "Content-Type must be application/json",
    },
    Message {
        code: "body_malformed",
        fa: "متن درخواست JSON معتبر نیست.",
        ar: "نص الطلب ليس JSON صالحاً.",
        en: "Malformed JSON",
    },
    Message {
        code: "body_fields_invalid",
        fa: "بعضی از فیلدها نامعتبرند یا ارسال نشده‌اند.",
        ar: "بعض الحقول غير صالحة أو مفقودة.",
        en: "Invalid or missing fields",
    },
];

#[cfg(test)]
mod tests {
    use super::{
        KIT_FIELD_MESSAGES, KIT_MESSAGES, Locale, OwnedMessage, current, lookup, register_owned,
        with_locale,
    };

    #[test]
    fn every_kit_code_has_one_text_per_language() {
        let mut seen = std::collections::HashSet::new();
        for m in KIT_MESSAGES.iter().chain(KIT_FIELD_MESSAGES) {
            assert!(seen.insert(m.code), "{} twice", m.code);
            for l in [Locale::Fa, Locale::Ar, Locale::En] {
                assert!(!m.get(l).is_empty(), "{} {}", m.code, l.code());
                assert_eq!(lookup(m.code, l), Some(m.get(l)));
            }
        }
    }

    #[test]
    fn messages_can_come_from_a_file() {
        let of = |en: &str| OwnedMessage {
            code: "from_a_file".into(),
            fa: "فارسی".into(),
            ar: "عربي".into(),
            en: en.into(),
        };
        register_owned([of("First"), of("Second")]);
        assert_eq!(lookup("from_a_file", Locale::En), Some("Second"));
        assert_eq!(lookup("from_a_file", Locale::Fa), Some("فارسی"));
        assert!(super::registered_codes().contains(&"from_a_file"));
    }

    #[tokio::test]
    async fn a_task_of_its_own_can_have_the_locale_of_its_request() {
        let locale = with_locale(Locale::Ar, async {
            let known = current();
            let lost = tokio::spawn(async { current() }).await.unwrap();
            let kept = tokio::spawn(with_locale(known, async { current() }));
            (known, lost, kept.await.unwrap())
        });
        assert_eq!(locale.await, (Locale::Ar, Locale::Fa, Locale::Ar));
        assert_eq!(current(), Locale::Fa);
    }

    #[test]
    fn negotiation_follows_quality_values() {
        assert_eq!(Locale::negotiate("en;q=0.5, ar;q=0.9"), Locale::Ar);
        assert_eq!(Locale::negotiate("fr, en-US;q=0.8"), Locale::En);
        // "Not acceptable", malformed and out-of-range values are skipped.
        assert_eq!(Locale::negotiate("ar;q=0, en;q=0.1"), Locale::En);
        assert_eq!(Locale::negotiate("ar;q=NaN, en;q=0.1"), Locale::En);
        assert_eq!(Locale::negotiate("ar;q=7, en;q=0.1"), Locale::En);
        assert_eq!(Locale::negotiate("ar;Q=0.2, en;Q=0.3"), Locale::En);
        // Of equals the first one counts, and a tag that only starts like one of the three is another language.
        assert_eq!(Locale::negotiate("en, ar"), Locale::En);
        assert_eq!(Locale::negotiate("enm, ar"), Locale::Ar);
        assert_eq!(Locale::negotiate(""), Locale::Fa);
    }
}
