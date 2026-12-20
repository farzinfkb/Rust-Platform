//! The template catalog (what can be customised, with the default texts) and the tiny template
//! language: plain text with `{{name}}` placeholders and nothing else (no logic, no markup, no
//! includes). Variables come from a per-entry allow-list declared here, so a template can never
//! reach anything the code did not hand out.

use serde::{Deserialize, Serialize};

/// Longest body of any template (database check as well).
pub const MAX_BODY_CHARS: usize = 5000;
/// Longest e-mail subject.
pub const MAX_SUBJECT_CHARS: usize = 200;
/// Telegram refuses messages above 4096 characters; stay below.
pub const MAX_TELEGRAM_BODY_CHARS: usize = 4000;

/// Event keys (outbox kinds where the event is one; `auth.otp` is the login-code message).
pub const AUTH_OTP: &str = "auth.otp";
pub const INVENTORY_LOW_STOCK: &str = "inventory.low_stock";
pub const TICKETS_CREATED: &str = "tickets.created";
pub const TICKETS_REPLIED: &str = "tickets.replied";
pub const KYC_VERIFIED: &str = "kyc.verified";
pub const KYC_REJECTED: &str = "kyc.rejected";
pub const FX_PAID: &str = "fx.request.paid";
pub const FX_DONE: &str = "fx.request.done";
pub const FX_FAILED: &str = "fx.request.failed";
pub const ORDER_EXPIRY_REMINDER: &str = "orders.expiry_reminder";
pub const REFERRAL_REWARDED: &str = "referral.rewarded";
/// Ordinary order mails (decisions §77). `ORDER_PAID` and `ORDER_REFUNDED` are outbox kinds;
/// `orders.in_progress` and `orders.completed` are the two targets of `orders.order_status_changed`
/// that are mailed.
pub const ORDER_PAID: &str = "orders.invoice_paid";
pub const ORDER_IN_PROGRESS: &str = "orders.in_progress";
pub const ORDER_COMPLETED: &str = "orders.completed";
pub const ORDER_REFUNDED: &str = "orders.order_refunded";
/// Support replaced a customer's phone or e-mail (decisions §64).
pub const CONTACT_CHANGED_BY_STAFF: &str = "auth.contact_changed_by_staff";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Email,
    Telegram,
}

impl Channel {
    pub fn key(self) -> &'static str {
        match self {
            Channel::Email => "email",
            Channel::Telegram => "telegram",
        }
    }

    pub fn parse(s: &str) -> Option<Channel> {
        match s {
            "email" => Some(Channel::Email),
            "telegram" => Some(Channel::Telegram),
            _ => None,
        }
    }

    /// Body length cap of the channel.
    pub fn max_body_chars(self) -> usize {
        match self {
            Channel::Email => MAX_BODY_CHARS,
            Channel::Telegram => MAX_TELEGRAM_BODY_CHARS,
        }
    }

    pub fn has_subject(self) -> bool {
        self == Channel::Email
    }
}

/// A static text in the three panel languages (Persian is the fallback of the API).
#[derive(Debug, Clone, Copy)]
pub struct Text {
    pub fa: &'static str,
    pub en: &'static str,
    pub ar: &'static str,
}

impl Text {
    pub fn get(&self, l: kit_http::i18n::Locale) -> &'static str {
        use kit_http::i18n::Locale;
        match l {
            Locale::Fa => self.fa,
            Locale::En => self.en,
            Locale::Ar => self.ar,
        }
    }
}

const fn text(fa: &'static str, en: &'static str, ar: &'static str) -> Text {
    Text { fa, en, ar }
}

/// One variable a template may use.
#[derive(Debug, Clone, Copy)]
pub struct Var {
    pub name: &'static str,
    pub description: Text,
    /// Example value for the preview (Persian digits where the real text uses them).
    pub sample: &'static str,
    pub sample_fa: &'static str,
    /// The body must contain it (saving without it is refused).
    pub required: bool,
    /// Never allowed in the subject (subjects show up in lock screens and mail lists).
    pub secret: bool,
}

const fn var(name: &'static str, description: Text, sample: &'static str) -> Var {
    Var {
        name,
        description,
        sample,
        sample_fa: sample,
        required: false,
        secret: false,
    }
}

