//! Source scans that keep module code inside the tenant wall. Run them from tests.
//!
//! The scans read `.rs` and `.sql` files as text. They ignore letter case and line layout, see
//! through SQL comments placed between words, and **also report matches inside comments and
//! strings**: a false alarm is preferred to a missed statement. They are not a parser, so SQL
//! assembled at run time from fragments, a type renamed on import (`use ... as`), a pool behind a
//! function or field of another name, and `COMMIT` or `ROLLBACK` sent as SQL are not seen.
//!
//! ```no_run
//! use std::path::Path;
//! use kit_tenant::boundary::{Check, scan_dirs};
//!
//! # fn main() -> std::io::Result<()> {
//! let found = scan_dirs(&[Path::new("../mod-orders")], &[], Check::ALL)?;
//! assert!(found.is_empty(), "{found:#?}");
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// What a scan refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Check {
    /// SQL that can leave the scope: `set_config(`, `SET ROLE`, `RESET ROLE`,
    /// `SET SESSION AUTHORIZATION`, `SECURITY DEFINER`, their `LOCAL`/`SESSION` forms,
    /// `RESET SESSION AUTHORIZATION` and `SET app.scope_id`. A column named `role` may be
    /// assigned where `SET role =` directly follows `UPDATE` and its table, or the `DO UPDATE` of
    /// an upsert; name the table in the SQL text, since a placeholder for it is refused.
    ///
    /// Also what outlives the transaction on a pooled connection: `CREATE TEMP` without
    /// `ON COMMIT DROP`, `SELECT ... INTO TEMP`, a name in `pg_temp`, and a cursor `WITH HOLD`.
    ScopeEscape,
    /// Ways to a connection outside the tenant transaction: naming `Db`, `MaintenanceDb`, a sqlx
    /// pool, its options, `PgConnectOptions` or `PgListener`, calling a method `pool` or `db`, and
    /// calling `connect` or `connect_with` on a connection type. Naming `PgConnection` itself is allowed: it is what
    /// [`TenantTx::conn`](crate::TenantTx::conn) hands out.
    RootAccess,
    /// Naming `GrantIssuer` or calling `ScopeGrant::issue`.
    GrantIssue,
}

impl Check {
    /// Every check.
    pub const ALL: &'static [Self] = &[Self::ScopeEscape, Self::RootAccess, Self::GrantIssue];
}

/// One refused occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Finding {
    /// The file; empty for [`scan`].
    pub file: PathBuf,
    /// 1-based line of the first word of the match.
    pub line: usize,
    /// The check that refused it.
    pub check: Check,
    /// The refused construct, in canonical spelling.
    pub construct: &'static str,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: {}",
            self.file.display(),
            self.line,
            self.construct
        )
    }
}

/// Scans one piece of source text.
///
/// ```
/// use kit_tenant::boundary::{Check, scan};
/// assert_eq!(scan("reset\n  Role", &[Check::ScopeEscape])[0].construct, "RESET ROLE");
/// assert!(scan("UPDATE members SET role = $1", &[Check::ScopeEscape]).is_empty());
/// ```
#[must_use]
pub fn scan(source: &str, checks: &[Check]) -> Vec<Finding> {
    // The raw pass sees everything; the second joins words that SQL comments keep apart. Taking
    // both means stripping a comment can never hide a match.
    let mut found = matches(&tokenize(source), checks);
    for finding in matches(&tokenize(&strip_sql_comments(source)), checks) {
        if !found.contains(&finding) {
            found.push(finding);
        }
    }
    found.sort_by_key(|f| (f.line, f.construct));
    found
}

/// Scans every `.rs` and `.sql` file below `roots`. A path in `allowed`, relative to a root and
/// written with `/`, exempts that file or directory.
///
/// # Errors
///
/// Any I/O error, a root that does not exist, a file that is not UTF-8, or a symbolic link
/// (which the scan would otherwise skip silently). Also an empty path in `allowed`, which would
/// exempt everything, and a root in which there was nothing to scan.
pub fn scan_dirs(roots: &[&Path], allowed: &[&str], checks: &[Check]) -> io::Result<Vec<Finding>> {
    if allowed.iter().any(|a| a.is_empty()) {
        return Err(io::Error::other("an empty allowed path exempts everything"));
    }
    let mut found = Vec::new();
    for root in roots {
        let mut met_source = false;
        let mut pending = vec![(*root).to_path_buf()];
        while let Some(path) = pending.pop() {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if allowed.iter().any(|a| relative.starts_with(a)) {
                met_source = true;
                continue;
            }
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_symlink() {
                return Err(io::Error::other(format!(
                    "symbolic link in scanned tree: {}",
                    path.display()
                )));
            }
            if kind.is_dir() {
                for entry in fs::read_dir(&path)? {
                    pending.push(entry?.path());
                }
            } else if path.extension().is_some_and(|e| e == "rs" || e == "sql") {
                met_source = true;
                let source = fs::read_to_string(&path)?;
                found.extend(scan(&source, checks).into_iter().map(|f| Finding {
                    file: path.clone(),
                    ..f
                }));
            }
        }
        if !met_source {
            return Err(io::Error::other(format!(
                "no .rs or .sql file below {}",
                root.display()
            )));
        }
    }
    found.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    Ok(found)
}

