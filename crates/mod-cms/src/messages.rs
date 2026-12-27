//! Localized messages for this module's error codes and field-error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the module's codes, for the app to register with
/// `kit_http::i18n`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "version_conflict",
        fa: "این مورد در همین فاصله تغییر کرده است؛ صفحه را دوباره بارگذاری کنید.",
        ar: "تم تغيير هذا العنصر في هذه الأثناء؛ أعد تحميل الصفحة.",
        en: "This item changed meanwhile; reload it.",
    },
    Message {
        code: "slug_taken",
        fa: "این نامک (اسلاگ) قبلاً برای همین نوع محتوا و زبان استفاده شده است.",
        ar: "هذا المعرّف (slug) مستخدم بالفعل لنفس النوع واللغة.",
        en: "This slug is already used for this kind and locale.",
    },
    Message {
        code: "translation_exists",
        fa: "برای این زبان قبلاً ترجمه‌ای در همین گروه ثبت شده است.",
        ar: "توجد ترجمة بهذه اللغة في هذه المجموعة بالفعل.",
        en: "This translation group already has an entry in that locale.",
    },
    Message {
        code: "invalid_status_change",
        fa: "این تغییر وضعیت مجاز نیست.",
        ar: "تغيير الحالة هذا غير مسموح.",
        en: "This status change is not allowed.",
    },
    Message {
        code: "author_in_use",
        fa: "این نویسنده هنوز به محتوا متصل است و حذف نمی‌شود.",
        ar: "هذا المؤلف مرتبط بمحتوى ولا يمكن حذفه.",
        en: "This author still has content and cannot be deleted.",
    },
    Message {
        code: "redirect_exists",
        fa: "برای این مسیر قبلاً تغییر مسیر ثبت شده است.",
        ar: "يوجد تحويل لهذا المسار بالفعل.",
        en: "A redirect from this path already exists.",
    },
    Message {
        code: "redirect_loop",
        fa: "این تغییر مسیر باعث حلقه می‌شود.",
        ar: "هذا التحويل يسبب حلقة.",
        en: "This redirect would create a loop.",
    },
    // Field-level codes of the proposal handlers.
    Message {
        code: "cms_stale_version",
        fa: "مقاله پس از ثبت این پیشنهاد تغییر کرده است؛ پیشنهاد تازه‌ای بدهید.",
        ar: "تغيّر المقال بعد تسجيل هذا الاقتراح؛ قدّم اقتراحاً جديداً.",
        en: "The article changed after this proposal was made; propose again.",
    },
    Message {
        code: "cms_unknown_reference",
        fa: "مقالهٔ هدف پیدا نشد.",
        ar: "لم يُعثر على المقال المستهدف.",
        en: "The target article was not found.",
    },
    Message {
        code: "cms_not_article",
        fa: "هدف این پیشنهاد باید یک مقاله باشد.",
        ar: "يجب أن يكون هدف هذا الاقتراح مقالاً.",
        en: "The target of this proposal must be an article.",
    },
    Message {
        code: "cms_entry_id_taken",
        fa: "شناسهٔ پیش‌نویس تازه از قبل وجود دارد.",
        ar: "معرّف المسودة الجديدة موجود بالفعل.",
        en: "The id of the new draft already exists.",
    },
    // Field-level codes used inside `fields`.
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
];
