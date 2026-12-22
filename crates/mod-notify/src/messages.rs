//! Localized messages for the template field-error codes (the shared `precondition_*`,
//! `validation_failed` and `not_found` are translated by the kit).

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the error and field codes this module returns, for the
/// app's error translation.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "notification_locked",
        fa: "این دسته از اعلان‌ها ضروری است و خاموش نمی‌شود.",
        ar: "هذه الفئة من الإشعارات ضرورية ولا يمكن إيقافها.",
        en: "This category of notifications is required and cannot be switched off.",
    },
    Message {
        code: "notification_channel_not_linked",
        fa: "ابتدا تلگرام را به حساب خود متصل کنید.",
        ar: "اربط تيليجرام بحسابك أولاً.",
        en: "Link Telegram to your account first.",
    },
    Message {
        code: "template_unknown_variable",
        fa: "این متغیر برای این پیام مجاز نیست.",
        ar: "هذا المتغير غير مسموح به في هذه الرسالة.",
        en: "This variable is not allowed in this message.",
    },
    Message {
        code: "template_missing_variable",
        fa: "متغیر الزامی در متن نیست.",
        ar: "المتغير المطلوب غير موجود في النص.",
        en: "A required variable is missing from the text.",
    },
    Message {
        code: "template_syntax",
        fa: "علامت‌های {{ و }} در متن درست بسته نشده‌اند.",
        ar: "علامتا {{ و }} غير مغلقتين بشكل صحيح.",
        en: "The {{ and }} markers are not balanced.",
    },
    Message {
        code: "template_too_long",
        fa: "متن بلندتر از حد مجاز است.",
        ar: "النص أطول من الحد المسموح.",
        en: "The text is longer than allowed.",
    },
    Message {
        code: "template_required",
        fa: "این مقدار الزامی است.",
        ar: "هذه القيمة مطلوبة.",
        en: "This value is required.",
    },
    Message {
        code: "template_invalid",
        fa: "متن شامل نویسهٔ غیرمجاز است (موضوع باید تک‌خطی باشد).",
        ar: "النص يحتوي على محرف غير مسموح (يجب أن يكون الموضوع سطرًا واحدًا).",
        en: "The text has a character that is not allowed (the subject must be one line).",
    },
    Message {
        code: "template_subject_not_allowed",
        fa: "این کانال موضوع ندارد.",
        ar: "هذه القناة ليس لها موضوع.",
        en: "This channel has no subject.",
    },
    // Marketing campaigns.
    Message {
        code: "campaign_not_draft",
        fa: "این کمپین دیگر پیش‌نویس نیست و ویرایش یا ارسال دوباره ندارد.",
        ar: "هذه الحملة لم تعد مسودة ولا يمكن تعديلها أو إرسالها مرة أخرى.",
        en: "This campaign is no longer a draft, so it cannot be edited or sent again.",
    },
    Message {
        code: "campaign_not_cancelable",
        fa: "ارسال این کمپین پایان یافته و لغو نمی‌شود.",
        ar: "انتهى إرسال هذه الحملة ولا يمكن إلغاؤها.",
        en: "This campaign has finished sending and cannot be cancelled.",
    },
    Message {
        code: "mail_not_configured",
        fa: "سرویس ایمیل برای کمپین‌ها تنظیم نشده است.",
        ar: "خدمة البريد الإلكتروني غير مهيأة للحملات.",
        en: "No e-mail service is configured for campaigns.",
    },
    Message {
        code: "no_test_address",
        fa: "حساب شما ایمیل تأییدشده ندارد؛ ایمیل آزمایشی به آن ارسال نمی‌شود.",
        ar: "حسابك لا يملك بريدًا إلكترونيًا موثقًا لإرسال الرسالة التجريبية إليه.",
        en: "Your account has no verified e-mail address to send the test to.",
    },
    Message {
        code: "mail_unavailable",
        fa: "سرویس ایمیل در دسترس نیست یا پیام را نپذیرفت؛ دوباره تلاش کنید.",
        ar: "خدمة البريد الإلكتروني غير متاحة أو رفضت الرسالة؛ حاول مرة أخرى.",
        en: "The e-mail service is unavailable or refused the message; try again.",
    },
    Message {
        code: "audience_unavailable",
        fa: "شمارش مخاطبان اکنون ممکن نیست؛ یکی از سرویس‌های لازم در دسترس نیست.",
        ar: "تعذّر عدّ الجمهور الآن؛ إحدى الخدمات المطلوبة غير متاحة.",
        en: "The audience cannot be counted now: a required service is not available.",
    },
    Message {
        code: "audience_too_large",
        fa: "تعداد مخاطبان از سقف مجاز یک کمپین بیشتر است.",
        ar: "عدد الجمهور يتجاوز الحد المسموح لحملة واحدة.",
        en: "The audience is larger than one campaign may reach.",
    },
    Message {
        code: "schedule_in_past",
        fa: "زمان ارسال نباید گذشته باشد.",
        ar: "لا يجوز أن يكون وقت الإرسال في الماضي.",
        en: "The send time must not be in the past.",
    },
    Message {
        code: "schedule_too_far",
        fa: "زمان ارسال بیش از ۹۰ روز بعد است.",
        ar: "وقت الإرسال بعد أكثر من 90 يومًا.",
        en: "The send time is more than 90 days ahead.",
    },
    Message {
        code: "invalid_unsubscribe_link",
        fa: "این پیوند لغو دریافت معتبر نیست.",
        ar: "رابط إلغاء الاشتراك هذا غير صالح.",
        en: "This unsubscribe link is not valid.",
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
