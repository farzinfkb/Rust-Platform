//! Wallet: one balance per user and currency on a double-entry ledger.
//! Money only moves through [`ledger::post`]: row-locked, idempotent, balanced, immutable.

mod audit_source;
pub use audit_source::AuditService;
mod account;
mod credit;
mod csv;
mod export;
pub mod health;
mod integrity;
pub mod ledger;
mod reports;
mod routes;
mod service;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations, sqlx};
use kit_http::i18n::Message;
use ports::users::UserDirectoryPort;
use tokio::sync::Semaphore;

pub use account::AccountDataService;
pub use credit::CreditLineService;
pub use integrity::{IdKind, IntegrityCheck, IntegrityQuery, IntegrityReport, IntegrityStatus};
pub use reports::{WalletFlows, WalletReport, WalletReportQuery};
pub use routes::{Adjust, LedgerEntry, Liability, Wallet as WalletView};
pub use service::WalletService;

/// Forward-only migrations of the `wallet` Postgres schema, for the app to run through `kit_db`.
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "wallet",
    baseline: None,
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "reports",
            sql: include_str!("../migrations/0002_reports.sql"),
        },
        Migration {
            version: 3,
            name: "integrity",
            sql: include_str!("../migrations/0003_integrity.sql"),
        },
        Migration {
            version: 4,
            name: "credit_line",
            sql: include_str!("../migrations/0004_credit_line.sql"),
        },
        Migration {
            version: 5,
            name: "indexes",
            sql: include_str!("../migrations/0005_indexes.sql"),
        },
        Migration {
            version: 6,
            name: "no_truncate",
            sql: include_str!("../migrations/0006_no_truncate.sql"),
        },
        Migration {
            version: 7,
            name: "audit_actor_indexes",
            sql: include_str!("../migrations/0007_audit_actor_indexes.sql"),
        },
        Migration {
            version: 8,
            name: "credit_changes_no_truncate",
            sql: include_str!("../migrations/0008_credit_changes_no_truncate.sql"),
        },
        Migration {
            version: 9,
            name: "adjustments_recent_idx",
            sql: include_str!("../migrations/0009_adjustments_recent_idx.sql"),
        },
        Migration {
            version: 10,
            name: "adjustments_actor_idx",
            sql: include_str!("../migrations/0010_adjustments_actor_idx.sql"),
        },
    ],
};

/// The staff permissions its routes ask for. The customer routes are the caller's own data; the
/// reseller's export asks for `reseller.access`, which belongs to the host's reseller module.
pub const PERMISSIONS: &[&str] = &[
    "wallet.view",
    "wallet.adjust",
    "wallet.integrity",
    "wallet.export",
    "reports.view",
];

/// The most one staff adjustment may move, either way, unless the host sets another maximum: far
/// above a real correction, low enough that a few extra zeros are refused and no sum of balances
/// comes near the end of `i64`.
pub const DEFAULT_MAX_ADJUSTMENT_IRR: i64 = 100_000_000_000;
/// The same in US cents (100,000 dollars).
pub const DEFAULT_MAX_ADJUSTMENT_USD: i64 = 10_000_000;

/// Module state: the database, the user directory and the limits of a staff adjustment.
#[derive(Clone)]
pub struct Wallet {
    db: Db,
    users: Option<Arc<dyn UserDirectoryPort>>,
    max_adjustment_irr: i64,
    max_adjustment_usd: i64,
    /// Ledger downloads by staff at one time: each holds a connection for as long as the client reads.
    staff_exports: Arc<Semaphore>,
    /// The same for resellers, apart, so that neither side can keep the other out.
    own_exports: Arc<Semaphore>,
    /// Integrity checks asked for over HTTP at one time: one.
    integrity_slot: Arc<Semaphore>,
}

/// Ledger downloads of each kind at one time, per process.
const EXPORT_SLOTS: usize = 3;

impl Wallet {
    /// Module state over `db`, with the default adjustment maximums and no user directory.
    pub fn new(db: Db) -> Self {
        Wallet {
            db,
            users: None,
            max_adjustment_irr: DEFAULT_MAX_ADJUSTMENT_IRR,
            max_adjustment_usd: DEFAULT_MAX_ADJUSTMENT_USD,
            staff_exports: Arc::new(Semaphore::new(EXPORT_SLOTS)),
            own_exports: Arc::new(Semaphore::new(EXPORT_SLOTS)),
            integrity_slot: Arc::new(Semaphore::new(1)),
        }
    }

