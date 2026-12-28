//! Localized messages for this module's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the codes that clients can get, also of those that a
/// [`Failure`](crate::core::Failure) has, for the app to register with `kit_http::i18n`. That already knows `internal`
/// and `field_invalid`; `not_ready` is for the code that applies events, and no client gets it.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "account_not_found",
        fa: "این حساب پیدا نشد.",
        ar: "لم يُعثر على هذا الحساب.",
        en: "The account was not found.",
    },
    Message {
        code: "account_taken",
        fa: "این حساب جای دیگری متصل است.",
        ar: "هذا الحساب متصل في مكان آخر.",
        en: "The account is connected elsewhere.",
    },
    Message {
        code: "account_disconnected",
        fa: "این حساب متصل نیست.",
        ar: "هذا الحساب غير متصل.",
        en: "The account is not connected.",
    },
    Message {
        code: "channel_not_configured",
        fa: "ارسال در این کانال راه‌اندازی نشده است.",
        ar: "لم يتم إعداد الإرسال على هذه القناة.",
        en: "Sending is not set up for this channel.",
    },
    Message {
        code: "conversation_not_found",
        fa: "این گفتگو پیدا نشد.",
        ar: "لم يُعثر على هذه المحادثة.",
        en: "The conversation was not found.",
    },
    Message {
        code: "message_not_found",
        fa: "این پیام پیدا نشد.",
        ar: "لم يُعثر على هذه الرسالة.",
        en: "The message was not found.",
    },
    Message {
        code: "comment_not_found",
        fa: "این دیدگاه پیدا نشد.",
        ar: "لم يُعثر على هذا التعليق.",
        en: "The comment was not found.",
    },
    Message {
        code: "message_empty",
        fa: "پیام خالی است.",
        ar: "الرسالة فارغة.",
        en: "The message is empty.",
    },
    Message {
        code: "text_too_long",
        fa: "متن برای این کانال بلند است.",
        ar: "النص أطول مما تسمح به هذه القناة.",
        en: "The text is too long for this channel.",
    },
    Message {
        code: "message_unreadable",
        fa: "پیام نویسهٔ نامعتبر دارد.",
        ar: "تحتوي الرسالة على رمز غير صالح.",
        en: "The message has an invalid character.",
    },
    Message {
        code: "window_closed",
        fa: "مهلت پاسخ در این کانال تمام شده است.",
        ar: "انتهت مهلة الرد على هذه القناة.",
        en: "The time to answer on this channel is over.",
    },
    Message {
        code: "template_required",
        fa: "حالا فقط قالب تأییدشده فرستاده می‌شود.",
        ar: "يمكن الآن إرسال قالب معتمد فقط.",
        en: "Only an approved template can be sent now.",
    },
    Message {
        code: "person_required",
        fa: "حالا فقط یک انسان می‌تواند پاسخ بدهد.",
        ar: "يمكن الآن لشخص فقط أن يرد.",
        en: "Only a person can answer now.",
    },
    Message {
        code: "refused",
        fa: "کانال این پیام را نپذیرفت.",
        ar: "رفضت القناة هذه الرسالة.",
        en: "The channel did not accept the message.",
    },
    Message {
        code: "unreachable",
        fa: "به کانال دسترسی نبود و پیام فرستاده نشد.",
        ar: "تعذر الوصول إلى القناة ولم تُرسل الرسالة.",
        en: "The channel could not be reached and the message was not sent.",
    },
    Message {
        code: "unconfirmed",
        fa: "معلوم نیست پیام رسیده باشد. پیش از ارسال دوباره گفتگو را ببینید.",
        ar: "لا يُعرف هل وصلت الرسالة. راجع المحادثة قبل الإرسال مجددًا.",
        en: "It is not known whether the message arrived. Check the chat before sending it again.",
    },
    Message {
        code: "not_delivered",
        fa: "پیام به گیرنده نرسید.",
        ar: "لم تصل الرسالة إلى المستلم.",
        en: "The message was not delivered.",
    },
    Message {
        code: "idempotency_key_reused",
        fa: "این کلید برای پیام دیگری استفاده شده است.",
        ar: "استُخدم هذا المفتاح لرسالة أخرى.",
        en: "The idempotency key was used for another message.",
    },
    Message {
        code: "reply_target_not_found",
        fa: "پیامی که به آن پاسخ می‌دهید در این گفتگو نیست.",
        ar: "الرسالة التي ترد عليها ليست في هذه المحادثة.",
        en: "The message to answer is not in this conversation.",
    },
    Message {
        code: "reply_not_allowed",
        fa: "به این پیام نمی‌شود پاسخ داد.",
        ar: "لا يمكن الرد على هذه الرسالة.",
        en: "This message cannot be answered.",
    },
    Message {
        code: "not_retryable",
        fa: "فقط پیام ناموفق دوباره فرستاده می‌شود.",
        ar: "يمكن إعادة إرسال الرسائل الفاشلة فقط.",
        en: "Only a failed message can be sent again.",
    },
    Message {
        code: "edit_not_allowed",
        fa: "این پیام را نمی‌شود ویرایش کرد.",
        ar: "لا يمكن تعديل هذه الرسالة.",
        en: "This message cannot be edited.",
    },
    Message {
        code: "delete_not_allowed",
        fa: "این پیام را نمی‌شود پس گرفت.",
        ar: "لا يمكن سحب هذه الرسالة.",
        en: "This message cannot be taken back.",
    },
];
