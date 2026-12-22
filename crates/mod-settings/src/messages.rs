//! Localized messages for this module's field-error codes (no module-specific top-level codes:
//! the shared `precondition_*`, `validation_failed` and `not_found` are translated by the kit).

use kit_http::i18n::Message;

/// Translations of this module's field error codes; the app registers them at startup with
/// `kit_http::i18n::register`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "setting_invalid",
        fa: "مقدار واردشده معتبر نیست.",
        ar: "القيمة المدخلة غير صالحة.",
        en: "The value is not valid.",
    },
    Message {
        code: "setting_too_long",
        fa: "متن واردشده بلندتر از حد مجاز است.",
        ar: "النص المدخل أطول من الحد المسموح.",
        en: "The text is longer than allowed.",
    },
    Message {
        code: "setting_too_many",
        fa: "تعداد موارد بیشتر از حد مجاز است.",
        ar: "عدد العناصر يتجاوز الحد المسموح.",
        en: "There are more items than allowed.",
    },
    Message {
        code: "setting_required",
        fa: "این مقدار الزامی است.",
        ar: "هذه القيمة مطلوبة.",
        en: "This value is required.",
    },
    Message {
        code: "setting_currency_unavailable",
        fa: "این ارز در دسترس نیست؛ فقط ریال و ارزهایی که نرخ فعال دارند قابل انتخاب‌اند.",
        ar: "هذه العملة غير متاحة؛ يمكن اختيار الريال والعملات ذات السعر النشط فقط.",
        en: "This currency is not available; only IRR and currencies with an active rate can be chosen.",
    },
    Message {
        code: "saved_filter_list_invalid",
        fa: "فهرست انتخاب‌شده معتبر نیست.",
        ar: "القائمة المختارة غير صالحة.",
        en: "The chosen list is not valid.",
    },
    Message {
        code: "saved_filter_query_invalid",
        fa: "پرس‌وجوی فیلتر معتبر نیست؛ فقط مقدارهای متنی یا فهرست متن با کلید حروف کوچک و زیرخط پذیرفته می‌شود.",
        ar: "استعلام عامل التصفية غير صالح؛ لا تُقبل إلا قيم نصية أو قوائم نصوص بمفاتيح من أحرف صغيرة وشرطة سفلية.",
        en: "The filter query is not valid; only strings or lists of strings under lowercase and underscore keys are accepted.",
    },
    Message {
        code: "saved_filter_query_too_large",
        fa: "پرس‌وجوی فیلتر بزرگ‌تر از ۴ کیلوبایت است.",
        ar: "استعلام عامل التصفية أكبر من 4 كيلوبايت.",
        en: "The filter query is larger than 4 KB.",
    },
    Message {
        code: "saved_filter_limit",
        fa: "برای هر فهرست حداکثر ۵۰ فیلتر ذخیره‌شده می‌توانید داشته باشید.",
        ar: "يمكنك حفظ 50 عامل تصفية على الأكثر لكل قائمة.",
        en: "You can keep at most 50 saved filters per list.",
    },
    Message {
        code: "saved_filter_name_taken",
        fa: "در این فهرست فیلتر دیگری با این نام دارید.",
        ar: "لديك عامل تصفية آخر بهذا الاسم في هذه القائمة.",
        en: "You already have a saved filter with this name in this list.",
    },
];
