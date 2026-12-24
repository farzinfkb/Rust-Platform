//! A shop's messages as a test app catalog: event keys, their variables and default texts, the
//! preference categories and which category an event belongs to.

#![allow(
    dead_code,
    reason = "shared by several test binaries, not all use everything"
)]

use mod_notify::{
    CAT_MARKETING, CAT_SECURITY, CategoryDef, Channel, Entry, NotifyCatalog, Text, Var, text, var,
};

pub(crate) const INVENTORY_LOW_STOCK: &str = "inventory.low_stock";
pub(crate) const TICKETS_CREATED: &str = "tickets.created";
pub(crate) const TICKETS_REPLIED: &str = "tickets.replied";
pub(crate) const KYC_VERIFIED: &str = "kyc.verified";
pub(crate) const KYC_REJECTED: &str = "kyc.rejected";
pub(crate) const FX_PAID: &str = "fx.request.paid";
pub(crate) const FX_DONE: &str = "fx.request.done";
pub(crate) const FX_FAILED: &str = "fx.request.failed";
pub(crate) const ORDER_EXPIRY_REMINDER: &str = "orders.expiry_reminder";
pub(crate) const REFERRAL_REWARDED: &str = "referral.rewarded";
/// Ordinary order mails. `ORDER_PAID` and `ORDER_REFUNDED` are outbox kinds;
/// `orders.in_progress` and `orders.completed` are the two targets of `orders.order_status_changed`
/// that are mailed.
pub(crate) const ORDER_PAID: &str = "orders.invoice_paid";
pub(crate) const ORDER_IN_PROGRESS: &str = "orders.in_progress";
pub(crate) const ORDER_COMPLETED: &str = "orders.completed";
pub(crate) const ORDER_REFUNDED: &str = "orders.order_refunded";
/// Support replaced a customer's phone or e-mail.
pub(crate) const CONTACT_CHANGED_BY_STAFF: &str = "auth.contact_changed_by_staff";

const LOW_STOCK_VARS: &[Var] = &[
    var(
        "variant_id",
        text(
            "شناسهٔ تنوع محصول",
            "Id of the product variant",
            "معرّف متغيّر المنتج",
        ),
        "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60",
    ),
    var(
        "available",
        text(
            "تعداد موجود",
            "Units still available",
            "عدد الوحدات المتوفرة",
        ),
        "2",
    ),
    var(
        "threshold_note",
        text(
            "آستانهٔ تنظیم‌شده به‌صورت متن (در صورت نبودن خالی است)",
            "The configured threshold as text (empty when none is set)",
            "الحد المحدد كنص (فارغ إذا لم يُحدد)",
        ),
        " (آستانه 5)",
    ),
    var(
        "link",
        text(
            "پیوند صفحهٔ موجودی در پنل",
            "Panel link to the inventory page",
            "رابط صفحة المخزون في اللوحة",
        ),
        "https://panel.example/panel/admin/inventory",
    ),
];

const TICKET_CREATED_VARS: &[Var] = &[
    var(
        "number",
        text("شمارهٔ تیکت", "Ticket number", "رقم التذكرة"),
        "T-1001",
    ),
    var(
        "category",
        text(
            "دستهٔ تیکت (نام فارسی)",
            "Ticket category (Persian name)",
            "فئة التذكرة (الاسم بالفارسية)",
        ),
        "پرداخت",
    ),
    var(
        "link",
        text(
            "پیوند تیکت در پنل (ممکن است خالی باشد)",
            "Panel link to the ticket (may be empty)",
            "رابط التذكرة في اللوحة (قد يكون فارغاً)",
        ),
        "https://panel.example/panel/admin/tickets/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60",
    ),
];

const TICKET_REPLIED_VARS: &[Var] = &[
    var(
        "number",
        text("شمارهٔ تیکت", "Ticket number", "رقم التذكرة"),
        "T-1001",
    ),
    var(
        "link",
        text(
            "پیوند تیکت در پنل (ممکن است خالی باشد)",
            "Panel link to the ticket (may be empty)",
            "رابط التذكرة في اللوحة (قد يكون فارغاً)",
        ),
        "https://panel.example/panel/admin/tickets/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60",
    ),
];

const SITE_NAME_VAR: Var = var(
    "site_name",
    text("نام سایت", "Site name", "اسم الموقع"),
    "Acme",
);

