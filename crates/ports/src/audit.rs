//! Read-only audit trail contract (decisions §80). Every module that keeps an audit table
//! implements [`AuditSource`] over its own schema; `mod-audit` merges the answers by time.
//!
//! A source never returns a secret or personal data: the summary is built by the helpers in
//! [`summary`] from an allow-list of keys and from values that look like identifiers, numbers or
//! short codes. Free text (reasons, notes, names, addresses, message bodies) never gets through.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::{PgConnection, PortError, Uuid};

/// One audit row in the shared shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// The module the row came from (`orders`, `auth`, ...).
    pub source: &'static str,
    /// The row's own id; with `at` it is the stable ordering key.
    pub id: Uuid,
    /// The staff member (or customer, or system when absent) who acted.
    pub actor_id: Option<Uuid>,
    /// Namespaced action, e.g. `orders.transition`, `auth.user.block`.
    pub action: String,
    /// What it was done to: `order`, `user`, `ticket`, ...
    pub object_kind: String,
    pub object_id: Option<Uuid>,
    pub at: DateTime<Utc>,
    /// Masked, one line, no PII or secrets.
    pub summary: String,
}

/// What a caller may filter by. Every field narrows; `None` means any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditFilter {
    /// Inclusive.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive.
    pub to: Option<DateTime<Utc>>,
    pub actor: Option<Uuid>,
    /// Matches actions that start with this text (`orders.`, `auth.user.`).
    pub action_prefix: Option<String>,
    pub object_kind: Option<String>,
    pub object_id: Option<Uuid>,
}

/// Position in the newest-first order: the next page holds rows strictly older than
/// `(at, id)` in the order (time, then id), both descending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditCursor {
    pub at: DateTime<Utc>,
    pub id: Uuid,
}

#[async_trait]
pub trait AuditSource: Send + Sync {
    /// Short stable module name used by the `source` filter.
    fn source(&self) -> &'static str;

    /// Up to `limit` rows of this module's own audit tables that match `filter` and come after
    /// `after`, newest first (time, then id, descending).
    async fn entries(
        &self,
        conn: &mut PgConnection,
        filter: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError>;

    /// The module's SELECTs, when it is built from [`SqlSource`]s. The default `actors` and
    /// `object_kinds` read them, so a module only has to return its constant here.
    fn sql_sources(&self) -> &'static [SqlSource] {
        &[]
    }

    /// Up to `limit` distinct users who appear as the actor of this module's rows (no order).
    async fn actors(&self, conn: &mut PgConnection, limit: i64) -> Result<Vec<Uuid>, PortError> {
        actors_all(self.sql_sources(), conn, limit).await
    }

    /// Every `object_kind` this module's rows can carry (static, sorted, distinct).
    fn object_kinds(&self) -> Vec<&'static str> {
        kinds_all(self.sql_sources())
    }
}

/// A source described by one SELECT over the module's own tables, in the fixed column shape
/// `id, at, actor, action, object_kind, object_id, meta` (a `jsonb` the summarizer reads).
/// `inner_sql` is a constant written by the module (never user text); filters are bound.
pub struct SqlSource {
    pub source: &'static str,
    pub inner_sql: &'static str,
    /// Builds the masked summary from the (namespaced) action and the `meta` column.
    pub summarize: fn(&str, &Value) -> String,
    /// Every `object_kind` the SELECT can produce (a test checks the SQL literals are listed).
    pub kinds: &'static [&'static str],
}

type RawRow = (
    Uuid,
    DateTime<Utc>,
    Option<Uuid>,
    String,
    String,
    Option<Uuid>,
    Value,
);

