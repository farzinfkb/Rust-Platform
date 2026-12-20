//! The baseline matches the migration history, apart from the source app's roles, which the app
//! now adds with `apply_default_roles`.

#[path = "support/source_roles.rs"]
mod source_roles;

#[tokio::test]
async fn baseline_matches_history_except_app_roles() {
    let d = kit_db::testing::baseline_diff(&mod_auth::MIGRATIONS, &[]).await;
    assert!(d.only_history.is_empty(), "{:#?}", d.only_history);
    assert!(d.only_baseline.is_empty(), "{:#?}", d.only_baseline);
    assert_eq!(d.rows, vec![("roles".to_owned(), 5, 2)]);
}

#[tokio::test]
async fn default_roles_restore_the_source_rows_and_never_change_existing_ones() {
    let db = source_roles::test_db().await;
    let q =
        "SELECT id::text || name || staff || all_perms || array_to_string(perms, ',') || built_in
               FROM auth.roles ORDER BY id";
    let rows: Vec<String> = kit_db::sqlx::query_scalar(q)
        .fetch_all(db.db().pool())
        .await
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            "01938000-0000-7000-8000-000000000001ownertruetruetrue",
            "01938000-0000-7000-8000-000000000002customerfalsefalsetrue",
            "01938000-0000-7000-8000-000000000003supporttruefalseadmin.access,tickets.view,tickets.reply,orders.view,catalog.view,training.view,users.viewtrue",
            "01938000-0000-7000-8000-000000000004hr_managertruefalseadmin.access,hr.manage,hr.reports,training.viewtrue",
            "01938000-0000-7000-8000-000000000005resellerfalsefalsereseller.accesstrue",
        ]
    );
    // The owner edits a default role and makes their own under another default's name.
    kit_db::sqlx::query("UPDATE auth.roles SET perms = '{admin.access}' WHERE name = 'support'")
        .execute(db.db().pool())
        .await
        .expect("edit");
    kit_db::sqlx::query("DELETE FROM auth.roles WHERE name = 'reseller'")
        .execute(db.db().pool())
        .await
        .expect("delete");
    kit_db::sqlx::query("INSERT INTO auth.roles (id, name, staff, perms) VALUES ('01938000-0000-7000-8000-0000000000aa', 'reseller', false, '{}')")
        .execute(db.db().pool()).await.expect("own");
    mod_auth::apply_default_roles(db.db(), source_roles::SOURCE_ROLES)
        .await
        .expect("again");
    let rows: Vec<String> = kit_db::sqlx::query_scalar(q)
        .fetch_all(db.db().pool())
        .await
        .expect("rows");
    assert_eq!(rows.len(), 5);
    assert!(rows[2].ends_with("supporttruefalseadmin.accesstrue"));
    assert_eq!(
        rows[4],
        "01938000-0000-7000-8000-0000000000aaresellerfalsefalsefalse"
    );
    db.cleanup().await;
}