    /// Sets the most one staff adjustment in `max`'s currency may move, either way; more is refused
    /// with 422 `adjustment_above_max`. Wallets hold rials and dollars only: another currency changes
    /// nothing.
    pub fn with_max_adjustment(mut self, max: kit_money::Money) -> Self {
        match max.currency {
            kit_money::Currency::Irr => self.max_adjustment_irr = max.minor,
            kit_money::Currency::Usd => self.max_adjustment_usd = max.minor,
            _ => {}
        }
        self
    }

    /// `None` for a currency a wallet cannot hold.
    pub(crate) fn max_adjustment(&self, currency: kit_money::Currency) -> Option<kit_money::Money> {
        let minor = match currency {
            kit_money::Currency::Irr => self.max_adjustment_irr,
            kit_money::Currency::Usd => self.max_adjustment_usd,
            _ => return None,
        };
        Some(kit_money::Money::new(minor, currency))
    }

    /// Lets a staff adjustment check that its user exists. Without it adjustments are refused
    /// (503 `customer_lookup_unavailable`).
    pub fn with_user_directory(mut self, users: Arc<dyn UserDirectoryPort>) -> Self {
        self.users = Some(users);
        self
    }

    pub(crate) fn users(&self) -> Option<&dyn UserDirectoryPort> {
        self.users.as_deref()
    }

    /// The database that holds the `wallet` schema.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// What the business owes its customers in `currency`: the sum of the positive balances of
    /// customer wallets, the `total` of `/admin/wallet/liability`. Hosts call
    /// it for their own reports.
    ///
    /// # Errors
    ///
    /// A database error; a total beyond 64 bits is one too.
    pub async fn customer_liability(
        &self,
        currency: kit_money::Currency,
    ) -> Result<kit_money::Money, sqlx::Error> {
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(balance), 0)::bigint FROM wallet.accounts
              WHERE kind = 'user' AND currency = $1 AND balance > 0",
        )
        .bind(currency.code())
        .fetch_one(self.db.pool())
        .await?;
        Ok(kit_money::Money::new(total, currency))
    }
}

/// Persian, Arabic and English texts of the module's codes, for the app to register with
/// `kit_http::i18n`.
pub static MESSAGES: &[Message] = &[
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
    Message {
        code: "adjustment_above_max",
        fa: "مبلغ از حداکثر مجاز برای یک اصلاح دستی بیشتر است.",
        ar: "المبلغ أكبر من الحد الأقصى المسموح لتسوية يدوية واحدة.",
        en: "The amount is above the maximum for one manual adjustment.",
    },
    Message {
        code: "own_wallet",
        fa: "کیف پول خودتان را نمی‌توانید دستی تغییر دهید؛ همکار دیگری باید این کار را انجام دهد.",
        ar: "لا يمكنك تعديل محفظتك بنفسك؛ يجب أن يقوم زميل آخر بذلك.",
        en: "You cannot adjust your own wallet; another staff member has to do it.",
    },
    Message {
        code: "customer_lookup_unavailable",
        fa: "بررسی حساب مشتری اکنون ممکن نیست. کمی بعد دوباره تلاش کنید.",
        ar: "تعذّر التحقق من حساب العميل الآن. حاول مرة أخرى بعد قليل.",
        en: "The customer's account cannot be checked right now. Please try again shortly.",
    },
    Message {
        code: "range_too_large",
        fa: "بازهٔ گزارش حداکثر ۴۰۰ روز است.",
        ar: "الحد الأقصى لنطاق التقرير 400 يوم.",
        en: "A report range is at most 400 days.",
    },
    Message {
        code: "insufficient_balance",
        fa: "موجودی کیف پول کافی نیست.",
        ar: "رصيد المحفظة غير كافٍ.",
        en: "The wallet balance is not enough.",
    },
    Message {
        code: "idempotency_mismatch",
        fa: "این کلید یکتا قبلاً برای عملیات دیگری استفاده شده است.",
        ar: "استُخدم مفتاح التكرار هذا لعملية أخرى.",
        en: "This idempotency key was already used for a different operation.",
    },
    Message {
        code: "export_too_large",
        fa: "این بازه بیش از ۵۰٬۰۰۰ ردیف دارد؛ بازه را کوتاه‌تر کنید.",
        ar: "يحتوي هذا النطاق على أكثر من 50 000 صف؛ قصّر النطاق.",
        en: "This range has more than 50,000 rows; use a shorter range.",
    },
    Message {
        code: "reason_required",
        fa: "دلیل را بنویسید.",
        ar: "اكتب السبب.",
        en: "Enter a reason.",
    },
];