const KYC_VERIFIED_VARS: &[Var] = &[SITE_NAME_VAR];

/// `contact` is a fixed phrase naming what changed ("phone number" or "e-mail address" in the
/// mail's language); the old and the new value never reach the template.
const CONTACT_CHANGED_VARS: &[Var] = &[
    SITE_NAME_VAR,
    var(
        "contact",
        text(
            "نام چیزی که تغییر کرده (شمارهٔ موبایل یا نشانی ایمیل)، یک عبارت ثابت؛ مقدار قدیم و جدید هرگز در متن نمی‌آید",
            "What changed, a fixed phrase (phone number or e-mail address); the old and new values never appear",
            "ما الذي تغيّر، عبارة ثابتة (رقم الجوال أو عنوان البريد الإلكتروني)؛ لا تظهر القيمة القديمة ولا الجديدة",
        ),
        "e-mail address",
    ),
];

/// `reason` is the staff text of the rejection (or a fixed sentence when there is none); never
/// the national id, birth date or card digits.
const KYC_REJECTED_VARS: &[Var] = &[
    SITE_NAME_VAR,
    var(
        "reason",
        text(
            "دلیل رد درخواست، همان متنی که کارمند برای مشتری نوشته است (در نبود آن جمله‌ای ثابت)",
            "Why the request was rejected: the text staff wrote for the customer (a fixed sentence when there is none)",
            "سبب رفض الطلب: النص الذي كتبه الموظف للعميل (جملة ثابتة عند عدم وجوده)",
        ),
        "Card holder name does not match",
    ),
];

const FX_NUMBER_VAR: Var = var(
    "number",
    text(
        "شمارهٔ درخواست ارزی",
        "Foreign-currency request number",
        "رقم طلب العملة الأجنبية",
    ),
    "FX-100001",
);

const FX_VARS: &[Var] = &[SITE_NAME_VAR, FX_NUMBER_VAR];

/// `reason` is the staff text written for the customer when the request failed (a fixed sentence
/// when there is none).
const FX_FAILED_VARS: &[Var] = &[
    SITE_NAME_VAR,
    FX_NUMBER_VAR,
    var(
        "reason",
        text(
            "دلیل ناموفق‌بودن، همان متنی که کارمند برای مشتری نوشته است (در نبود آن جمله‌ای ثابت)",
            "Why the request failed: the text staff wrote for the customer (a fixed sentence when there is none)",
            "سبب تعذّر التنفيذ: النص الذي كتبه الموظف للعميل (جملة ثابتة عند عدم وجوده)",
        ),
        "The target account rejected the payment",
    ),
];

/// Order expiry reminder. `product` is the product name in the template's
/// language; `days` is a phrase ("3 days"), `date` the Tehran-local expiry date (Jalali for
/// Persian, ISO for the others).
const ORDER_EXPIRY_VARS: &[Var] = &[
    SITE_NAME_VAR,
    var(
        "number",
        text("شمارهٔ سفارش", "Order number", "رقم الطلب"),
        "48213907",
    ),
    var(
        "product",
        text(
            "نام محصول به زبان همین قالب",
            "Product name in this template's language",
            "اسم المنتج بلغة هذا القالب",
        ),
        "Spotify Premium",
    ),
    var(
        "days",
        text(
            "مدت باقی‌مانده به‌صورت عبارت (مثلاً «۳ روز»)",
            "Time left as a phrase (for example \"3 days\")",
            "المدة المتبقية كعبارة (مثلاً «3 أيام»)",
        ),
        "3 days",
    ),
    var(
        "date",
        text(
            "تاریخ انقضا به وقت تهران (شمسی برای فارسی، میلادی برای بقیه)",
            "Expiry date in Tehran time (Jalali for Persian, ISO for the others)",
            "تاريخ الانتهاء بتوقيت طهران (هجري شمسي للفارسية، ميلادي للبقية)",
        ),
        "2026-12-17",
    ),
];

/// Ordinary order mails: the site name and the order number (the invoice number for `paid`). No
/// amount, product or name: the panel shows them.
const ORDER_MAIL_VARS: &[Var] = &[
    SITE_NAME_VAR,
    var(
        "number",
        text(
            "شمارهٔ سفارش (برای پرداخت، شمارهٔ فاکتور)",
            "Order number (the invoice number for a payment)",
            "رقم الطلب (رقم الفاتورة للدفع)",
        ),
        "48213907",
    ),
];

