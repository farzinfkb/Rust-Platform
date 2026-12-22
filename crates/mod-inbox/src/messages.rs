//! Texts of the module's own error codes (fa/ar/en). The texts of the app's notification kinds
//! live in the app, next to its catalog.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the module's field codes, for the app to register with
/// `kit_http::i18n`.
pub static MESSAGES: &[Message] = &[
    // Field-level codes of the staff broadcast endpoints.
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
    // Field codes of POST /admin/notifications/send.
    Message {
        code: "reason_required",
        fa: "دلیل را بنویسید (حداقل ۳ نویسه).",
        ar: "اكتب السبب (3 أحرف على الأقل).",
        en: "Give a reason (at least 3 characters).",
    },
    Message {
        code: "too_many_recipients",
        fa: "حداکثر ۵۰۰ کاربر در هر ارسال مجاز است.",
        ar: "الحد الأقصى 500 مستخدم في كل إرسال.",
        en: "At most 500 users per send.",
    },
    Message {
        code: "html_not_allowed",
        fa: "متن باید ساده باشد؛ کد HTML مجاز نیست.",
        ar: "يجب أن يكون النص عاديا؛ لا يسمح بشيفرة HTML.",
        en: "Plain text only; HTML markup is not allowed.",
    },
];