impl SqlSource {
    /// The distinct non-null actors of the SELECT, at most `limit`.
    pub async fn actors(
        &self,
        conn: &mut PgConnection,
        limit: i64,
    ) -> Result<Vec<Uuid>, PortError> {
        let sql = format!(
            "SELECT DISTINCT actor FROM ({}) t WHERE actor IS NOT NULL LIMIT $1",
            self.inner_sql
        );
        let rows: Vec<(Uuid,)> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(sql))
            .bind(limit.clamp(1, 1000))
            .fetch_all(&mut *conn)
            .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    /// Rows per actor with `from <= at < to` (users only; system rows have no actor), optionally
    /// for one actor. Counts only; the summary is never built.
    pub async fn counts_by_actor(
        &self,
        conn: &mut PgConnection,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        actor: Option<Uuid>,
    ) -> Result<Vec<(Uuid, i64)>, PortError> {
        let sql = format!(
            "SELECT actor, count(*) FROM ({}) t
              WHERE actor IS NOT NULL AND at >= $1 AND at < $2 AND ($3::uuid IS NULL OR actor = $3)
              GROUP BY actor",
            self.inner_sql
        );
        let rows: Vec<(Uuid, i64)> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(sql))
            .bind(from)
            .bind(to)
            .bind(actor)
            .fetch_all(&mut *conn)
            .await?;
        Ok(rows)
    }

    /// The `object_kind` string literals written in `inner_sql` (`'order' AS object_kind`, and
    /// the branches of a `CASE ... END AS object_kind`). A kind that comes from a column is not
    /// found here; it has to be listed in `kinds` by hand.
    pub fn literal_kinds(&self) -> Vec<String> {
        let Some(end) = self.inner_sql.find(" AS object_kind") else {
            return Vec::new();
        };
        let head = &self.inner_sql[..end];
        // The expression starts after the previous top-level `, ` of the select list; for a
        // CASE it starts at the last `CASE`.
        let expr = match head.rfind("CASE ") {
            Some(i) => &head[i..],
            None => &head[head.rfind(", ").map_or(0, |i| i + 2)..],
        };
        let mut out = Vec::new();
        let mut rest = expr;
        while let Some(a) = rest.find('\'') {
            let after = &rest[a + 1..];
            let Some(b) = after.find('\'') else { break };
            out.push(after[..b].to_owned());
            rest = &after[b + 1..];
        }
        out
    }

    /// Runs the filters, the cursor and the limit around `inner_sql`.
    pub async fn run(
        &self,
        conn: &mut PgConnection,
        filter: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        let sql = format!(
            "SELECT id, at, actor, action, object_kind, object_id, meta FROM ({}) t
              WHERE ($1::timestamptz IS NULL OR at >= $1)
                AND ($2::timestamptz IS NULL OR at < $2)
                AND ($3::uuid IS NULL OR actor = $3)
                AND ($4::text IS NULL OR starts_with(action, $4))
                AND ($5::text IS NULL OR object_kind = $5)
                AND ($6::uuid IS NULL OR object_id = $6)
                AND ($7::timestamptz IS NULL OR (at, id) < ($7, $8::uuid))
              ORDER BY at DESC, id DESC LIMIT $9",
            self.inner_sql
        );
        let rows: Vec<RawRow> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(sql))
            .bind(filter.from)
            .bind(filter.to)
            .bind(filter.actor)
            .bind(filter.action_prefix.as_deref())
            .bind(filter.object_kind.as_deref())
            .bind(filter.object_id)
            .bind(after.map(|c| c.at))
            .bind(after.map(|c| c.id))
            .bind(limit.clamp(1, 1000))
            .fetch_all(&mut *conn)
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, at, actor_id, action, object_kind, object_id, meta)| AuditEntry {
                    source: self.source,
                    id,
                    actor_id,
                    summary: (self.summarize)(&action, &meta),
                    action,
                    object_kind,
                    object_id,
                    at,
                },
            )
            .collect())
    }
}

/// Runs several [`SqlSource`]s of one module and merges them newest first (time, then id,
/// descending), at most `limit` rows.
pub async fn run_all(
    sources: &[SqlSource],
    conn: &mut PgConnection,
    filter: &AuditFilter,
    after: Option<&AuditCursor>,
    limit: i64,
) -> Result<Vec<AuditEntry>, PortError> {
    let mut all = Vec::new();
    for s in sources {
        all.extend(s.run(&mut *conn, filter, after, limit).await?);
    }
    all.sort_by_key(|a| std::cmp::Reverse((a.at, a.id)));
    all.truncate(usize::try_from(limit.max(0)).unwrap_or(0));
    Ok(all)
}

/// The distinct actors of several [`SqlSource`]s, at most `limit`.
pub async fn actors_all(
    sources: &[SqlSource],
    conn: &mut PgConnection,
    limit: i64,
) -> Result<Vec<Uuid>, PortError> {
    let mut all = Vec::new();
    for s in sources {
        all.extend(s.actors(&mut *conn, limit).await?);
    }
    all.sort_unstable();
    all.dedup();
    all.truncate(usize::try_from(limit.max(0)).unwrap_or(0));
    Ok(all)
}

/// The declared object kinds of several [`SqlSource`]s, sorted and distinct.
pub fn kinds_all(sources: &[SqlSource]) -> Vec<&'static str> {
    let mut k: Vec<&'static str> = sources
        .iter()
        .flat_map(|s| s.kinds.iter().copied())
        .collect();
    k.sort_unstable();
    k.dedup();
    k
}

/// Helpers that build masked summaries.
pub mod summary {
    use serde_json::Value;

    /// Key-name parts that are never shown, even if a module lists them by mistake.
    const DENIED_PARTS: &[&str] = &[
        "secret", "password", "passwd", "token", "card", "cvv", "phone", "email", "mobile", "iban",
        "sheba", "otp", "reason", "note", "body", "subject", "text", "address", "pan", "national",
        "message",
    ];

    const MAX_ITEMS: usize = 10;

    fn key_denied(key: &str) -> bool {
        key.split(['_', '.', '-'])
            .any(|p| DENIED_PARTS.contains(&p.to_ascii_lowercase().as_str()))
    }