/// One customisable message: event × channel × locale with its default text.
#[derive(Debug)]
pub struct Entry {
    pub event: &'static str,
    pub channel: Channel,
    pub locale: &'static str,
    pub description: Text,
    /// E-mail only.
    pub subject: Option<&'static str>,
    pub body: &'static str,
    pub vars: &'static [Var],
}

impl Entry {
    pub fn var(&self, name: &str) -> Option<&'static Var> {
        self.vars.iter().find(|v| v.name == name)
    }

    /// Sample values for the preview.
    pub fn samples(&self) -> Vec<(&'static str, String)> {
        self.vars
            .iter()
            .map(|v| {
                let s = if self.locale == "fa" {
                    v.sample_fa
                } else {
                    v.sample
                };
                (v.name, s.to_owned())
            })
            .collect()
    }
}

const OTP_VARS: &[Var] = &[
    var(
        "brand",
        text(
            "نام برند سایت",
            "Site brand name",
            "اسم العلامة التجارية للموقع",
        ),
        "Acme",
    ),
    Var {
        name: "code",
        description: text(
            "کد یک‌بارمصرف ورود (الزامی: پیام بدون آن بی‌فایده است)",
            "The one-time login code (required: a message without it is useless)",
            "رمز الدخول لمرة واحدة (مطلوب: الرسالة بدونه عديمة الفائدة)",
        ),
        sample: "123456",
        sample_fa: "123456",
        required: true,
        secret: true,
    },
    Var {
        name: "valid_minutes",
        description: text(
            "چند دقیقه کد معتبر می‌ماند",
            "How many minutes the code stays valid",
            "عدد الدقائق التي يبقى فيها الرمز صالحاً",
        ),
        sample: "2",
        sample_fa: "۲",
        required: false,
        secret: false,
    },
];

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

/// Order expiry reminder (decisions §58). `product` is the product name in the template's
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

/// Every customisable message. Defaults here are what the code sends when no override exists.
pub static CATALOG: &[Entry] = &[
    Entry {
        event: AUTH_OTP,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل کد ورود، بخش فارسی (ایمیل هر دو زبان را دارد؛ بخش اول به زبان کاربر است)",
            "Login code e-mail, Persian block (the mail carries both languages; the first block follows the user's locale)",
            "رسالة رمز الدخول، القسم الفارسي (تحمل الرسالة اللغتين؛ القسم الأول بلغة المستخدم)",
        ),
        subject: Some("کد ورود {{brand}}"),
        body: "کد ورود شما به {{brand}}:\n\n{{code}}\n\nاین کد تا {{valid_minutes}} دقیقه معتبر است.\nاگر شما این کد را درخواست نکرده‌اید، این ایمیل را نادیده بگیرید.",
        vars: OTP_VARS,
    },
    Entry {
        event: AUTH_OTP,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل کد ورود، بخش انگلیسی (ایمیل هر دو زبان را دارد؛ بخش اول به زبان کاربر است)",
            "Login code e-mail, English block (the mail carries both languages; the first block follows the user's locale)",
            "رسالة رمز الدخول، القسم الإنجليزي (تحمل الرسالة اللغتين؛ القسم الأول بلغة المستخدم)",
        ),
        subject: Some("{{brand}} sign-in code"),
        body: "Your {{brand}} sign-in code:\n\n{{code}}\n\nThis code is valid for {{valid_minutes}} minutes.\nIf you did not ask for it, ignore this email.",
        vars: OTP_VARS,
    },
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

pub fn find(event: &str, channel: Channel, locale: &str) -> Option<&'static Entry> {
    CATALOG
        .iter()
        .find(|e| e.event == event && e.channel == channel && e.locale == locale)
}

// ------------------------------------------------------------------ language

/// Why a template is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// `{{` without `}}`, or a lone `}}`.
    Syntax,
    /// A placeholder that is not on the allow-list (or is not even a name).
    UnknownVariable(String),
}

