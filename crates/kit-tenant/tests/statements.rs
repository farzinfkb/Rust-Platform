//! The auditor's reading of single statements: what it reports, passes and is known to miss.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers: a failing test is the point"
)]

use kit_tenant::audit::{Unscoped, audit_statement};
use kit_tenant::{TableClass, TableEntry, TableRegistry};

const fn tenant(table: &'static str) -> TableEntry {
    TableEntry {
        schema: "app",
        table,
        class: TableClass::Tenant {
            scope_column: "scope_id",
        },
    }
}

const TABLES: &[TableEntry] = &[
    tenant("notes"),
    tenant("tags"),
    tenant("Odd \"Name"),
    TableEntry {
        schema: "app",
        table: "logs",
        class: TableClass::Tenant {
            scope_column: "owner",
        },
    },
    TableEntry {
        schema: "app",
        table: "users",
        class: TableClass::Global {
            tenant_readable_columns: &[],
        },
    },
];

fn found(sql: &str) -> Vec<(String, Unscoped)> {
    let registry = TableRegistry::new(&[TABLES]).unwrap();
    audit_statement(sql, &registry)
        .into_iter()
        .map(|v| (v.table, v.kind))
        .collect()
}

#[track_caller]
fn reported(statements: &[&str]) {
    for sql in statements {
        assert!(!found(sql).is_empty(), "should be reported: {sql}");
    }
}

#[track_caller]
fn passed(statements: &[&str]) {
    for sql in statements {
        assert_eq!(found(sql), [], "should pass: {sql}");
    }
}

#[test]
fn a_statement_without_a_condition_is_reported() {
    reported(&[
        "select id from notes where id = $1",
        "select id from app.notes",
        r#"select id from "app"."notes""#,
        "update notes set body = $1",
        "delete from notes",
        "insert into users (id) select id from notes",
        "select 1 from notes where scope_id is not null",
        "select 1 from notes n join tags t using (scope_id)",
        "select 1 from notes where other_scope_id = $1",
        r#"select 1 from "Odd ""Name" where id = $1"#,
    ]);
    let read = |table: &str| (table.to_owned(), Unscoped::Read);
    assert_eq!(
        found("select 1 from app.notes n, tags where n.id = tags.id"),
        [read("app.notes"), read("tags")]
    );
}

#[test]
fn every_form_of_a_condition_passes() {
    passed(&[
        "select 1 from notes where scope_id = $1",
        "SELECT 1 FROM NOTES WHERE SCOPE_ID=$1::uuid",
        "select 1 from notes where scope_id in ($1, $2)",
        "select 1 from notes where scope_id = any($1)",
        "select 1 from notes where scope_id = kit.current_scope()",
        "select 1 from notes as n where n.scope_id = $1",
        "select 1 from app.notes where app.notes.scope_id = $1",
        r#"select 1 from "notes" "n" where ("n"."scope_id" = $1 and "n"."id" = $2)"#,
        r#"select 1 from "Odd ""Name" where scope_id = $1"#,
        "update notes set body = $1 where scope_id = $2 returning id, scope_id",
        "delete from notes where scope_id = $1",
        "select 1 from notes n join tags t on t.id = n.id and t.scope_id = $1 where n.scope_id = $1",
        "select id from users where id in (select id from notes where scope_id = $1)",
        "select id from notes group by id, scope_id having scope_id = $1",
        "select 1 from logs where owner = $1",
    ]);
    reported(&["select 1 from logs where scope_id = $1"]);
}

#[test]
fn a_condition_must_compare_with_a_bound_value() {
    reported(&[
        "select 1 from notes where scope_id = scope_id",
        "select 1 from users u where (select count(*) from notes n where n.scope_id = u.scope_id) > 0",
        "select 1 from notes where scope_id = 'x'",
        "select 1 from notes where scope_id = E'\\'' and body = '$1'",
        "select 1 from notes where scope_id <> $1",
        "select 1 from notes where scope_id >= $1",
        "select 1 from notes where scope_id not in ($1)",
    ]);
}

#[test]
fn a_mention_or_an_assignment_is_no_condition() {
    reported(&[
        "select scope_id = $1 from notes",
        "select id, scope_id from notes where id = $1",
        "select id from notes order by scope_id = $1",
        "update notes set scope_id = $1 where id = $2",
        "update notes set body = $1, scope_id = $2 where id = $3",
        "update notes set mine = (scope_id = $1)",
        "update notes set body = $1 returning scope_id = $2",
        "select count(*) from notes having count(*) filter (where scope_id = $1) > 0",
    ]);
}

