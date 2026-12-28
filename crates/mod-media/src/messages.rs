//! Localized messages for this module's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the module's error and field codes, for the app to register
/// with `kit_http::i18n`.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "media_unavailable",
        fa: "ذخیره‌سازی فایل در حال حاضر در دسترس نیست.",
        ar: "تخزين الملفات غير متاح حاليًا.",
        en: "File storage is not available right now.",
    },
    Message {
        code: "media_not_uploaded",
        fa: "فایل هنوز بارگذاری نشده است؛ ابتدا فایل را با نشانیِ بارگذاری ارسال کنید.",
        ar: "لم يتم رفع الملف بعد؛ أرسل الملف أولًا إلى عنوان الرفع.",
        en: "The file has not been uploaded yet; send it to the upload URL first.",
    },
    Message {
        code: "media_size_mismatch",
        fa: "اندازهٔ فایل بارگذاری‌شده با اندازهٔ اعلام‌شده یکی نیست و فایل حذف شد.",
        ar: "حجم الملف المرفوع لا يطابق الحجم المعلن وتم حذف الملف.",
        en: "The uploaded file's size differs from the declared size; the file was removed.",
    },
    Message {
        code: "media_type_mismatch",
        fa: "نوع فایل بارگذاری‌شده با نوع اعلام‌شده یکی نیست و فایل حذف شد.",
        ar: "نوع الملف المرفوع لا يطابق النوع المعلن وتم حذف الملف.",
        en: "The uploaded file's type differs from the declared type; the file was removed.",
    },
    Message {
        code: "media_storage_error",
        fa: "ذخیره‌ساز فایل پاسخ درستی نداد؛ کمی بعد دوباره تلاش کنید.",
        ar: "لم يستجب مخزن الملفات كما هو متوقع؛ حاول مرة أخرى بعد قليل.",
        en: "The file storage did not answer as expected; try again shortly.",
    },
    Message {
        code: "media_empty",
        fa: "این فایل خالی است.",
        ar: "هذا الملف فارغ.",
        en: "The file is empty.",
    },
    Message {
        code: "upload_quota_exceeded",
        fa: "فضای ذخیره‌سازی کافی نیست؛ ابتدا فایل‌های دیگری را حذف کنید.",
        ar: "مساحة التخزين غير كافية؛ احذف ملفات أخرى أولًا.",
        en: "There is not enough storage space left; delete other files first.",
    },
    Message {
        code: "upload_interrupted",
        fa: "بارگذاری فایل نیمه‌کاره ماند؛ دوباره تلاش کنید.",
        ar: "انقطع رفع الملف؛ حاول مرة أخرى.",
        en: "The upload was interrupted; try again.",
    },
    Message {
        code: "file_removed",
        fa: "این فایل حذف شده است.",
        ar: "تم حذف هذا الملف.",
        en: "This file was deleted.",
    },
    // Field-level codes used inside `fields`.
    Message {
        code: "media_type_not_allowed",
        fa: "این نوع فایل برای این کاربرد مجاز نیست.",
        ar: "نوع الملف هذا غير مسموح لهذا الاستخدام.",
        en: "This file type is not allowed for this purpose.",
    },
    Message {
        code: "media_variants_unavailable",
        fa: "برای این فایل نسخهٔ AVIF و WebP ساخته نمی‌شود.",
        ar: "لا تُنشأ نسخ AVIF وWebP لهذا الملف.",
        en: "AVIF and WebP renditions are not made for this file.",
    },
    Message {
        code: "media_too_large",
        fa: "حجم فایل از حد مجاز این کاربرد بیشتر است.",
        ar: "حجم الملف أكبر من الحد المسموح لهذا الاستخدام.",
        en: "The file is larger than this purpose allows.",
    },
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
