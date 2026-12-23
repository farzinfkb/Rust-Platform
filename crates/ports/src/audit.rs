//! Read-only audit trail contract. Every module that keeps an audit table
//! implements [`AuditSource`] over its own schema; `mod-audit` merges the answers by time.
//!
//! A source never returns a secret or personal data: the summary is built by the helpers in
//! [`summary`] from an allow-list of keys and from values that look like identifiers, numbers or
//! short codes. Text of several words, addresses, phone and card numbers never get through; one
//! word does, and it could be somebody's name, so a source must not allow-list a key that holds one.
//!
//! Every table behind a [`SqlSource`] needs two indexes: `(at DESC, id DESC)` for the merged list
//! and `(actor, at DESC, id DESC)` for the actor filter and [`SqlSource::actors`]. The other filters
//! have no index of their own: they walk one of these two (see [`AuditFilter::action_prefix`]).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::sqlx::{Postgres, QueryBuilder};
use serde_json::Value;

use crate::{PgConnection, PortError, Uuid};

/// Most rows one [`AuditSource::entries`] call returns, whatever `limit` asks for.
pub const MAX_ENTRIES: i64 = 1000;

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
    /// Id of the object, when the row names one.
    pub object_id: Option<Uuid>,
    /// When the action happened.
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
    /// Only rows by this user.
    pub actor: Option<Uuid>,
    /// Matches actions that start with this text (`orders.`, `auth.user.`).
    ///
    /// Checked row by row while walking the rows by time until the page is full: a prefix that few
    /// rows have, or none, reads every row between `from` and `to`. Give a range, or an `actor`,
    /// with it when the trail is long. The same holds for `object_kind` and `object_id`.
    pub action_prefix: Option<String>,
    /// Only rows with exactly this [`AuditEntry::object_kind`].
    pub object_kind: Option<String>,
    /// Only rows about this object.
    pub object_id: Option<Uuid>,
}

/// Position in the newest-first order: the next page holds rows strictly older than
/// `(at, id)` in the order (time, then id), both descending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditCursor {
    /// [`AuditEntry::at`] of the last row already returned.
    pub at: DateTime<Utc>,
    /// [`AuditEntry::id`] of the last row already returned.
    pub id: Uuid,
}

/// One module's audit rows, served from its own schema.
#[async_trait]
pub trait AuditSource: Send + Sync {
    /// Short stable module name used by the `source` filter.
    fn source(&self) -> &'static str;