/// A user id that is not a UUID.
const WALLET_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 404,
    code: "not_found",
}];

/// A page past the end (or a user id that is not a UUID); a query that does not parse.
const LEDGER_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];

const REPORT_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 422,
    code: "validation_failed",
}];

/// Too many exports, or a check that is already running.
const BUSY: ErrorSpec = ErrorSpec {
    status: 429,
    code: "rate_limited",
};

const INTEGRITY_ERRORS: &[ErrorSpec] = &[
    BUSY,
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];

const USER_EXPORT_ERRORS: &[ErrorSpec] = &[
    BUSY,
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 422,
        code: "export_too_large",
    },
];

const EXPORT_ERRORS: &[ErrorSpec] = &[
    BUSY,
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 422,
        code: "export_too_large",
    },
];

const ADJUST_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "own_wallet",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "adjustment_above_max",
    },
    ErrorSpec {
        status: 422,
        code: "insufficient_balance",
    },
    ErrorSpec {
        status: 422,
        code: "reason_required",
    },
    ErrorSpec {
        status: 422,
        code: "idempotency_mismatch",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 503,
        code: "customer_lookup_unavailable",
    },
];

/// The module's routes.
pub fn routes<S>() -> Vec<Route<S>>
where
    Wallet: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    [own_routes(), account_routes(), report_routes()]
        .into_iter()
        .flatten()
        .collect()
}

/// The caller's own wallet.
fn own_routes<S>() -> Vec<Route<S>>
where
    Wallet: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::get;
    vec![
        Route::new(
            Method::Get,
            "/api/v1/wallet",
            "getWallet",
            Access::Authenticated,
            get(routes::get_wallet::<S>),
        )
        .doc("wallet", "My wallet balance")
        .describe(concat!(
            "Any signed-in user. Returns the caller's own IRR wallet balance and, for resellers ",
            "with a credit line, the credit limit and the available amount.",
        ))
        .returns::<routes::Wallet>(200, routes::wallet_example),
        Route::new(
            Method::Get,
            "/api/v1/wallet/transactions",
            "listWalletTransactions",
            Access::Authenticated,
            get(routes::my_transactions::<S>),
        )
        .doc("wallet", "My wallet transactions, newest first")
        .describe(concat!(
            "Any signed-in user. Returns the caller's own ledger entries newest first with ",
            "amount, balance after, kind, subject and reason, optionally filtered by `kind`. Page ",
            "with `page` or with the keyset `next_cursor` (not both).",
        ))
        .query::<routes::LedgerQuery>()
        .returns::<kit_api::CursorPage<routes::LedgerEntry>>(200, routes::page_example)
        .errors(LEDGER_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/reseller/wallet/transactions/export",
            "exportResellerLedger",
            Access::Perm("reseller.access"),
            get(routes::export_my_ledger::<S>),
        )
        .doc(
            "wallet",
            "The reseller's own wallet ledger as CSV for a date range (default last 30 days, at most 400; newest first, at most 50 000 rows)",
        )
        .query::<routes::LedgerExportQuery>()
        .csv_download(routes::ledger_csv_example)
        .errors(EXPORT_ERRORS)
        .no_mcp(),
    ]
}

