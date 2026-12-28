//! Localized messages for this crate's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts, for the app to register with `kit_http::i18n`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "insufficient_scope",
        fa: "این کلید اجازهٔ این کار را ندارد.",
        ar: "لا يملك هذا المفتاح صلاحية القيام بذلك.",
        en: "This API key does not allow this.",
    },
    Message {
        code: "confirm_token_missing",
        fa: "confirmToken پیش‌نمایش را همراه با confirm: true بفرستید.",
        ar: "أرسل confirmToken الخاص بالمعاينة مع confirm: true.",
        en: "Send the confirmToken from the preview with confirm: true.",
    },
    Message {
        code: "confirm_mismatch",
        fa: "این confirmToken برای درخواست دیگری است. برای پیش‌نمایش تازه، بدون confirm دوباره درخواست کنید.",
        ar: "رمز confirmToken هذا صدر لطلب آخر. أعد الطلب بدون confirm للحصول على معاينة جديدة.",
        en: "This confirmToken was given for another call. Call again without confirm to get a new preview.",
    },
    Message {
        code: "confirm_expired",
        fa: "مهلت این confirmToken تمام شده است. اگر درخواست پیشین با آن بی‌پاسخ مانده، اول ببینید تغییر انجام شده است یا نه؛ سپس برای پیش‌نمایش تازه، بدون confirm دوباره درخواست کنید.",
        ar: "انتهت صلاحية confirmToken هذا. إذا بقي طلب سابق به بلا رد فتحقق أولًا مما إذا كان التغيير قد تم، ثم أعد الطلب بدون confirm للحصول على معاينة جديدة.",
        en: "This confirmToken has expired. If an earlier call with it got no answer, read first whether its change was made. Then call again without confirm to get a new preview.",
    },
    Message {
        code: "confirm_used",
        fa: "این confirmToken قبلاً استفاده شده و شاید تغییر آن انجام شده یا در حال انجام باشد. اول نتیجه را بخوانید؛ فقط اگر چیزی تغییر نکرده است، برای پیش‌نمایش تازه بدون confirm دوباره درخواست کنید.",
        ar: "سبق استخدام confirmToken هذا، وربما تم تغييره أو ما زال قيد التنفيذ. اقرأ النتيجة أولًا، ولا تُعد الطلب بدون confirm للحصول على معاينة جديدة إلا إذا لم يتغير شيء.",
        en: "This confirmToken was already used, and its change may have been made or is under way. Read the result first. Call again without confirm to get a new preview only if nothing changed.",
    },
    Message {
        code: "tool_timeout",
        fa: "ابزار بیش از حد طول کشید. مورد کمتری بخواهید و دوباره تلاش کنید.",
        ar: "استغرقت الأداة وقتًا طويلًا. اطلب عددًا أقل وحاول مرة أخرى.",
        en: "The tool took too long. Ask for less and try again.",
    },
    Message {
        code: "tool_result_unknown",
        fa: "شاید تغییر انجام شده باشد. پیش از تلاش دوباره، نتیجه را بخوانید.",
        ar: "ربما تم إجراء التغيير. اقرأ النتيجة قبل المحاولة مرة أخرى.",
        en: "The change may have been made. Read it back before trying again.",
    },
    Message {
        code: "forbidden_host",
        fa: "این سرور برای این نام میزبان پاسخ نمی‌دهد.",
        ar: "لا يستجيب هذا الخادم لاسم المضيف هذا.",
        en: "This server does not answer for that host name.",
    },
    Message {
        code: "unsupported_protocol_version",
        fa: "این نسخهٔ پروتکل MCP پشتیبانی نمی‌شود.",
        ar: "إصدار بروتوكول MCP هذا غير مدعوم.",
        en: "This MCP protocol version is not supported.",
    },
];