enum Piece<'a> {
    Text(&'a str),
    Var(&'a str),
}

fn valid_name(n: &str) -> bool {
    let mut chars = n.chars();
    n.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// What shows up in an error for a bad placeholder: harmless characters only, bounded.
fn shown(n: &str) -> String {
    n.chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
}

fn parse(t: &str) -> Result<Vec<Piece<'_>>, TemplateError> {
    let mut out = Vec::new();
    let mut rest = t;
    while !rest.is_empty() {
        let open = rest.find("{{");
        let close = rest.find("}}");
        match (open, close) {
            (None, None) => {
                out.push(Piece::Text(rest));
                break;
            }
            (Some(o), c) if c.is_none_or(|c| o < c) => {
                if o > 0 {
                    out.push(Piece::Text(&rest[..o]));
                }
                let after = &rest[o + 2..];
                let end = after.find("}}").ok_or(TemplateError::Syntax)?;
                let name = after[..end].trim();
                if !valid_name(name) {
                    return Err(TemplateError::UnknownVariable(shown(name)));
                }
                out.push(Piece::Var(name));
                rest = &after[end + 2..];
            }
            _ => return Err(TemplateError::Syntax),
        }
    }
    Ok(out)
}

/// Names a template uses (in order, repeated names once), or the first syntax/name problem.
pub fn variables_used(t: &str) -> Result<Vec<String>, TemplateError> {
    let mut seen: Vec<String> = Vec::new();
    for p in parse(t)? {
        if let Piece::Var(n) = p
            && !seen.iter().any(|s| s == n)
        {
            seen.push(n.to_owned());
        }
    }
    Ok(seen)
}

/// Fills the placeholders. A placeholder without a value is an error; values are inserted as
/// they are (one pass: a value containing `{{x}}` is not expanded again).
pub fn render(t: &str, values: &[(&str, &str)]) -> Result<String, TemplateError> {
    let mut out = String::with_capacity(t.len() + 32);
    for p in parse(t)? {
        match p {
            Piece::Text(s) => out.push_str(s),
            Piece::Var(n) => match values.iter().find(|(k, _)| *k == n) {
                Some((_, v)) => out.push_str(v),
                None => return Err(TemplateError::UnknownVariable(n.to_owned())),
            },
        }
    }
    Ok(out)
}

/// A checked template field, ready to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub subject: Option<String>,
    pub body: String,
}

/// One validation problem: `(field, code, variable)`.
pub type Issue = (&'static str, &'static str, Option<String>);

/// CRLF to LF, outer whitespace trimmed.
pub fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

fn has_bad_control(s: &str, allow_newline: bool) -> bool {
    s.chars()
        .any(|c| c.is_control() && !(allow_newline && (c == '\n' || c == '\t')))
}

/// Full validation of a subject and body for an entry. Returns every problem found.
pub fn validate(entry: &Entry, subject: Option<&str>, body: &str) -> Result<Checked, Vec<Issue>> {
    let mut issues: Vec<Issue> = Vec::new();
    let body = normalize(body);
    let subject = subject.map(normalize).filter(|s| !s.is_empty());

    // Body: presence, length, characters.
    if body.is_empty() {
        issues.push(("body", "template_required", None));
    } else if body.chars().count() > entry.channel.max_body_chars() {
        issues.push(("body", "template_too_long", None));
    } else if has_bad_control(&body, true) {
        issues.push(("body", "template_invalid", None));
    }
    // Subject: e-mail only, one line.
    match (&subject, entry.channel.has_subject()) {
        (None, true) => issues.push(("subject", "template_required", None)),
        (Some(_), false) => issues.push(("subject", "template_subject_not_allowed", None)),
        (Some(s), true) => {
            if s.chars().count() > MAX_SUBJECT_CHARS {
                issues.push(("subject", "template_too_long", None));
            } else if has_bad_control(s, false) {
                issues.push(("subject", "template_invalid", None));
            }
        }
        (None, false) => {}
    }
    // Placeholders.
    if !body.is_empty() {
        check_vars(entry, "body", &body, false, &mut issues);
        // Required variables must be present when the body parses.
        if let Ok(used) = variables_used(&body) {
            for v in entry.vars.iter().filter(|v| v.required) {
                if !used.iter().any(|u| u == v.name) {
                    issues.push(("body", "template_missing_variable", Some(v.name.to_owned())));
                }
            }
        }
    }
    if let Some(s) = &subject {
        check_vars(entry, "subject", s, true, &mut issues);
    }
    if issues.is_empty() {
        Ok(Checked { subject, body })
    } else {
        Err(issues)
    }
}