#[test]
fn a_negated_condition_does_not_count() {
    reported(&[
        "select 1 from notes where not scope_id = $1",
        "select 1 from notes where not (scope_id = $1)",
        "select 1 from notes n where id = $1 and not n.scope_id = any($2)",
        "select 1 from notes where not (id = $1 and (scope_id = $2))",
    ]);
    passed(&[
        "select 1 from notes where not (scope_id = $1) and scope_id = $1",
        "select 1 from notes where not (id = $1) and scope_id = $2",
        "select 1 from notes where id not in ($1, $2) and scope_id = $3",
        "select 1 from users where not exists (select 1 from notes where scope_id = $1)",
        "select 1 from users where not (exists (select 1 from notes where scope_id = $1))",
    ]);
}

#[test]
fn one_condition_covers_one_read_of_its_own_select() {
    reported(&[
        "select n.id from notes n join users u on u.id = n.id where u.scope_id = $1",
        "select n.id from notes n join tags t on t.id = n.id where n.scope_id = $1",
        "select id from users where scope_id = $1 and id in (select id from notes)",
        "select id from notes where id in (select id from users where scope_id = $1)",
        "select 1 from notes where scope_id = $1 and scope_id = $1 and id in (select id from notes)",
        "select 1 from notes a join notes b on a.id = b.id where a.scope_id = $1 and a.scope_id = $1",
        "select 1 from notes where scope_id = $1 and scope_id = $1 union select 1 from notes",
        "select 1 from notes where scope_id = $1; select 1 from notes",
    ]);
    passed(&[
        "select 1 from notes a join notes b on a.id = b.id where a.scope_id = $1 and b.scope_id = $1",
        "with n as (select id from notes where scope_id = $1) select id from notes where scope_id = $1",
        "select 1 from notes where scope_id = $1 union all select 1 from tags where scope_id = $1",
        "select 1 from notes where (id = $1 and (body = $2 or body = $3)) and scope_id = $4",
        "select 1 from notes where coalesce(body, $1) = $2 and scope_id = $3",
    ]);
}

#[test]
fn every_table_of_a_list_is_read() {
    reported(&[
        "select 1 from users, notes",
        "select 1 from users u, notes n, tags t where n.scope_id = $1",
        "select 1 from users u join users v on u.id = v.id, notes n",
        "select 1 from users u join users v using (id), notes n",
        "select 1 from generate_series(1, 2) g, notes n",
        "select 1 from (select 1, 2) s, notes n",
        "select 1 from (notes n join users u on u.id = n.id)",
        "select 1 from users u cross join lateral (select 1 from notes) n",
        "delete from users using notes where users.id = notes.id",
        "delete from users using users u, notes",
        "select id from only notes",
        "select id from only (notes)",
        "select id from only (app.notes)",
        "select id from notes* n",
        "update only app.notes set body = $1",
    ]);
    passed(&[
        "select 1 from users u, notes n where n.scope_id = $1",
        "select 1 from (notes n join users u on u.id = n.id) where n.scope_id = $1",
        "delete from users using notes n where users.id = n.id and n.scope_id = $1",
        "select id from only (notes) where scope_id = $1",
        "select n.id from notes* n where n.scope_id = $1",
    ]);
}

#[test]
fn other_commas_and_words_name_no_table() {
    passed(&[
        "select 1 from users order by id, notes",
        "select 1 from users group by id, notes",
        "select a is distinct from b, notes from users",
        "select extract(year from created_at), notes from users",
        r#"select "from", "notes" from "users""#,
        "update users set a = $1, notes = $2 from users u where u.id = users.id",
        "select notes from users for update",
        "select 1 from other.notes",
        "create table notes (id int)",
        "alter table notes add column x int",
        "select copy from users",
        "",
    ]);
}

#[test]
fn whole_table_reads_are_reported() {
    reported(&[
        "table notes",
        "select 1 union all table notes",
        "with n as (table notes) select 1",
        "copy notes to stdout",
        "copy app.notes (id, body) to stdout",
        "select 1; copy notes to stdout",
        "copy (select id from notes) to stdout",
    ]);
    passed(&[
        "copy notes (id) from stdin",
        "copy users to stdout",
        "copy (select id from notes where scope_id = $1) to stdout",
    ]);
}

