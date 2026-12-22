#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! The app catalog contract: what [`check_catalog`] accepts and refuses, and how the module's
//! own login-code entries and categories combine with the app's.

#[path = "support/catalog.rs"]
mod shop;

use mod_notify::{
    AUTH_OTP, CAT_MARKETING, CAT_SECURITY, CategoryDef, Channel, Entry, NotifyCatalog, OWN_ENTRIES,
    Text, check_catalog, text,
};

const T: Text = text("متن", "text", "نص");

const fn cat(key: &'static str, locked: bool, opt_in: bool) -> CategoryDef {
    CategoryDef {
        key,
        locked,
        description: T,
        opt_in,
    }
}

static GOOD_CATS: &[CategoryDef] = &[
    cat(CAT_SECURITY, true, false),
    cat("orders", false, false),
    cat(CAT_MARKETING, false, true),
];

const fn entry(event: &'static str) -> Entry {
    Entry {
        event,
        channel: Channel::Telegram,
        locale: "fa",
        description: T,
        subject: None,
        body: "سفارش ثبت شد",
        vars: &[],
    }
}

static ONE: &[Entry] = &[entry("orders.created")];

fn orders(kind: &str) -> Option<&'static str> {
    (kind == "orders.created").then_some("orders")
}

#[test]
fn the_shop_catalog_passes() {
    check_catalog(&shop::CATALOG).unwrap();
    // The module's entries come first and are found through the app catalog.
    let all: Vec<&Entry> = shop::CATALOG.all().collect();
    assert_eq!(all.len(), OWN_ENTRIES.len() + shop::ENTRIES.len());
    assert!(std::ptr::eq(all[0], &OWN_ENTRIES[0]));
    assert!(shop::CATALOG.find(AUTH_OTP, Channel::Email, "en").is_some());
    assert!(
        shop::CATALOG
            .find(shop::INVENTORY_LOW_STOCK, Channel::Telegram, "fa")
            .is_some()
    );
    // The login code is security whatever the app says; unknown kinds have no category.
    assert_eq!(
        shop::CATALOG.category_of_event(AUTH_OTP),
        Some(CAT_SECURITY)
    );
    assert_eq!(shop::CATALOG.category_of_event("nope"), None);
}

#[test]
fn a_minimal_catalog_passes() {
    static C: NotifyCatalog = NotifyCatalog {
        entries: ONE,
        categories: GOOD_CATS,
        category_of: orders,
    };
    check_catalog(&C).unwrap();
}

#[test]
fn broken_catalogs_are_refused() {
    static NO_SECURITY: &[CategoryDef] = &[cat(CAT_MARKETING, false, true)];
    static SECURITY_UNLOCKED: &[CategoryDef] = &[
        cat(CAT_SECURITY, false, false),
        cat(CAT_MARKETING, false, true),
    ];
    static MARKETING_ON: &[CategoryDef] = &[
        cat(CAT_SECURITY, true, false),
        cat(CAT_MARKETING, false, false),
    ];
    static LOCKED_OPT_IN: &[CategoryDef] = &[
        cat(CAT_SECURITY, true, false),
        cat(CAT_MARKETING, false, true),
        cat("x", true, true),
    ];
    static DUP_CAT: &[CategoryDef] = &[
        cat(CAT_SECURITY, true, false),
        cat(CAT_MARKETING, false, true),
        cat(CAT_MARKETING, false, true),
    ];
    static DUP_ENTRY: &[Entry] = &[entry("orders.created"), entry("orders.created")];
    static OWN_KEY: &[Entry] = &[Entry {
        channel: Channel::Email,
        subject: Some("s"),
        body: "b",
        ..entry(AUTH_OTP)
    }];
    static BAD_LOCALE: &[Entry] = &[Entry {
        locale: "de",
        ..entry("orders.created")
    }];
    static BAD_BODY: &[Entry] = &[Entry {
        body: "{{nope}}",
        ..entry("orders.created")
    }];
    fn unknown(_: &str) -> Option<&'static str> {
        Some("missing")
    }
    let cases: [(&str, NotifyCatalog); 10] = [
        (
            "security",
            NotifyCatalog {
                entries: ONE,
                categories: NO_SECURITY,
                category_of: orders,
            },
        ),
        (
            "security",
            NotifyCatalog {
                entries: ONE,
                categories: SECURITY_UNLOCKED,
                category_of: orders,
            },
        ),
        (
            "marketing",
            NotifyCatalog {
                entries: ONE,
                categories: MARKETING_ON,
                category_of: orders,
            },
        ),
        (
            "locked and opt-in",
            NotifyCatalog {
                entries: ONE,
                categories: LOCKED_OPT_IN,
                category_of: orders,
            },
        ),
        (
            "duplicate category",
            NotifyCatalog {
                entries: ONE,
                categories: DUP_CAT,
                category_of: orders,
            },
        ),
        (
            "duplicate entry",
            NotifyCatalog {
                entries: DUP_ENTRY,
                categories: GOOD_CATS,
                category_of: orders,
            },
        ),
        // Duplicate of the module's own entry is caught first; either way it is refused.
        (
            "",
            NotifyCatalog {
                entries: OWN_KEY,
                categories: GOOD_CATS,
                category_of: orders,
            },
        ),
        (
            "locale",
            NotifyCatalog {
                entries: BAD_LOCALE,
                categories: GOOD_CATS,
                category_of: orders,
            },
        ),
        (
            "",
            NotifyCatalog {
                entries: BAD_BODY,
                categories: GOOD_CATS,
                category_of: orders,
            },
        ),
        (
            "unknown category",
            NotifyCatalog {
                entries: ONE,
                categories: GOOD_CATS,
                category_of: unknown,
            },
        ),
    ];
    for (want, c) in &cases {
        let err = check_catalog(c).expect_err(want);
        assert!(err.contains(want), "{want:?} not in {err:?}");
    }
}