fn check_vars(entry: &Entry, field: &'static str, text: &str, subject: bool, out: &mut Vec<Issue>) {
    match variables_used(text) {
        Err(TemplateError::Syntax) => out.push((field, "template_syntax", None)),
        Err(TemplateError::UnknownVariable(n)) => {
            out.push((field, "template_unknown_variable", Some(n)));
        }
        Ok(used) => {
            for n in used {
                let allowed = entry.var(&n).is_some_and(|v| !(subject && v.secret));
                if !allowed {
                    out.push((field, "template_unknown_variable", Some(shown(&n))));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn placeholders_render_in_one_pass() {
        assert_eq!(
            render("a {{x}} b {{ y }}", &[("x", "1"), ("y", "{{x}}")]).unwrap(),
            "a 1 b {{x}}"
        );
        assert_eq!(render("{{x}}{{x}}", &[("x", "ab")]).unwrap(), "abab");
        assert_eq!(
            render("{{z}}", &[("x", "1")]),
            Err(TemplateError::UnknownVariable("z".into()))
        );
        assert_eq!(render("{ x } {", &[]).unwrap(), "{ x } {");
    }

    #[test]
    fn syntax_problems() {
        for bad in ["{{x", "x}}", "}} {{x}}", "{{x}} {{"] {
            assert_eq!(
                render(bad, &[("x", "1")]),
                Err(TemplateError::Syntax),
                "{bad}"
            );
        }
        for bad in [
            "{{ }}",
            "{{a b}}",
            "{{A}}",
            "{{x.y}}",
            "{{{x}}}",
            "{{1x}}",
            "{{ x() }}",
        ] {
            assert!(
                matches!(variables_used(bad), Err(TemplateError::UnknownVariable(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn every_default_is_valid_and_renders_with_its_samples() {
        for e in CATALOG {
            let checked = validate(e, e.subject, e.body)
                .unwrap_or_else(|i| panic!("{} {} {}: {i:?}", e.event, e.channel.key(), e.locale));
            assert_eq!(checked.body, e.body);
            let samples = e.samples();
            let values: Vec<(&str, &str)> = samples.iter().map(|(k, v)| (*k, v.as_str())).collect();
            render(e.body, &values).unwrap();
            if let Some(s) = e.subject {
                render(s, &values).unwrap();
            }
            assert!(e.body.chars().count() <= e.channel.max_body_chars());
        }
    }

    #[test]
    fn catalog_keys_are_unique() {
        for (i, a) in CATALOG.iter().enumerate() {
            for b in &CATALOG[i + 1..] {
                assert!(
                    (a.event, a.channel, a.locale) != (b.event, b.channel, b.locale),
                    "{}",
                    a.event
                );
            }
        }
    }

    #[test]
    fn otp_needs_the_code_and_keeps_it_out_of_the_subject() {
        let e = find(AUTH_OTP, Channel::Email, "en").unwrap();
        let issues = validate(e, Some("Hi {{brand}}"), "no code here").unwrap_err();
        assert!(issues.contains(&("body", "template_missing_variable", Some("code".into()))));
        let issues = validate(e, Some("Code {{code}}"), "{{code}}").unwrap_err();
        assert!(issues.contains(&("subject", "template_unknown_variable", Some("code".into()))));
        assert!(validate(e, Some("Hi"), "{{code}} please").is_ok());
    }

    #[test]
    fn unknown_variables_and_caps() {
        let e = find(INVENTORY_LOW_STOCK, Channel::Telegram, "fa").unwrap();
        let issues = validate(e, None, "x {{password}}").unwrap_err();
        assert_eq!(
            issues,
            vec![("body", "template_unknown_variable", Some("password".into()))]
        );
        assert!(validate(e, None, &"a".repeat(4000)).is_ok());
        assert_eq!(
            validate(e, None, &"a".repeat(4001)).unwrap_err()[0].1,
            "template_too_long"
        );
        assert_eq!(
            validate(e, Some("s"), "x").unwrap_err()[0].1,
            "template_subject_not_allowed"
        );
        let mail = find(AUTH_OTP, Channel::Email, "fa").unwrap();
        assert_eq!(
            validate(mail, Some("a\nb"), "{{code}}").unwrap_err()[0].1,
            "template_invalid"
        );
        assert_eq!(
            validate(mail, None, "{{code}}").unwrap_err()[0].1,
            "template_required"
        );
        assert!(
            validate(
                mail,
                Some("s"),
                &format!("{{{{code}}}}{}", "a".repeat(4990))
            )
            .is_ok()
        );
        assert_eq!(
            validate(
                mail,
                Some("s"),
                &format!("{{{{code}}}}{}", "a".repeat(5000))
            )
            .unwrap_err()[0]
                .1,
            "template_too_long"
        );
    }
}