struct Token {
    /// A word, or one punctuation character.
    text: String,
    line: usize,
}

impl Token {
    fn is_word(&self) -> bool {
        self.text.chars().all(|c| c.is_alphanumeric() || c == '_')
    }
}

/// Words and punctuation. Whitespace, quotes and backslash escapes (`\n` inside a Rust string)
/// only separate words.
fn tokenize(source: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut word = String::new();
    let mut line = 1;
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            tokens.push(Token {
                text: std::mem::take(&mut word),
                line,
            });
        }
        match c {
            '\n' => line += 1,
            '\\' => {
                chars.next_if(|n| matches!(n, 'n' | 'r' | 't'));
            }
            '"' | '\'' => {}
            c if c.is_whitespace() => {}
            c => tokens.push(Token {
                text: c.to_string(),
                line,
            }),
        }
    }
    if !word.is_empty() {
        tokens.push(Token { text: word, line });
    }
    tokens
}

/// Removes `/* ... */` (nested, as in SQL) and `-- ...` comments, keeping the line breaks.
fn strip_sql_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut depth = 0_usize;
    let mut line_comment = false;
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            line_comment = false;
            out.push(c);
        } else if line_comment {
        } else if c == '/' && chars.next_if_eq(&'*').is_some() {
            depth += 1;
            out.push(' ');
        } else if depth > 0 {
            if c == '*' && chars.next_if_eq(&'/').is_some() {
                depth -= 1;
            }
        } else if c == '-' && chars.next_if_eq(&'-').is_some() {
            line_comment = true;
        } else {
            out.push(c);
        }
    }
    out
}

fn matches(tokens: &[Token], checks: &[Check]) -> Vec<Finding> {
    let mut found = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let (before, rest) = tokens.split_at(i);
        for &check in checks {
            let construct = match check {
                Check::ScopeEscape => scope_escape(before, rest),
                Check::RootAccess => root_access(rest),
                Check::GrantIssue => grant_issue(rest),
            };
            if let Some(construct) = construct {
                found.push(Finding {
                    file: PathBuf::new(),
                    line: token.line,
                    check,
                    construct,
                });
            }
        }
    }
    found
}

/// Whether `tokens` begins with `words`, ignoring ASCII case.
fn starts(tokens: &[Token], words: &[&str]) -> bool {
    tokens.len() >= words.len()
        && tokens
            .iter()
            .zip(words)
            .all(|(t, w)| t.text.eq_ignore_ascii_case(w))
}

/// Whether `before` ends with what precedes the `SET` of an `UPDATE`:
/// `UPDATE [ONLY] [schema.]table [*] [[AS] alias]`, or the `DO UPDATE` of an upsert.
fn ends_with_update_target(before: &[Token]) -> bool {
    let is = |token: &Token, word: &str| token.text.eq_ignore_ascii_case(word);
    let Some(at) = before.iter().rposition(|t| is(t, "update")) else {
        return false;
    };
    let (head, target) = before.split_at(at);
    let mut target = target.get(1..).unwrap_or_default();
    if target.is_empty() {
        return head.last().is_some_and(|t| is(t, "do"));
    }
    if let [only, rest @ ..] = target
        && is(only, "only")
    {
        target = rest;
    }
    target = match target {
        [schema, dot, table, rest @ ..]
            if dot.text == "." && schema.is_word() && table.is_word() =>
        {
            rest
        }
        [table, rest @ ..] if table.is_word() => rest,
        _ => return false,
    };
    if let [star, rest @ ..] = target
        && star.text == "*"
    {
        target = rest;
    }
    match target {
        [] => true,
        [alias] => alias.is_word(),
        [keyword, alias] => is(keyword, "as") && alias.is_word(),
        _ => false,
    }
}