    /// Up to `limit` rows of this module's own audit tables that match `filter` and come after
    /// `after`, newest first (time, then id, descending). A larger `limit` than [`MAX_ENTRIES`] may
    /// be cut to it.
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
    /// The [`AuditEntry::source`] stamped on every row of this SELECT.
    pub source: &'static str,
    /// The SELECT, without filters, ordering or limit.
    pub inner_sql: &'static str,
    /// Builds the masked summary from the (namespaced) action and the `meta` column.
    pub summarize: fn(&str, &Value) -> String,
    /// Every `object_kind` the SELECT can produce. A test of the module should compare it with
    /// [`SqlSource::literal_kinds`].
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
    /// The distinct non-null actors of the SELECT, at most `limit`, in id order.
    ///
    /// Steps from one actor to the next instead of reading every row, so the cost follows the number
    /// of actors. Without an index that starts with the actor column each step scans the table.
    pub async fn actors(
        &self,
        conn: &mut PgConnection,
        limit: i64,
    ) -> Result<Vec<Uuid>, PortError> {
        let sql = format!(
            "WITH RECURSIVE step (actor) AS (
                 (SELECT t.actor FROM ({inner}) t
                   WHERE t.actor IS NOT NULL ORDER BY t.actor LIMIT 1)
                 UNION ALL
                 SELECT (SELECT t.actor FROM ({inner}) t
                          WHERE t.actor > step.actor ORDER BY t.actor LIMIT 1)
                   FROM step WHERE step.actor IS NOT NULL
             )
             SELECT actor FROM step WHERE actor IS NOT NULL LIMIT $1",
            inner = self.inner_sql
        );
        let rows: Vec<(Uuid,)> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(sql))
            .bind(limit.clamp(1, MAX_ENTRIES))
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
        let mut q = QueryBuilder::<Postgres>::new("SELECT actor, count(*) FROM (");
        q.push(self.inner_sql)
            .push(") t WHERE actor IS NOT NULL AND at >= ")
            .push_bind(from)
            .push(" AND at < ")
            .push_bind(to);
        if let Some(v) = actor {
            q.push(" AND actor = ").push_bind(v);
        }
        q.push(" GROUP BY actor");
        Ok(q.build_query_as().fetch_all(&mut *conn).await?)
    }

    /// The `object_kind` string literals written in `inner_sql`: `'order' AS object_kind`, and what the
    /// branches of a `CASE ... END AS object_kind` give (not what they compare with). A kind that comes
    /// from a column is not found here; it has to be listed in `kinds` by hand.
    pub fn literal_kinds(&self) -> Vec<String> {
        let Some(end) = self.inner_sql.find(" AS object_kind") else {
            return Vec::new();
        };
        let head = &self.inner_sql[..end];
        let bare = |w: &str| w.trim_matches(['(', ')']).to_ascii_uppercase();
        let words: Vec<&str> = head.split_whitespace().collect();
        if words.last().is_none_or(|w| bare(w) != "END") {
            // The expression starts after the previous `, ` of the select list.
            let expr = &head[head.rfind(", ").map_or(0, |i| i + 2)..];
            return expr
                .split('\'')
                .skip(1)
                .step_by(2)
                .map(Into::into)
                .collect();
        }
        // Back to the CASE of this END: there may be others inside it and in the columns before.
        let mut depth = 0;
        let start = words.iter().rposition(|w| {
            match bare(w).as_str() {
                "END" => depth += 1,
                "CASE" => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let expr = words[start.unwrap_or(0)..].join(" ");
        let parts: Vec<&str> = expr.split('\'').collect();
        let gives = |code: &str| {
            let word = code.split_whitespace().last().map(bare);
            matches!(word.as_deref(), Some("THEN" | "ELSE"))
        };
        parts
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|p| gives(p[0]))
            .map(|p| p[1].to_owned())
            .collect()
    }

    /// Runs the filters, the cursor and the limit around `inner_sql`.
    pub async fn run(
        &self,
        conn: &mut PgConnection,
        filter: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        // Only the filters in use reach the SQL, so the planner can pick the matching index.
        let mut q = QueryBuilder::<Postgres>::new(
            "SELECT id, at, actor, action, object_kind, object_id, meta FROM (",
        );
        q.push(self.inner_sql).push(") t WHERE true");
        if let Some(v) = filter.from {
            q.push(" AND at >= ").push_bind(v);
        }
        if let Some(v) = filter.to {
            q.push(" AND at < ").push_bind(v);
        }
        if let Some(v) = filter.actor {
            q.push(" AND actor = ").push_bind(v);
        }
        if let Some(v) = filter.action_prefix.as_deref() {
            q.push(" AND starts_with(action, ").push_bind(v).push(")");
        }
        if let Some(v) = filter.object_kind.as_deref() {
            q.push(" AND object_kind = ").push_bind(v);
        }
        if let Some(v) = filter.object_id {
            q.push(" AND object_id = ").push_bind(v);
        }
        if let Some(c) = after {
            q.push(" AND (at, id) < (")
                .push_bind(c.at)
                .push(", ")
                .push_bind(c.id)
                .push(")");
        }
        q.push(" ORDER BY at DESC, id DESC LIMIT ")
            .push_bind(limit.clamp(1, MAX_ENTRIES));
        let rows: Vec<RawRow> = q.build_query_as().fetch_all(&mut *conn).await?;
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
/// descending), at most `limit` rows and never more than [`MAX_ENTRIES`].
pub async fn run_all(
    sources: &[SqlSource],
    conn: &mut PgConnection,
    filter: &AuditFilter,
    after: Option<&AuditCursor>,
    limit: i64,
) -> Result<Vec<AuditEntry>, PortError> {
    // Each source stops at the maximum. A longer merged list would go on with older rows of one source
    // past the point where another was cut, and a cursor taken from it would skip the rest.
    let limit = limit.min(MAX_ENTRIES);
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
    use chrono::{DateTime, Datelike as _, NaiveDate};
    use serde_json::Value;

    /// Key-name parts that are never shown, even if a module lists them by mistake. Singular: a
    /// plural counts as the same word.
    const DENIED_PARTS: &[&str] = &[
        "secret", "password", "passwd", "token", "card", "cvv", "phone", "email", "mobile", "iban",
        "sheba", "otp", "reason", "note", "body", "subject", "text", "address", "pan", "national",
        "message",
    ];

    /// Key-name parts of quantities: their numbers may be as long as they are.
    const QUANTITY_PARTS: &[&str] = &[
        "amount", "amounts", "balance", "bytes", "count", "fee", "irr", "limit", "micro", "minor",
        "price", "rial", "rials", "size", "sum", "total",
    ];

    /// Digits from which a text is taken for a phone, card or national number.
    const LONG_TEXT_DIGITS: usize = 7;
    /// The same for a JSON number: a mobile number without its leading zero has ten.
    const LONG_NUMBER_DIGITS: usize = 10;
    const MAX_TOKEN_CHARS: usize = 48;
    /// An unbroken run of this many letters and digits can be a key.
    const KEY_CHARS: usize = 24;
    const MAX_ITEMS: usize = 10;

    /// The words of a key in lower case, without trailing digits: `access_token`, `accessToken`,
    /// `APIToken2`.
    fn words(key: &str) -> Vec<String> {
        let chars: Vec<char> = key.chars().collect();
        let mut words = vec![String::new()];
        for (i, &c) in chars.iter().enumerate() {
            let after_lower = i > 0 && !chars[i - 1].is_ascii_uppercase();
            let before_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if !c.is_ascii_alphanumeric() || c.is_ascii_uppercase() && (after_lower || before_lower)
            {
                words.push(String::new());
            }
            if let Some(word) = words.last_mut()
                && c.is_ascii_alphanumeric()
            {
                word.push(c.to_ascii_lowercase());
            }
        }
        for word in &mut words {
            word.truncate(word.trim_end_matches(|c: char| c.is_ascii_digit()).len());
        }
        words
    }

    /// Whether the key names something that is never shown.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Denied {
        No,
        /// Only by a plural (`tokens`, `prompt_tokens`): a lone number under it is a count.
        Plural,
        Yes,
    }

    fn denied(words: &[String]) -> Denied {
        let is = |w: &str| DENIED_PARTS.contains(&w);
        let plural = |w: &str| {
            w.strip_suffix("ies").is_some_and(|s| is(&format!("{s}y")))
                || w.strip_suffix("es").is_some_and(is)
                || w.strip_suffix('s').is_some_and(is)
        };
        if words.iter().any(|w| is(w)) {
            Denied::Yes
        } else if words.iter().any(|w| plural(w)) {
            Denied::Plural
        } else {
            Denied::No
        }
    }

    /// A number, or a change from one number to another.
    fn is_count(v: &Value) -> bool {
        match v {
            Value::Number(_) => true,
            Value::Object(o) => {
                o.len() == 2
                    && ["from", "to"]
                        .iter()
                        .all(|k| o.get(*k).is_some_and(Value::is_number))
            }
            _ => false,
        }
    }

    /// `2026-12-22` or an RFC 3339 time, in a year a phone number cannot be read as.
    fn is_date(s: &str) -> bool {
        let year = if s.len() == 10 {
            NaiveDate::parse_from_str(s, "%Y-%m-%d").map(|d| d.year())
        } else {
            DateTime::parse_from_rfc3339(s).map(|d| d.year())
        };
        year.is_ok_and(|y| (1900..2200).contains(&y))
    }

    fn is_hex(s: &str) -> bool {
        s.chars().all(|c| c.is_ascii_hexdigit())
    }

    /// Two or more of upper case, lower case and digits.
    fn is_mixed(s: &str) -> bool {
        let has = |f: fn(&char) -> bool| u8::from(s.chars().any(|c| f(&c)));
        has(char::is_ascii_uppercase) + has(char::is_ascii_lowercase) + has(char::is_ascii_digit)
            >= 2
    }

    /// Whether `s` has the shape of an identifier, a short code, a status, a field or permission
    /// name, a date or a uuid. Text with spaces or non-Latin letters, an address, a phone or card
    /// number (with or without separators), a hexadecimal key or hash, and an unbroken run of 24 or
    /// more letters and digits that mixes upper case, lower case or digits (a base62 key) do not
    /// pass. A key made of short parts still can: never use it on a field that may hold a secret.
    ///
    /// A single Latin word passes even when it is a person's name (`Ali` looks like `Gold`): never
    /// use it on a field that may hold one.
    pub fn safe_token(s: &str) -> bool {
        // The hyphenated form only: without hyphens a uuid looks like any 128-bit key or hash.
        if s.len() == 36 && crate::Uuid::parse_str(s).is_ok() {
            return true;
        }
        if s.is_empty() || s.chars().count() > MAX_TOKEN_CHARS {
            return false;
        }
        if !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        {
            return false;
        }
        // Counted across separators: `0912-123-4567` is as much a phone number as `09121234567`.
        let digits = s.chars().filter(char::is_ascii_digit).count();
        if digits >= LONG_TEXT_DIGITS && !is_date(s) {
            return false;
        }
        // Long hex strings are keys, hashes or transaction ids; long mixed ones are keys.
        !s.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|run| run.len() >= KEY_CHARS && (is_hex(run) || is_mixed(run)))
    }

    /// The number as text, unless it is long enough for a phone or card number and its key does not
    /// say that it is a quantity.
    fn number(n: &serde_json::Number, quantity: bool) -> Option<String> {
        let text = n.to_string();
        let whole = text.split('.').next().unwrap_or_default();
        let digits = whole.chars().filter(char::is_ascii_digit).count();
        (quantity || digits < LONG_NUMBER_DIGITS).then_some(text)
    }

    fn scalar(v: &Value, quantity: bool) -> Option<String> {
        match v {
            Value::Bool(b) => Some(b.to_string()),
            Value::Number(n) => number(n, quantity),
            Value::String(s) if safe_token(s) => Some(s.clone()),
            Value::Null => Some("none".to_owned()),
            _ => None,
        }
    }

    fn render(v: &Value, quantity: bool) -> Option<String> {
        if let Some(s) = scalar(v, quantity) {
            return Some(s);
        }
        match v {
            Value::Array(a) => {
                let items: Vec<String> = a
                    .iter()
                    .filter_map(|x| scalar(x, quantity))
                    .take(MAX_ITEMS)
                    .collect();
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
                Some(format!("{}>{}", scalar(f, quantity)?, scalar(t, quantity)?))
            }
            _ => None,
        }
    }

    /// `key=value` pairs for the listed keys of `meta`, in the listed order. Values that are not
    /// safe tokens, numbers, booleans or short arrays of those are left out. So are whole numbers of
    /// ten digits or more (a phone or card number), unless the key names a quantity (`amount`,
    /// `price`, `limit`, `total`, `count`, `rials`, `micro`, ...).
    ///
    /// A listed key that names a secret, contact data or free text (`token`, `email`, `reason`, ...) is
    /// left out all the same, however it is written: `access_token`, `accessToken`, `tokens`. Under a
    /// plural a lone number is a count and stays: `prompt_tokens=812`.
    pub fn facts(meta: &Value, allow: &[&str]) -> String {
        let Some(o) = meta.as_object() else {
            return String::new();
        };
        allow
            .iter()
            .filter_map(|k| {
                let value = o.get(*k)?;
                let words = words(k);
                match denied(&words) {
                    Denied::Yes => return None,
                    Denied::Plural if !is_count(value) => return None,
                    Denied::Plural | Denied::No => {}
                }
                let quantity = words.iter().any(|w| QUANTITY_PARTS.contains(&w.as_str()));
                let v = render(value, quantity)?;
                Some(format!("{k}={v}"))
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `changed=a,b` listing the keys (one level deep, `group.key`) whose value differs between
    /// two JSON objects. Key names only, never values.
    pub fn changed_keys(before: &Value, after: &Value) -> String {
        let mut keys: Vec<String> = Vec::new();
        collect(before, after, "", 0, &mut keys);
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
            // Each name on its own: a nested uuid key has more digits than a plain path may.
            if x == y || !safe_token(k) {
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
            assert!(!safe_token("5f4dcc3b5aa765d61d8327deb882cf99"));
            assert!(safe_token("0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10"));
            assert!(safe_token("Gold"));
            for key in [
                "AbCdEfGhIjKlMnOpQrStUvWxYzabcdef",
                "sk_test-AbCdEfGhIjKlMnOpQrStUvWx",
                "k3jd9fmqpwxzrtbvnhsgyLcd",
            ] {
                assert!(!safe_token(key), "{key}");
            }
            assert!(safe_token("telecommunicationsprovider"));
            assert!(safe_token("orders.paymentConfirmationSent"));
        }

        #[test]
        fn separators_do_not_hide_a_phone_or_card_number() {
            for bad in [
                "0912-123-4567",
                "0912.123.4567",
                "98-912-1234567",
                "0912-12-34",
                "6037-9973-1234-5678",
                "6037_9973_1234_5678",
                "card:6037:9973:1234:5678",
            ] {
                assert!(!safe_token(bad), "{bad}");
            }
            for ok in [
                "v0.2.15",
                "10.0.0.1",
                "2026-12-22",
                "2026-12-22T09:30:00Z",
                "2026-12-22T09:30:00.123456Z",
            ] {
                assert!(safe_token(ok), "{ok}");
            }
        }

        #[test]
        fn long_numbers_need_a_key_that_names_a_quantity() {
            let m = json!({"from": 9_121_234_567_i64, "to": 989_121_234_567_i64,
                           "ref": 6_037_997_312_345_678_i64, "ids": [9_121_234_567_i64, 3],
                           "old": 450_000_000, "version": 12, "confidence": 0.870_000_004_768,
                           "amount": 12_500_000_000_i64, "new_limit": {"from": 0, "to": 10_000_000_000_i64}});
            assert_eq!(
                facts(
                    &m,
                    &[
                        "from",
                        "to",
                        "ref",
                        "ids",
                        "old",
                        "version",
                        "confidence",
                        "amount",
                        "new_limit"
                    ]
                ),
                "ids=3+1 old=450000000 version=12 confidence=0.870000004768 \
                 amount=12500000000 new_limit=0>10000000000"
            );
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
        fn denied_words_are_found_however_the_key_is_written() {
            for key in [
                "token",
                "token_id",
                "tokenId",
                "accessToken",
                "access-token",
                "APIToken",
                "token2",
                "tokens",
                "accessTokens",
                "ACCESS_TOKENS",
                "addresses",
                "emailTo",
                "customerPhones",
                "bodies",
                "passwordHash",
            ] {
                assert_eq!(facts(&json!({key: "abc"}), &[key]), "", "{key}");
                assert_eq!(facts(&json!({key: ["abc", 12]}), &[key]), "", "{key}");
            }
            // Words that only contain a denied one.
            for key in [
                "company",
                "discarded",
                "expand",
                "noted_by",
                "context",
                "kyc_level",
            ] {
                assert_eq!(
                    facts(&json!({key: "abc"}), &[key]),
                    format!("{key}=abc"),
                    "{key}"
                );
            }
        }

        #[test]
        fn a_number_under_a_plural_is_a_count() {
            let m = json!({"prompt_tokens": 812, "maxTokens": {"from": 100, "to": 200},
                           "messages": 3, "tokens": "abc", "token": 5, "phones": 9_121_234_567_i64,
                           "cards": {"from": "abc", "to": 1}});
            assert_eq!(
                facts(
                    &m,
                    &[
                        "prompt_tokens",
                        "maxTokens",
                        "messages",
                        "tokens",
                        "token",
                        "phones",
                        "cards"
                    ]
                ),
                "prompt_tokens=812 maxTokens=100>200 messages=3"
            );
        }

        #[test]
        fn changed_names_only() {
            let a = json!({"brand": {"name": "Old", "logo": "l"}, "same": 1, "phone": "0912"});
            let b = json!({"brand": {"name": "New", "logo": "l"}, "same": 1, "phone": "0913"});
            assert_eq!(changed_keys(&a, &b), "changed=brand.name,phone");
            let id = "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10";
            let one = |k: &str, v: i32| json!({"rates": {k: v}});
            assert_eq!(
                changed_keys(&one(id, 1), &one(id, 2)),
                format!("changed=rates.{id}")
            );
            let (long, more) = (
                json!({"exchange_rates": {id: 1}}),
                json!({"exchange_rates": {id: 2}}),
            );
            assert_eq!(
                changed_keys(&long, &more),
                format!("changed=exchange_rates.{id}")
            );
            let phone = "0912-123-4567";
            assert_eq!(changed_keys(&one(phone, 1), &one(phone, 2)), "");
        }
    }
}
