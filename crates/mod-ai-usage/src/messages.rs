//! Localized messages for this module's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the codes that clients can get, for the app to register with `kit_http::i18n`.
/// That already knows `internal` and `field_invalid`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "ai_limit_reached",
        fa: "سقف مصرف هوش مصنوعی پر شده است.",
        ar: "تم بلوغ حد استخدام الذكاء الاصطناعي.",
        en: "The limit for AI usage is reached.",
    },
    Message {
        code: "ai_usage_unavailable",
        fa: "هوش مصنوعی الان در دسترس نیست. کمی بعد دوباره تلاش کنید.",
        ar: "الذكاء الاصطناعي غير متاح الآن. حاول بعد قليل.",
        en: "AI is not available right now. Try again in a moment.",
    },
    Message {
        code: "ai_key_not_set",
        fa: "برای این سرویس کلیدی ثبت نشده است.",
        ar: "لم يُسجَّل مفتاح لهذه الخدمة.",
        en: "No key is set for this provider.",
    },
    Message {
        code: "ai_key_invalid",
        fa: "سرویس این کلید را نمی‌شناسد.",
        ar: "الخدمة لا تعرف هذا المفتاح.",
        en: "The provider does not know this key.",
    },
    Message {
        code: "ai_key_limited",
        fa: "این کلید اجازهٔ این کار را ندارد.",
        ar: "هذا المفتاح غير مصرح له بذلك.",
        en: "This key may not do that.",
    },
    Message {
        code: "ai_provider_unreachable",
        fa: "سرویس هوش مصنوعی پاسخ نداد. کمی بعد دوباره تلاش کنید.",
        ar: "لم تُجب خدمة الذكاء الاصطناعي. حاول بعد قليل.",
        en: "The AI provider did not answer. Try again in a moment.",
    },
    Message {
        code: "ai_limit_duplicate",
        fa: "دو سقف برای یک کار، یک مدل و یک دوره ثبت شده است.",
        ar: "يوجد حدّان للمهمة والنموذج والفترة نفسها.",
        en: "Two limits are for the same task, model and period.",
    },
    Message {
        code: "ai_limits_limit",
        fa: "بیشتر از این نمی‌شود سقف گذاشت.",
        ar: "لا يمكن وضع المزيد من الحدود.",
        en: "There cannot be more limits.",
    },
    Message {
        code: "ai_rule_not_found",
        fa: "این قاعده پیدا نشد.",
        ar: "لم يُعثر على هذه القاعدة.",
        en: "The rule was not found.",
    },
    Message {
        code: "ai_rule_name_taken",
        fa: "قاعدهٔ دیگری همین نام را دارد.",
        ar: "توجد قاعدة أخرى بهذا الاسم.",
        en: "Another rule has this name.",
    },
    Message {
        code: "ai_rules_limit",
        fa: "بیشتر از این نمی‌شود قاعده ساخت.",
        ar: "لا يمكن إنشاء المزيد من القواعد.",
        en: "There cannot be more rules.",
    },
    Message {
        code: "ai_rule_order_mismatch",
        fa: "قاعده‌ها در این میان تغییر کرده‌اند. صفحه را تازه کنید.",
        ar: "تغيّرت القواعد في هذه الأثناء. حدّث الصفحة.",
        en: "The rules have changed in the meantime. Reload the page.",
    },
    Message {
        code: "ai_model_unknown",
        fa: "چنین مدلی وجود ندارد.",
        ar: "لا يوجد نموذج كهذا.",
        en: "There is no such model.",
    },
    Message {
        code: "ai_model_unsuited",
        fa: "این مدل از پس این کار برنمی‌آید.",
        ar: "هذا النموذج لا يستطيع القيام بهذه المهمة.",
        en: "This model cannot do this task.",
    },
];
