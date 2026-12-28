//! Localized messages for this module's error codes.

use kit_http::i18n::Message;

/// Persian, Arabic and English texts of the codes that clients can get, for the app to register with `kit_http::i18n`.
/// That already knows `internal` and `field_invalid`. The codes of [`Contacts::protect`](crate::Contacts::protect) and
/// [`MergeRule::Join`](crate::core::MergeRule::Join) are the application's, and so are their texts.
pub static MESSAGES: &[Message] = &[
    Message {
        code: "contact_not_found",
        fa: "این مخاطب پیدا نشد.",
        ar: "لم يُعثر على جهة الاتصال.",
        en: "The contact was not found.",
    },
    Message {
        code: "tag_not_found",
        fa: "این برچسب پیدا نشد.",
        ar: "لم يُعثر على هذا الوسم.",
        en: "The tag was not found.",
    },
    Message {
        code: "note_not_found",
        fa: "این یادداشت پیدا نشد.",
        ar: "لم يُعثر على هذه الملاحظة.",
        en: "The note was not found.",
    },
    Message {
        code: "event_not_found",
        fa: "این رویداد پیدا نشد.",
        ar: "لم يُعثر على هذا الحدث.",
        en: "The event was not found.",
    },
    Message {
        code: "suggestion_not_found",
        fa: "این پیشنهاد پیدا نشد.",
        ar: "لم يُعثر على هذا الاقتراح.",
        en: "The suggestion was not found.",
    },
    Message {
        code: "identity_not_found",
        fa: "این حسابِ مخاطب پیدا نشد.",
        ar: "لم يُعثر على هذا الحساب لدى جهة الاتصال.",
        en: "The contact has no such account.",
    },
    Message {
        code: "name_taken",
        fa: "برچسبی با این نام هست.",
        ar: "يوجد وسم بهذا الاسم.",
        en: "There is a tag with this name.",
    },
    Message {
        code: "same_contact",
        fa: "یک مخاطب را نمی‌شود با خودش ادغام کرد.",
        ar: "لا يمكن دمج جهة الاتصال مع نفسها.",
        en: "A contact cannot be merged with itself.",
    },
    Message {
        code: "merge_choice_invalid",
        fa: "این انتخاب برای ادغام ممکن نیست.",
        ar: "هذا الاختيار غير ممكن عند الدمج.",
        en: "This choice is not possible in a merge.",
    },
    Message {
        code: "contact_changed",
        fa: "مخاطب هم‌زمان تغییر کرد. دوباره تلاش کنید.",
        ar: "تغيّرت جهة الاتصال في الوقت نفسه. حاول مرة أخرى.",
        en: "The contact was changed at the same time. Try again.",
    },
    Message {
        code: "suggestion_mismatch",
        fa: "این پیشنهاد دربارهٔ مخاطب‌های دیگری است.",
        ar: "هذا الاقتراح يخص جهات اتصال أخرى.",
        en: "The suggestion is about other contacts.",
    },
    Message {
        code: "not_undoable",
        fa: "فقط ادغام را می‌شود برگرداند.",
        ar: "يمكن التراجع عن الدمج فقط.",
        en: "Only a merge can be undone.",
    },
    Message {
        code: "already_undone",
        fa: "این ادغام قبلاً برگردانده شده است.",
        ar: "تم التراجع عن هذا الدمج من قبل.",
        en: "The merge was undone already.",
    },
    Message {
        code: "snapshot_expired",
        fa: "مهلت برگرداندن این ادغام گذشته است.",
        ar: "انتهت مهلة التراجع عن هذا الدمج.",
        en: "It is too late to undo the merge.",
    },
    Message {
        code: "survivor_gone",
        fa: "مخاطبی که مانده بود دیگر نیست.",
        ar: "لم تعد جهة الاتصال الباقية موجودة.",
        en: "The contact that stayed is gone.",
    },
    Message {
        code: "last_identity",
        fa: "این تنها حساب مخاطب است و جدا نمی‌شود.",
        ar: "هذا هو الحساب الوحيد لجهة الاتصال ولا يمكن فصله.",
        en: "This is the only account of the contact.",
    },
    Message {
        code: "conversation_not_eligible",
        fa: "یکی از گفتگوها همراه این حساب جابه‌جا نمی‌شود.",
        ar: "لا يمكن نقل إحدى المحادثات مع هذا الحساب.",
        en: "One of the conversations cannot go along with this account.",
    },
    Message {
        code: "phone_conflict",
        fa: "مخاطب دیگر شمارهٔ دیگری دارد.",
        ar: "لدى جهة الاتصال الأخرى رقم آخر.",
        en: "The other contact has another phone number.",
    },
];
