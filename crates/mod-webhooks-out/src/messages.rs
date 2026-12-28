//! Localized messages for this module's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the codes that clients can get, for the app to register with `kit_http::i18n`.
/// That already knows `internal` and `field_invalid`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "webhook_endpoint_not_found",
        fa: "این وب‌هوک پیدا نشد.",
        ar: "لم يُعثر على هذا الويب هوك.",
        en: "The webhook was not found.",
    },
    Message {
        code: "webhook_delivery_not_found",
        fa: "این ارسال پیدا نشد.",
        ar: "لم يُعثر على هذا الإرسال.",
        en: "The delivery was not found.",
    },
    Message {
        code: "webhook_url_invalid",
        fa: "به این نشانی نمی‌شود پیام فرستاد. نشانی باید عمومی باشد و با https شروع شود.",
        ar: "لا يمكن الإرسال إلى هذا العنوان. يجب أن يكون عامًا وأن يبدأ بـ https.",
        en: "This address cannot be used. It must be public and start with https.",
    },
    Message {
        code: "webhook_endpoints_limit",
        fa: "بیشتر از این نمی‌شود وب‌هوک ساخت.",
        ar: "لا يمكن إنشاء المزيد من الويب هوك.",
        en: "There cannot be more webhooks.",
    },
    Message {
        code: "webhook_endpoint_off",
        fa: "این وب‌هوک خاموش است.",
        ar: "هذا الويب هوك متوقف.",
        en: "The webhook is switched off.",
    },
    Message {
        code: "webhook_delivery_not_retryable",
        fa: "این پیام را نمی‌شود دوباره فرستاد.",
        ar: "لا يمكن إعادة إرسال هذه الرسالة.",
        en: "This message cannot be sent again.",
    },
    Message {
        code: "webhook_requests_limit",
        fa: "درخواست‌ها زیاد بود. کمی بعد دوباره تلاش کنید.",
        ar: "طلبات كثيرة. حاول بعد قليل.",
        en: "Too many requests. Try again in a moment.",
    },
];
