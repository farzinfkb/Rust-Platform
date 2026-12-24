//! The default roles of the app the module came from, as it registers them with
//! `apply_default_roles`; tests use them so fresh databases match that app's.

use kit_db::Uuid;
use mod_auth::DefaultRole;

pub(crate) const SOURCE_ROLES: &[DefaultRole] = &[
    DefaultRole {
        id: Uuid::from_u128(0x01938000_0000_7000_8000_000000000003),
        name: "support",
        staff: true,
        perms: &[
            "admin.access",
            "tickets.view",
            "tickets.reply",
            "orders.view",
            "catalog.view",
            "training.view",
            "users.view",
        ],
        built_in: true,
    },
    DefaultRole {
        id: Uuid::from_u128(0x01938000_0000_7000_8000_000000000004),
        name: "hr_manager",
        staff: true,
        perms: &["admin.access", "hr.manage", "hr.reports", "training.view"],
        built_in: true,
    },
    DefaultRole {
        id: Uuid::from_u128(0x01938000_0000_7000_8000_000000000005),
        name: "reseller",
        staff: false,
        perms: &["reseller.access"],
        built_in: true,
    },
];

/// A fresh test database with the module and the source app's default roles.
pub(crate) async fn test_db() -> kit_db::testing::TestDb {
    let db = kit_db::testing::TestDb::new(&[&mod_auth::MIGRATIONS]).await;
    mod_auth::apply_default_roles(db.db(), SOURCE_ROLES)
        .await
        .expect("default roles");
    db
}