pub(crate) static ENTRIES: &[Entry] = &[
    Entry {
        event: INVENTORY_LOW_STOCK,
        channel: Channel::Telegram,
        locale: "fa",
        description: text(
            "هشدار کارکنان: موجودی یک تنوع از آستانه کمتر شده است",
            "Staff alert: a variant is below its stock threshold",
            "تنبيه للموظفين: مخزون متغيّر أقل من الحد",
        ),
        subject: None,
        body: "⚠️ موجودی کم\nتنوع {{variant_id}}: {{available}} عدد باقی مانده{{threshold_note}}\n{{link}}",
        vars: LOW_STOCK_VARS,
    },
    Entry {
        event: TICKETS_CREATED,
        channel: Channel::Telegram,
        locale: "fa",
        description: text(
            "هشدار کارکنان: مشتری تیکت جدیدی باز کرد",
            "Staff alert: a customer opened a ticket",
            "تنبيه للموظفين: فتح عميل تذكرة جديدة",
        ),
        subject: None,
        body: "🎫 تیکت جدید {{number}}\nدسته: {{category}}\n{{link}}",
        vars: TICKET_CREATED_VARS,
    },
    Entry {
        event: TICKETS_REPLIED,
        channel: Channel::Telegram,
        locale: "fa",
        description: text(
            "هشدار کارکنان: مشتری به تیکتی پاسخ داد",
            "Staff alert: a customer replied to a ticket",
            "تنبيه للموظفين: ردّ عميل على تذكرة",
        ),
        subject: None,
        body: "💬 پاسخ مشتری به تیکت {{number}}\n{{link}}",
        vars: TICKET_REPLIED_VARS,
    },
    Entry {
        event: KYC_VERIFIED,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: هویت او تأیید شد",
            "E-mail to the customer: their identity was verified",
            "رسالة إلى العميل: تم التحقق من هويته",
        ),
        subject: Some("هویت شما در {{site_name}} تأیید شد"),
        body: "احراز هویت شما در {{site_name}} با موفقیت انجام شد.\nاکنون می‌توانید کیف پول را شارژ کنید و پرداخت‌های بالاتر را انجام دهید.",
        vars: KYC_VERIFIED_VARS,
    },
    Entry {
        event: KYC_VERIFIED,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: هویت او تأیید شد",
            "E-mail to the customer: their identity was verified",
            "رسالة إلى العميل: تم التحقق من هويته",
        ),
        subject: Some("Your identity was verified on {{site_name}}"),
        body: "Your identity verification on {{site_name}} is complete.\nYou can now top up your wallet and make larger payments.",
        vars: KYC_VERIFIED_VARS,
    },
    Entry {
        event: KYC_VERIFIED,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: هویت او تأیید شد",
            "E-mail to the customer: their identity was verified",
            "رسالة إلى العميل: تم التحقق من هويته",
        ),
        subject: Some("تم التحقق من هويتك في {{site_name}}"),
        body: "اكتمل التحقق من هويتك في {{site_name}}.\nيمكنك الآن شحن المحفظة وإجراء مدفوعات أكبر.",
        vars: KYC_VERIFIED_VARS,
    },
    Entry {
        event: KYC_REJECTED,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: درخواست احراز هویت او رد شد",
            "E-mail to the customer: their identity verification was rejected",
            "رسالة إلى العميل: تم رفض طلب التحقق من هويته",
        ),
        subject: Some("احراز هویت شما در {{site_name}} تأیید نشد"),
        body: "متأسفیم، احراز هویت شما در {{site_name}} تأیید نشد.\n\nدلیل: {{reason}}\n\nمی‌توانید اطلاعات را اصلاح کنید و دوباره ثبت کنید.",
        vars: KYC_REJECTED_VARS,
    },
    Entry {
        event: KYC_REJECTED,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: درخواست احراز هویت او رد شد",
            "E-mail to the customer: their identity verification was rejected",
            "رسالة إلى العميل: تم رفض طلب التحقق من هويته",
        ),
        subject: Some("Your identity verification on {{site_name}} was not approved"),
        body: "Sorry, your identity verification on {{site_name}} was not approved.\n\nReason: {{reason}}\n\nYou can correct the details and submit them again.",
        vars: KYC_REJECTED_VARS,
    },
    Entry {
        event: KYC_REJECTED,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: درخواست احراز هویت او رد شد",
            "E-mail to the customer: their identity verification was rejected",
            "رسالة إلى العميل: تم رفض طلب التحقق من هويته",
        ),
        subject: Some("لم تتم الموافقة على التحقق من هويتك في {{site_name}}"),
        body: "نأسف، لم تتم الموافقة على التحقق من هويتك في {{site_name}}.\n\nالسبب: {{reason}}\n\nيمكنك تصحيح البيانات وإرسالها مرة أخرى.",
        vars: KYC_REJECTED_VARS,
    },
    Entry {
        event: FX_PAID,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: پرداخت درخواست ارزی او دریافت شد",
            "E-mail to the customer: their foreign-currency request was paid",
            "رسالة إلى العميل: تم دفع طلب العملة الأجنبية",
        ),
        subject: Some("پرداخت درخواست {{number}} در {{site_name}} دریافت شد"),
        body: "پرداخت درخواست ارزی {{number}} شما در {{site_name}} دریافت شد.\nهمکاران ما به‌زودی آن را انجام می‌دهند و نتیجه را اطلاع می‌دهیم.",
        vars: FX_VARS,
    },
    Entry {
        event: FX_PAID,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: پرداخت درخواست ارزی او دریافت شد",
            "E-mail to the customer: their foreign-currency request was paid",
            "رسالة إلى العميل: تم دفع طلب العملة الأجنبية",
        ),
        subject: Some("Payment received for request {{number}} on {{site_name}}"),
        body: "We received the payment for your foreign-currency request {{number}} on {{site_name}}.\nOur team will process it shortly and let you know the result.",
        vars: FX_VARS,
    },
    Entry {
        event: FX_PAID,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: پرداخت درخواست ارزی او دریافت شد",
            "E-mail to the customer: their foreign-currency request was paid",
            "رسالة إلى العميل: تم دفع طلب العملة الأجنبية",
        ),
        subject: Some("تم استلام دفعة الطلب {{number}} في {{site_name}}"),
        body: "استلمنا دفعة طلب العملة الأجنبية {{number}} في {{site_name}}.\nسيعالجه فريقنا قريباً وسنبلغك بالنتيجة.",
        vars: FX_VARS,
    },
    Entry {
        event: FX_DONE,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: درخواست ارزی او انجام شد",
            "E-mail to the customer: their foreign-currency request was completed",
            "رسالة إلى العميل: تم تنفيذ طلب العملة الأجنبية",
        ),
        subject: Some("درخواست {{number}} در {{site_name}} انجام شد"),
        body: "درخواست ارزی {{number}} شما در {{site_name}} با موفقیت انجام شد.\nجزئیات را در پنل کاربری ببینید.",
        vars: FX_VARS,
    },
    Entry {
        event: FX_DONE,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: درخواست ارزی او انجام شد",
            "E-mail to the customer: their foreign-currency request was completed",
            "رسالة إلى العميل: تم تنفيذ طلب العملة الأجنبية",
        ),
        subject: Some("Request {{number}} on {{site_name}} is complete"),
        body: "Your foreign-currency request {{number}} on {{site_name}} was completed successfully.\nYou can see the details in your account panel.",
        vars: FX_VARS,
    },
    Entry {
        event: FX_DONE,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: درخواست ارزی او انجام شد",
            "E-mail to the customer: their foreign-currency request was completed",
            "رسالة إلى العميل: تم تنفيذ طلب العملة الأجنبية",
        ),
        subject: Some("تم تنفيذ الطلب {{number}} في {{site_name}}"),
        body: "تم تنفيذ طلب العملة الأجنبية {{number}} في {{site_name}} بنجاح.\nيمكنك الاطلاع على التفاصيل في لوحة حسابك.",
        vars: FX_VARS,
    },
    Entry {
        event: FX_FAILED,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: درخواست ارزی او انجام نشد",
            "E-mail to the customer: their foreign-currency request failed",
            "رسالة إلى العميل: تعذّر تنفيذ طلب العملة الأجنبية",
        ),
        subject: Some("درخواست {{number}} در {{site_name}} انجام نشد"),
        body: "متأسفیم، درخواست ارزی {{number}} شما در {{site_name}} انجام نشد.\n\nدلیل: {{reason}}\n\nبرای پیگیری می‌توانید از پنل کاربری تیکت ثبت کنید.",
        vars: FX_FAILED_VARS,
    },
    Entry {
        event: FX_FAILED,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: درخواست ارزی او انجام نشد",
            "E-mail to the customer: their foreign-currency request failed",
            "رسالة إلى العميل: تعذّر تنفيذ طلب العملة الأجنبية",
        ),
        subject: Some("Request {{number}} on {{site_name}} could not be completed"),
        body: "Sorry, your foreign-currency request {{number}} on {{site_name}} could not be completed.\n\nReason: {{reason}}\n\nYou can open a ticket from your account panel to follow up.",
        vars: FX_FAILED_VARS,
    },
    Entry {
        event: FX_FAILED,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: درخواست ارزی او انجام نشد",
            "E-mail to the customer: their foreign-currency request failed",
            "رسالة إلى العميل: تعذّر تنفيذ طلب العملة الأجنبية",
        ),
        subject: Some("تعذّر تنفيذ الطلب {{number}} في {{site_name}}"),
        body: "نأسف، تعذّر تنفيذ طلب العملة الأجنبية {{number}} في {{site_name}}.\n\nالسبب: {{reason}}\n\nيمكنك فتح تذكرة من لوحة حسابك للمتابعة.",
        vars: FX_FAILED_VARS,
    },
    Entry {
        event: REFERRAL_REWARDED,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به دعوت‌کننده: دوستی که دعوت کرده بود اولین خریدش را انجام داد و پاداش دعوت پرداخت شد",
            "E-mail to the inviter: the friend they invited made a first purchase and the reward was paid",
            "رسالة إلى الداعي: أتمّ الصديق المدعو أول عملية شراء وتم دفع المكافأة",
        ),
        subject: Some("پاداش دعوت شما در {{site_name}} پرداخت شد"),
        body: "دوستی که به {{site_name}} دعوت کرده بودید اولین خریدش را انجام داد.\nپاداش دعوت به کیف پول شما اضافه شد؛ مبلغ را در بخش دعوت از دوستان ببینید.",
        vars: KYC_VERIFIED_VARS,
    },
    Entry {
        event: REFERRAL_REWARDED,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به دعوت‌کننده: دوستی که دعوت کرده بود اولین خریدش را انجام داد و پاداش دعوت پرداخت شد",
            "E-mail to the inviter: the friend they invited made a first purchase and the reward was paid",
            "رسالة إلى الداعي: أتمّ الصديق المدعو أول عملية شراء وتم دفع المكافأة",
        ),
        subject: Some("Your referral reward on {{site_name}} was paid"),
        body: "A friend you invited to {{site_name}} made their first purchase.\nYour referral reward was added to your wallet; see the amount in the referral section.",
        vars: KYC_VERIFIED_VARS,
    },
    Entry {
        event: REFERRAL_REWARDED,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به دعوت‌کننده: دوستی که دعوت کرده بود اولین خریدش را انجام داد و پاداش دعوت پرداخت شد",
            "E-mail to the inviter: the friend they invited made a first purchase and the reward was paid",
            "رسالة إلى الداعي: أتمّ الصديق المدعو أول عملية شراء وتم دفع المكافأة",
        ),
        subject: Some("تم دفع مكافأة دعوتك في {{site_name}}"),
        body: "أتمّ صديق دعوتَه إلى {{site_name}} أول عملية شراء.\nتمت إضافة مكافأة الدعوة إلى محفظتك؛ اطّلع على المبلغ في قسم دعوة الأصدقاء.",
        vars: KYC_VERIFIED_VARS,
    },
    Entry {
        event: CONTACT_CHANGED_BY_STAFF,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: پشتیبانی شمارهٔ موبایل یا ایمیل او را تغییر داد (به ایمیل قدیمی ارسال می‌شود)",
            "E-mail to the customer: support changed their phone or e-mail (sent to the old e-mail)",
            "رسالة إلى العميل: غيّر الدعم رقم جواله أو بريده (تُرسل إلى البريد القديم)",
        ),
        subject: Some("اطلاعات تماس حساب شما در {{site_name}} تغییر کرد"),
        body: "{{contact}} حساب شما در {{site_name}} را پشتیبانی تغییر داد و همهٔ نشست‌های شما بسته شد.\nاگر این تغییر را شما نخواسته‌اید، فوراً با پشتیبانی تماس بگیرید.",
        vars: CONTACT_CHANGED_VARS,
    },
    Entry {
        event: CONTACT_CHANGED_BY_STAFF,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: پشتیبانی شمارهٔ موبایل یا ایمیل او را تغییر داد (به ایمیل قدیمی ارسال می‌شود)",
            "E-mail to the customer: support changed their phone or e-mail (sent to the old e-mail)",
            "رسالة إلى العميل: غيّر الدعم رقم جواله أو بريده (تُرسل إلى البريد القديم)",
        ),
        subject: Some("Your contact details on {{site_name}} were changed"),
        body: "Support changed the {{contact}} on your {{site_name}} account and all your sessions were ended.\nIf you did not ask for this, contact support right away.",
        vars: CONTACT_CHANGED_VARS,
    },
    Entry {
        event: CONTACT_CHANGED_BY_STAFF,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: پشتیبانی شمارهٔ موبایل یا ایمیل او را تغییر داد (به ایمیل قدیمی ارسال می‌شود)",
            "E-mail to the customer: support changed their phone or e-mail (sent to the old e-mail)",
            "رسالة إلى العميل: غيّر الدعم رقم جواله أو بريده (تُرسل إلى البريد القديم)",
        ),
        subject: Some("تم تغيير بيانات الاتصال بحسابك في {{site_name}}"),
        body: "قام الدعم بتغيير {{contact}} الخاص بحسابك في {{site_name}} وتم إنهاء جميع جلساتك.\nإذا لم تطلب ذلك، فتواصل مع الدعم فوراً.",
        vars: CONTACT_CHANGED_VARS,
    },
    Entry {
        event: ORDER_EXPIRY_REMINDER,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: سفارش او به‌زودی منقضی می‌شود",
            "E-mail to the customer: their order is about to expire",
            "رسالة إلى العميل: طلبه على وشك الانتهاء",
        ),
        subject: Some("سفارش {{number}} در {{site_name}} {{days}} دیگر منقضی می‌شود"),
        body: "سفارش {{number}} ({{product}}) شما در {{site_name}} {{days}} دیگر، در تاریخ {{date}} منقضی می‌شود.\nبرای ادامهٔ استفاده می‌توانید پیش از آن تاریخ سفارش خود را تمدید کنید.",
        vars: ORDER_EXPIRY_VARS,
    },
    Entry {
        event: ORDER_EXPIRY_REMINDER,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: سفارش او به‌زودی منقضی می‌شود",
            "E-mail to the customer: their order is about to expire",
            "رسالة إلى العميل: طلبه على وشك الانتهاء",
        ),
        subject: Some("Order {{number}} on {{site_name}} expires in {{days}}"),
        body: "Your order {{number}} ({{product}}) on {{site_name}} expires in {{days}}, on {{date}}.\nTo keep using it, renew your order before that date.",
        vars: ORDER_EXPIRY_VARS,
    },
    Entry {
        event: ORDER_EXPIRY_REMINDER,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: سفارش او به‌زودی منقضی می‌شود",
            "E-mail to the customer: their order is about to expire",
            "رسالة إلى العميل: طلبه على وشك الانتهاء",
        ),
        subject: Some("ينتهي الطلب {{number}} في {{site_name}} بعد {{days}}"),
        body: "ينتهي طلبك {{number}} ({{product}}) في {{site_name}} بعد {{days}}، بتاريخ {{date}}.\nللاستمرار في الاستخدام، جدّد طلبك قبل ذلك التاريخ.",
        vars: ORDER_EXPIRY_VARS,
    },
    Entry {
        event: ORDER_PAID,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: پرداخت فاکتور او ثبت شد",
            "E-mail to the customer: the payment of their invoice was received",
            "رسالة إلى العميل: تم استلام دفعة فاتورته",
        ),
        subject: Some("پرداخت شما در {{site_name}} ثبت شد"),
        body: "پرداخت فاکتور {{number}} شما در {{site_name}} با موفقیت ثبت شد.\nوضعیت سفارش‌ها را از پنل کاربری دنبال کنید.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_PAID,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: پرداخت فاکتور او ثبت شد",
            "E-mail to the customer: the payment of their invoice was received",
            "رسالة إلى العميل: تم استلام دفعة فاتورته",
        ),
        subject: Some("Payment received on {{site_name}}"),
        body: "Your payment for invoice {{number}} on {{site_name}} was received.\nYou can follow your orders in your panel.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_PAID,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: پرداخت فاکتور او ثبت شد",
            "E-mail to the customer: the payment of their invoice was received",
            "رسالة إلى العميل: تم استلام دفعة فاتورته",
        ),
        subject: Some("تم استلام دفعتك في {{site_name}}"),
        body: "تم استلام دفعة الفاتورة {{number}} في {{site_name}} بنجاح.\nيمكنك متابعة طلباتك من لوحة التحكم.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_IN_PROGRESS,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: سفارش او در حال انجام است",
            "E-mail to the customer: their order is now in progress",
            "رسالة إلى العميل: طلبه قيد التنفيذ الآن",
        ),
        subject: Some("سفارش {{number}} در {{site_name}} در حال انجام است"),
        body: "سفارش {{number}} شما در {{site_name}} در حال انجام است.\nپس از تکمیل به شما اطلاع می‌دهیم.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_IN_PROGRESS,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: سفارش او در حال انجام است",
            "E-mail to the customer: their order is now in progress",
            "رسالة إلى العميل: طلبه قيد التنفيذ الآن",
        ),
        subject: Some("Order {{number}} on {{site_name}} is in progress"),
        body: "Your order {{number}} on {{site_name}} is now being processed.\nWe will let you know when it is complete.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_IN_PROGRESS,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: سفارش او در حال انجام است",
            "E-mail to the customer: their order is now in progress",
            "رسالة إلى العميل: طلبه قيد التنفيذ الآن",
        ),
        subject: Some("الطلب {{number}} قيد التنفيذ في {{site_name}}"),
        body: "طلبك {{number}} في {{site_name}} قيد التنفيذ الآن.\nسنبلغك عند اكتماله.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_COMPLETED,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: سفارش او تکمیل شد",
            "E-mail to the customer: their order is complete",
            "رسالة إلى العميل: اكتمل طلبه",
        ),
        subject: Some("سفارش {{number}} در {{site_name}} تکمیل شد"),
        body: "سفارش {{number}} شما در {{site_name}} تکمیل شد.\nجزئیات را در پنل کاربری ببینید.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_COMPLETED,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: سفارش او تکمیل شد",
            "E-mail to the customer: their order is complete",
            "رسالة إلى العميل: اكتمل طلبه",
        ),
        subject: Some("Order {{number}} on {{site_name}} is complete"),
        body: "Your order {{number}} on {{site_name}} is complete.\nSee the details in your panel.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_COMPLETED,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: سفارش او تکمیل شد",
            "E-mail to the customer: their order is complete",
            "رسالة إلى العميل: اكتمل طلبه",
        ),
        subject: Some("اكتمل الطلب {{number}} في {{site_name}}"),
        body: "اكتمل طلبك {{number}} في {{site_name}}.\nاطّلع على التفاصيل في لوحة التحكم.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_REFUNDED,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل به مشتری: مبلغ سفارش او بازگردانده شد",
            "E-mail to the customer: their order was refunded",
            "رسالة إلى العميل: تم استرداد مبلغ طلبه",
        ),
        subject: Some("وجه سفارش {{number}} در {{site_name}} بازگردانده شد"),
        body: "وجه سفارش {{number}} شما در {{site_name}} بازگردانده شد.\nجزئیات بازگشت وجه را در پنل کاربری ببینید.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_REFUNDED,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل به مشتری: مبلغ سفارش او بازگردانده شد",
            "E-mail to the customer: their order was refunded",
            "رسالة إلى العميل: تم استرداد مبلغ طلبه",
        ),
        subject: Some("Order {{number}} on {{site_name}} was refunded"),
        body: "Your order {{number}} on {{site_name}} was refunded.\nSee the refund details in your panel.",
        vars: ORDER_MAIL_VARS,
    },
    Entry {
        event: ORDER_REFUNDED,
        channel: Channel::Email,
        locale: "ar",
        description: text(
            "ایمیل به مشتری: مبلغ سفارش او بازگردانده شد",
            "E-mail to the customer: their order was refunded",
            "رسالة إلى العميل: تم استرداد مبلغ طلبه",
        ),
        subject: Some("تم استرداد الطلب {{number}} في {{site_name}}"),
        body: "تم استرداد مبلغ طلبك {{number}} في {{site_name}}.\nاطّلع على تفاصيل الاسترداد في لوحة التحكم.",
        vars: ORDER_MAIL_VARS,
    },
];