fn scope_escape(before: &[Token], tokens: &[Token]) -> Option<&'static str> {
    let (first, rest) = tokens.split_first()?;
    let word = |w: &str| first.text.eq_ignore_ascii_case(w);
    if word("set_config") && starts(rest, &["("]) {
        return Some("set_config(");
    }
    if word("security") && starts(rest, &["definer"]) {
        return Some("SECURITY DEFINER");
    }
    if word("reset") {
        if starts(rest, &["role"]) {
            return Some("RESET ROLE");
        }
        if starts(rest, &["session", "authorization"]) {
            return Some("RESET SESSION AUTHORIZATION");
        }
    }
    if word("pg_temp") && starts(rest, &["."]) {
        return Some("pg_temp.");
    }
    let cursor = before
        .last()
        .is_some_and(|t| t.text.eq_ignore_ascii_case("cursor"));
    if word("with") && starts(rest, &["hold"]) && cursor {
        return Some("WITH HOLD");
    }
    if word("create") || word("into") {
        return outliving_temp(word("into"), rest);
    }
    if !word("set") {
        return None;
    }
    if starts(rest, &["session", "authorization"]) {
        return Some("SET SESSION AUTHORIZATION");
    }
    let modified = starts(rest, &["local"]) || starts(rest, &["session"]);
    let rest = rest.get(usize::from(modified)..).unwrap_or_default();
    if starts(rest, &["session", "authorization"]) {
        return Some("SET SESSION AUTHORIZATION");
    }
    if starts(rest, &["app", ".", "scope_id"]) {
        return Some("SET app.scope_id");
    }
    // `UPDATE t SET role = ...` assigns a column; anything else switches the role.
    let column = !modified && starts(rest, &["role", "="]) && ends_with_update_target(before);
    (starts(rest, &["role"]) && !column).then_some("SET ROLE")
}

/// A temporary object that stays on the connection: `rest` follows `CREATE` or `INTO`.
fn outliving_temp(into: bool, rest: &[Token]) -> Option<&'static str> {
    let replacing = usize::from(starts(rest, &["or", "replace"])) * 2;
    let rest = rest.get(replacing..).unwrap_or_default();
    let scoped = starts(rest, &["local"]) || starts(rest, &["global"]);
    let rest = rest.get(usize::from(scoped)..).unwrap_or_default();
    if !(starts(rest, &["temp"]) || starts(rest, &["temporary"])) {
        return None;
    }
    if into {
        return Some("INTO TEMP");
    }
    // Up to the end of the statement, or to the next one like it.
    let end = rest
        .iter()
        .position(|t| t.text == ";" || t.text.eq_ignore_ascii_case("create"))
        .unwrap_or(rest.len());
    let dropped = rest
        .get(..end)
        .unwrap_or_default()
        .windows(3)
        .any(|w| starts(w, &["on", "commit", "drop"]));
    (!dropped).then_some("CREATE TEMP")
}

fn root_access(tokens: &[Token]) -> Option<&'static str> {
    const TYPES: [&str; 11] = [
        "Db",
        "MaintenanceDb",
        "PgPool",
        "PgPoolOptions",
        "Pool",
        "PoolOptions",
        "PgConnectOptions",
        "PgListener",
        "AnyPool",
        "AnyPoolOptions",
        "AnyConnectOptions",
    ];
    // Also the trait, as in `<PgConnection as Connection>::connect`.
    const CONNECTIONS: [&str; 3] = ["PgConnection", "AnyConnection", "Connection"];
    let (first, rest) = tokens.split_first()?;
    if let Some(name) = TYPES.into_iter().find(|name| *name == first.text) {
        return Some(name);
    }
    if first.text == "." && starts(rest, &["pool", "(", ")"]) {
        return Some(".pool()");
    }
    if first.text == "." && starts(rest, &["db", "(", ")"]) {
        return Some(".db()");
    }
    if !CONNECTIONS.contains(&first.text.as_str()) {
        return None;
    }
    let closing = usize::from(starts(rest, &[">"]));
    let rest = rest.get(closing..).unwrap_or_default();
    (starts(rest, &[":", ":", "connect"]) || starts(rest, &[":", ":", "connect_with"]))
        .then_some("Connection::connect")
}

fn grant_issue(tokens: &[Token]) -> Option<&'static str> {
    if tokens.first()?.text == "GrantIssuer" {
        return Some("GrantIssuer");
    }
    starts(tokens, &["ScopeGrant", ":", ":", "issue"]).then_some("ScopeGrant::issue")
}