    /// An identifier, a short code, a status, a field or permission name or a uuid: nothing that
    /// can be a name, an address, a phone or card number, a key or a hash.
    pub fn safe_token(s: &str) -> bool {
        if crate::Uuid::parse_str(s).is_ok() {
            return true;
        }
        if s.is_empty() || s.chars().count() > 48 {
            return false;
        }
        if !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        {
            return false;
        }
        // Long digit runs are phone, card or national numbers.
        let mut run = 0;
        for c in s.chars() {
            if c.is_ascii_digit() {
                run += 1;
                if run >= 7 {
                    return false;
                }
            } else {
                run = 0;
            }
        }
        // Long hex strings are keys, hashes or transaction ids.
        !(s.len() >= 24 && s.chars().all(|c| c.is_ascii_hexdigit()))
    }

    fn scalar(v: &Value) -> Option<String> {
        match v {
            Value::Bool(b) => Some(b.to_string()),
            Value::Number(n) => Some(n.to_string()),
            Value::String(s) if safe_token(s) => Some(s.clone()),
            Value::Null => Some("none".to_owned()),
            _ => None,
        }
    }

    fn render(v: &Value) -> Option<String> {
        if let Some(s) = scalar(v) {
            return Some(s);
        }
        match v {
            Value::Array(a) => {
                let items: Vec<String> = a.iter().filter_map(scalar).take(MAX_ITEMS).collect();
                if items.is_empty() {
                    return None;
                }
                let more = a.len().saturating_sub(items.len());
                let mut s = items.join("|");
                if more > 0 {
                    s.push_str(&format!("+{more}"));
                }
                Some(s)
            }
            // `{"from": x, "to": y}` pairs.
            Value::Object(o) if o.len() == 2 => {
                let (f, t) = (o.get("from")?, o.get("to")?);
                Some(format!("{}>{}", scalar(f)?, scalar(t)?))
            }
            _ => None,
        }
    }

    /// `key=value` pairs for the listed keys of `meta`, in the listed order. Values that are not
    /// safe tokens, numbers, booleans or short arrays of those are left out.
    pub fn facts(meta: &Value, allow: &[&str]) -> String {
        let Some(o) = meta.as_object() else {
            return String::new();
        };
        allow
            .iter()
            .filter(|k| !key_denied(k))
            .filter_map(|k| Some(format!("{k}={}", render(o.get(*k)?)?)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `changed=a,b` listing the keys (one level deep, `group.key`) whose value differs between
    /// two JSON objects. Key names only, never values.
    pub fn changed_keys(before: &Value, after: &Value) -> String {
        let mut keys: Vec<String> = Vec::new();
        collect(before, after, "", 0, &mut keys);
        keys.retain(|k| safe_token(k));
        keys.sort();
        keys.dedup();
        if keys.is_empty() {
            return String::new();
        }
        let more = keys.len().saturating_sub(MAX_ITEMS * 2);
        keys.truncate(MAX_ITEMS * 2);
        let mut s = format!("changed={}", keys.join(","));
        if more > 0 {
            s.push_str(&format!("+{more}"));
        }
        s
    }

    fn collect(a: &Value, b: &Value, prefix: &str, depth: usize, out: &mut Vec<String>) {
        let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
            return;
        };
        let names: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        for k in names {
            let (x, y) = (a.get(k), b.get(k));
            if x == y {
                continue;
            }
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            match (x, y) {
                (Some(x @ Value::Object(_)), Some(y @ Value::Object(_))) if depth < 1 => {
                    collect(x, y, &path, depth + 1, out);
                }
                _ => out.push(path),
            }
        }
    }

    /// Joins non-empty parts with a space.
    pub fn join(parts: &[String]) -> String {
        parts
            .iter()
            .filter(|p| !p.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn tokens() {
            assert!(safe_token("in_progress"));
            assert!(safe_token("orders.view"));
            assert!(!safe_token("a@b.com"));
            assert!(!safe_token("09121234567"));
            assert!(!safe_token("6037997312345678"));
            assert!(!safe_token("Ali Rezaei"));
            assert!(!safe_token(&"ab".repeat(20)));
            assert!(safe_token("0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10"));
        }

        #[test]
        fn facts_allow_list_and_denied_keys() {
            let m = json!({"from": "active", "to": "blocked", "reason": "hunter2", "note": "x",
                           "keys": ["email", "password"], "amount": 5, "x": "y"});
            assert_eq!(
                facts(&m, &["from", "to", "reason", "keys", "amount", "missing"]),
                "from=active to=blocked keys=email|password amount=5"
            );
            assert_eq!(
                facts(
                    &json!({"email_to": "a@b.c", "ok": "yes"}),
                    &["email_to", "ok"]
                ),
                "ok=yes"
            );
        }

        #[test]
        fn changed_names_only() {
            let a = json!({"brand": {"name": "Old", "logo": "l"}, "same": 1, "phone": "0912"});
            let b = json!({"brand": {"name": "New", "logo": "l"}, "same": 1, "phone": "0913"});
            assert_eq!(changed_keys(&a, &b), "changed=brand.name,phone");
        }
    }
}