#[test]
fn inserts_are_stamped_but_an_upsert_needs_a_condition() {
    passed(&[
        "insert into notes (body) values ($1)",
        "insert into notes (scope_id, body) values ($1, $2) returning id",
        "insert into notes (id) values ($1) on conflict do nothing",
        "insert into app.notes as n (id) values ($1) on conflict (id) do update set body = $2 where n.scope_id = $3",
        "insert into users (id) values ($1) on conflict (id) do update set name = $2",
        "insert into notes (body) select body from tags where scope_id = $1",
    ]);
    for sql in [
        "insert into notes (id) values ($1) on conflict (id) do update set body = $2",
        "insert into notes (id) values ($1) on conflict (id) do update set scope_id = excluded.scope_id",
        "insert into notes (id) values ($1) on conflict (id) where scope_id = $2 do update set body = $3",
    ] {
        assert_eq!(
            found(sql),
            [("notes".to_owned(), Unscoped::Upsert)],
            "{sql}"
        );
    }
}

#[test]
fn merge_needs_a_condition_on_its_target() {
    reported(&[
        "merge into notes n using users u on n.id = u.id when matched then update set body = $1, a = $2",
    ]);
    passed(&[
        "merge into notes n using users u on n.id = u.id and n.scope_id = $1 when matched then delete",
    ]);
}

#[test]
fn a_truncate_is_always_reported() {
    let truncated = |table: &str| (table.to_owned(), Unscoped::Truncate);
    for (sql, expected) in [
        ("truncate notes", vec![truncated("notes")]),
        (
            "TRUNCATE TABLE users, only app.notes restart identity",
            vec![truncated("app.notes")],
        ),
        ("truncate users cascade", vec![truncated("CASCADE")]),
        ("select 1; truncate tags; select 2", vec![truncated("tags")]),
        ("truncate users", vec![]),
    ] {
        assert_eq!(found(sql), expected, "{sql}");
    }
}

#[test]
fn strings_and_comments_are_not_read() {
    reported(&[
        "select id, 'where scope_id = $1' from notes",
        "select id from notes -- where scope_id = $1",
        "select id from notes /* where /* scope_id */ = $1 */",
        "select id from notes where body = $$ and scope_id = $1 $$",
        "select id from notes where body = $q$ and scope_id = $1 $q$",
        "select id from notes where body = $q$ and scope_id = $1",
    ]);
    passed(&[
        "select 1 from notes where body = ')' and scope_id = $1",
        "select 1 from notes where body = 'it''s (' and scope_id = $1",
        "select 1 from notes where body = E'it\\'s (' and scope_id = $1",
        "select 'from notes' from users -- from notes",
        "select 1 from users where a = $ or b = $x or c = $x y$",
    ]);
}

/// Safe statements that are reported all the same, and unsafe ones that pass. The documentation
/// lists them; a change here is a change of the contract.
#[test]
fn known_gaps() {
    passed(&[
        "select 1 from notes where scope_id = $1 or true",
        "select 1 from notes where (scope_id = $1) is false",
        "select 1 from notes n left join users u on n.scope_id = $1",
        "select 1 from a_view_of_notes",
    ]);
    reported(&[
        "select 1 from notes where $1 = scope_id",
        "select 1 from notes where scope_id in (select id from users)",
        "select 1 from notes n join tags t on t.scope_id = n.scope_id where n.scope_id = $1",
        "with notes as (select 1) select 1 from notes",
    ]);
}

#[test]
fn a_table_command_is_read_wherever_it_stands() {
    reported(&[
        "INSERT INTO users TABLE notes",
        "CREATE TABLE copy AS TABLE notes",
        "EXPLAIN TABLE notes",
        "EXPLAIN ANALYZE TABLE app.notes",
        "SELECT kind AS table FROM app.notes WHERE id = $1",
    ]);
    passed(&[
        "CREATE TABLE notes (id int)",
        "ALTER TABLE notes ADD body text",
        "DROP TABLE notes",
        "LOCK TABLE notes",
        "CREATE PUBLICATION p FOR TABLE notes",
        "ALTER PUBLICATION p SET TABLE notes",
        "COMMENT ON TABLE notes IS 'x'",
    ]);
}

#[test]
fn a_merge_on_unmatched_rows_needs_a_condition_there() {
    reported(&[
        "MERGE INTO notes n USING users u ON n.id = u.id AND n.scope_id = $1
         WHEN NOT MATCHED BY SOURCE THEN DELETE",
    ]);
    passed(&[
        "MERGE INTO notes n USING users u ON n.id = u.id AND n.scope_id = $1
         WHEN NOT MATCHED BY SOURCE AND n.scope_id = $1 THEN DELETE",
        "MERGE INTO notes n USING users u ON n.id = u.id AND n.scope_id = $1
         WHEN NOT MATCHED BY TARGET THEN INSERT (id) VALUES (u.id)",
    ]);
}