// ------------------------------------------------------------------ categories

pub(crate) const CAT_PAYMENT: &str = "payment";
pub(crate) const CAT_KYC: &str = "kyc";
pub(crate) const CAT_ORDERS: &str = "orders";
pub(crate) const CAT_TICKETS: &str = "tickets";
pub(crate) const CAT_REFERRAL: &str = "referral";

pub(crate) static CATEGORIES: &[CategoryDef] = &[
    CategoryDef {
        key: CAT_SECURITY,
        locked: true,
        description: Text {
            fa: "امنیت حساب: کد ورود و تغییر اطلاعات تماس",
            en: "Account security: sign-in codes and contact changes",
            ar: "أمان الحساب: رموز الدخول وتغيير بيانات الاتصال",
        },
        opt_in: false,
    },
    CategoryDef {
        key: CAT_PAYMENT,
        locked: true,
        description: Text {
            fa: "پرداخت و پول: تأیید پرداخت، شارژ کیف پول، بازگشت وجه و درخواست‌های ارزی",
            en: "Payments and money: payment receipts, wallet top-ups, refunds and currency requests",
            ar: "المدفوعات والأموال: إيصالات الدفع وشحن المحفظة والاسترداد وطلبات العملات",
        },
        opt_in: false,
    },
    CategoryDef {
        key: CAT_KYC,
        locked: true,
        description: Text {
            fa: "احراز هویت: نتیجهٔ بررسی مدارک",
            en: "Identity verification: the outcome of your review",
            ar: "التحقق من الهوية: نتيجة المراجعة",
        },
        opt_in: false,
    },
    CategoryDef {
        key: CAT_ORDERS,
        locked: false,
        description: Text {
            fa: "سفارش‌ها: در حال انجام، تکمیل‌شده، تحویل و یادآوری انقضا",
            en: "Orders: in progress, completed, delivery and expiry reminders",
            ar: "الطلبات: قيد التنفيذ والمكتملة والتسليم وتذكير الانتهاء",
        },
        opt_in: false,
    },
    CategoryDef {
        key: CAT_TICKETS,
        locked: false,
        description: Text {
            fa: "پشتیبانی: پاسخ به تیکت‌ها",
            en: "Support: replies to your tickets",
            ar: "الدعم: الردود على تذاكرك",
        },
        opt_in: false,
    },
    CategoryDef {
        key: CAT_REFERRAL,
        locked: false,
        description: Text {
            fa: "دعوت دوستان و هدیه‌ها: پاداش دعوت و کد هدیه",
            en: "Referrals and gifts: invite rewards and welcome vouchers",
            ar: "الدعوات والهدايا: مكافآت الدعوة وقسائم الترحيب",
        },
        opt_in: false,
    },
    CategoryDef {
        key: CAT_MARKETING,
        locked: false,
        description: Text {
            fa: "پیشنهادها و خبرهای تبلیغاتی (به‌طور پیش‌فرض خاموش است)",
            en: "Offers and promotional news (off unless you switch it on)",
            ar: "العروض والأخبار الترويجية (متوقفة ما لم تفعّلها)",
        },
        opt_in: true,
    },
];

/// The category of an outbox event kind or template event key; `None` for staff-only and
/// internal events (never customer messages). The module answers `auth.otp` itself.
pub(crate) fn category_of(kind: &str) -> Option<&'static str> {
    Some(match kind {
        CONTACT_CHANGED_BY_STAFF => CAT_SECURITY,
        ORDER_PAID | ORDER_REFUNDED | "payments.succeeded" | FX_PAID | FX_DONE | FX_FAILED => {
            CAT_PAYMENT
        }
        KYC_VERIFIED | KYC_REJECTED => CAT_KYC,
        "orders.order_status_changed"
        | "orders.delivery_updated"
        | ORDER_IN_PROGRESS
        | ORDER_COMPLETED
        | ORDER_EXPIRY_REMINDER => CAT_ORDERS,
        TICKETS_REPLIED => CAT_TICKETS,
        REFERRAL_REWARDED | "vouchers.welcome_granted" => CAT_REFERRAL,
        _ => return None,
    })
}

pub(crate) static CATALOG: NotifyCatalog = NotifyCatalog {
    entries: ENTRIES,
    categories: CATEGORIES,
    category_of,
};
