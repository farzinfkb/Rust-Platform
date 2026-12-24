//! Localized messages for this module's field-error codes.

use kit_http::i18n::Message;

/// fa/ar/en texts of the `bot_text_*` field codes; app-server adds them to its error catalogue.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "bot_text_empty",
        fa: "متن نمی‌تواند خالی باشد.",
        ar: "لا يمكن أن يكون النص فارغًا.",
        en: "The text cannot be empty.",
    },
    Message {
        code: "bot_text_too_long",
        fa: "متن از ۴۰۹۶ نویسه بلندتر است.",
        ar: "النص أطول من 4096 حرفًا.",
        en: "The text is longer than 4096 characters.",
    },
    Message {
        code: "bot_text_command_too_long",
        fa: "توضیح دستور از ۲۵۶ نویسه بلندتر است.",
        ar: "وصف الأمر أطول من 256 حرفًا.",
        en: "The command description is longer than 256 characters.",
    },
    Message {
        code: "bot_text_unknown_placeholder",
        fa: "متن شامل جایگزین ناشناخته‌ای است؛ فقط جایگزین‌های مجاز همین متن را بنویسید.",
        ar: "يحتوي النص على عنصر نائب غير معروف؛ استخدم العناصر المسموح بها لهذا النص فقط.",
        en: "The text has an unknown placeholder; use only the placeholders this text allows.",
    },
    Message {
        code: "bot_text_label_too_long",
        fa: "برچسب دکمه از حد مجاز بلندتر است (۱۴ نویسه، یا ۲۸ برای عرض کامل، به‌علاوه یک ایموجی).",
        ar: "تسمية الزر أطول من المسموح (14 حرفًا، أو 28 للعرض الكامل، إضافة إلى رمز تعبيري واحد).",
        en: "The button label is too long (14 characters, 28 for full-width, plus one emoji).",
    },
    Message {
        code: "bot_text_label_empty",
        fa: "برچسب دکمه نمی‌تواند خالی باشد.",
        ar: "لا يمكن أن تكون تسمية الزر فارغة.",
        en: "The button label cannot be empty.",
    },
    Message {
        code: "bot_text_bad_html",
        fa: "متن HTML معتبر تلگرام نیست؛ برچسب‌ها باید مجاز، بسته و درست تو در تو باشند و نویسهٔ & باید به‌صورت &amp; نوشته شود.",
        ar: "النص ليس HTML صالحًا لتيليجرام؛ يجب أن تكون الوسوم مسموحة ومغلقة ومتداخلة بشكل صحيح، وأن يُكتب الرمز & بصيغة &amp;.",
        en: "The text is not valid Telegram HTML; tags must be allowed, closed and properly nested, and & must be written as &amp;.",
    },
];