/// One customer's wallet, and the exports, for staff.
fn account_routes<S>() -> Vec<Route<S>>
where
    Wallet: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{get, post};
    vec![
        Route::new(
            Method::Get,
            "/api/v1/admin/wallets/{user_id}",
            "adminGetWallet",
            Access::Perm("wallet.view"),
            get(routes::admin_wallet::<S>),
        )
        .doc("wallet", "A customer's wallet balance")
        .describe(concat!(
            "Requires `wallet.view`. Returns the user's IRR wallet balance and, for resellers ",
            "with a credit line, the credit limit and the amount still available.",
        ))
        .returns::<routes::Wallet>(200, routes::wallet_example)
        .errors(WALLET_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/wallets/{user_id}/transactions",
            "adminListWalletTransactions",
            Access::Perm("wallet.view"),
            get(routes::admin_transactions::<S>),
        )
        .doc("wallet", "A customer's wallet ledger")
        .describe(concat!(
            "Requires `wallet.view`. Returns the user's ledger entries newest first with amount, ",
            "balance after, kind, subject and reason, optionally filtered by `kind`. Page with ",
            "`page` or with the keyset `next_cursor` (not both).",
        ))
        .query::<routes::LedgerQuery>()
        .returns::<kit_api::CursorPage<routes::LedgerEntry>>(200, routes::page_example)
        .errors(LEDGER_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/wallets/{user_id}/transactions/export",
            "adminExportWalletLedger",
            Access::Perm("wallet.export"),
            get(export::export_user::<S>),
        )
        .doc(
            "wallet",
            "One customer's or reseller's wallet ledger as CSV for a date range (default last 30 days, at most 400; newest first; 422 when the range holds more than 50 000 rows). Read-only; no contact data",
        )
        .query::<routes::LedgerExportQuery>()
        .csv_download(export::csv_example)
        .errors(USER_EXPORT_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/wallet/transactions/export",
            "adminExportAllWalletLedgers",
            Access::Perm("wallet.export"),
            get(export::export_all::<S>),
        )
        .doc(
            "wallet",
            "Every wallet's ledger as CSV for a date range (same rules as the single-wallet export, with a user_id column)",
        )
        .query::<routes::LedgerExportQuery>()
        .csv_download(export::csv_example)
        .errors(EXPORT_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/admin/wallets/{user_id}/adjustments",
            "adminAdjustWallet",
            Access::Perm("wallet.adjust"),
            post(routes::adjust::<S>),
        )
        .doc(
            "wallet",
            "Manual credit (positive) or debit (negative) with a mandatory reason",
        )
        .describe(concat!(
            "Requires `wallet.adjust`. Posts a manual ledger entry for the user: a positive ",
            "amount credits, a negative one debits, in IRR or USD. A reason of at least 3 ",
            "characters is required (422 `reason_required`), at most 500 (422 `validation_failed`, ",
            "`field_too_long` on `reason`). An unknown user is 404 `not_found` and a debit beyond ",
            "the balance is 422 `insufficient_balance`. Your own wallet is 403 `own_wallet`. The `Idempotency-Key` header is required ",
            "(422 `field_required` without it) so a retried click posts once. The entry is recorded in the ledger with ",
            "the acting staff id and the reason.",
        ))
        .body::<routes::Adjust>()
        .returns::<routes::Wallet>(201, routes::wallet_example)
        .errors(ADJUST_ERRORS)
        .idempotent_required()
        .dangerous(true)
        // Moves money: never an MCP tool.
        .no_mcp(),
    ]
}

/// Totals and checks over every wallet.
fn report_routes<S>() -> Vec<Route<S>>
where
    Wallet: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::get;
    vec![
        Route::new(
            Method::Get,
            "/api/v1/admin/wallet/liability",
            "adminWalletLiability",
            Access::Perm("wallet.view"),
            get(routes::liability::<S>),
        )
        .doc(
            "wallet",
            "Total customer balances per currency (what the shop owes)",
        )
        .describe(concat!(
            "Requires `wallet.view`. Returns one entry per currency with the sum of positive ",
            "customer balances (what the shop owes), the number of wallets and the receivable ",
            "(credit reseller wallets have used). Computed live from the ledger accounts.",
        ))
        .returns::<Vec<routes::Liability>>(200, routes::liability_example),
        Route::new(
            Method::Get,
            "/api/v1/admin/wallet/integrity",
            "adminWalletIntegrity",
            Access::Perm("wallet.integrity"),
            get(integrity::integrity::<S>),
        )
        .doc(
            "wallet",
            "Ledger integrity: the last stored check, or `?fresh=true` to run it now (read-only, reports violations by id)",
        )
        .query::<IntegrityQuery>()
        .returns::<IntegrityStatus>(200, integrity::integrity_example)
        .errors(INTEGRITY_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/reports/wallet",
            "adminWalletReport",
            Access::Perm("reports.view"),
            get(reports::wallet_report::<S>),
        )
        .doc(
            "admin-reports",
            "Wallet flows in the range (top-ups, spends, refunds, adjustments, rewards and their reversals, gifts, other) and current liability",
        )
        .query::<WalletReportQuery>()
        .returns::<WalletReport>(200, reports::report_example)
        .errors(REPORT_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/reports/wallet/export",
            "adminWalletReportCsv",
            Access::Perm("reports.view"),
            get(reports::wallet_csv::<S>),
        )
        .doc(
            "admin-reports",
            "The wallet report as CSV (same filters and permission as the JSON report; flows rows per currency, then liability rows)",
        )
        .query::<WalletReportQuery>()
        .csv_download(reports::csv_example)
        .errors(REPORT_ERRORS)
        .no_mcp(),
    ]
}
