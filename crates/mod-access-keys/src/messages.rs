//! Localized messages for this module's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the codes that a program with a key can get, for the app to register with
/// `kit_http::i18n`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "invalid_api_key",
        fa: "کلید دسترسی نامعتبر است.",
        ar: "مفتاح الوصول غير صالح.",
        en: "The API key is not valid.",
    },
    Message {
        code: "api_key_revoked",
        fa: "این کلید دسترسی باطل شده است.",
        ar: "تم إلغاء مفتاح الوصول هذا.",
        en: "This API key was revoked.",
    },
    Message {
        code: "api_key_expired",
        fa: "مهلت این کلید دسترسی تمام شده است.",
        ar: "انتهت صلاحية مفتاح الوصول هذا.",
        en: "This API key has expired.",
    },
    Message {
        code: "api_key_orphaned",
        fa: "سازندهٔ این کلید دیگر اجازهٔ لازم را ندارد.",
        ar: "لم يعد منشئ هذا المفتاح يملك الصلاحية اللازمة.",
        en: "The person who made this API key no longer has the permission for it.",
    },
    Message {
        code: "workspace_suspended",
        fa: "این فضای کاری معلق شده است.",
        ar: "مساحة العمل هذه معلّقة.",
        en: "This workspace is suspended.",
    },
    Message {
        code: "key_surface_not_allowed",
        fa: "این کلید برای اینجا ساخته نشده است.",
        ar: "لم يُنشأ هذا المفتاح للاستخدام هنا.",
        en: "This API key was not made for use here.",
    },
    Message {
        code: "insufficient_scope",
        fa: "این کلید اجازهٔ این کار را ندارد.",
        ar: "لا يملك هذا المفتاح صلاحية هذا الإجراء.",
        en: "This API key may not do this.",
    },
    Message {
        code: "token_not_allowed",
        fa: "کلید دسترسی در این نشانی کار نمی‌کند.",
        ar: "لا تعمل مفاتيح الوصول على هذا العنوان.",
        en: "API keys do not work at this address.",
    },
];
