//! The reading of SQL text behind [`super::audit_statement`]: words, brackets and clauses, no
//! grammar.

use super::Unscoped;
use crate::TableRegistry;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// An unquoted word, in lower case.
    Word(String),
    /// A quoted identifier; never a keyword.
    Quoted(String),
    /// A bound parameter, `$1`.
    Param,
    /// A string, whatever its form.
    Text,
    /// Any other character.
    Sign(char),
}

impl Token {
    fn is(&self, word: &str) -> bool {
        matches!(self, Self::Word(w) if w == word)
    }

    fn name(&self) -> Option<&str> {
        match self {
            Self::Word(name) | Self::Quoted(name) => Some(name),
            _ => None,
        }
    }
}

/// Splits SQL into tokens. Comments vanish, strings become [`Token::Text`].
fn tokenize(sql: &str) -> Vec<Token> {
    let chars: Vec<char> = sql.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    // The index after the quoted run that opens at `i`; a doubled quote stays inside.
    let quoted = |mut i: usize, quote: char, escapes: bool| {
        i += 1;
        while let Some(c) = at(i) {
            if c == '\\' && escapes {
                i += 1;
            } else if c == quote {
                if at(i + 1) != Some(quote) {
                    return i + 1;
                }
                i += 1;
            }
            i += 1;
        }
        i
    };
    let mut tokens = Vec::new();
    let mut i = 0;
    while let Some(c) = at(i) {
        let start = i;
        match (c, at(i + 1)) {
            ('-', Some('-')) => {
                while at(i).is_some_and(|c| c != '\n') {
                    i += 1;
                }
            }
            ('/', Some('*')) => i = comment_end(&chars, i),
            ('\'', _) => {
                i = quoted(i, '\'', false);
                tokens.push(Token::Text);
            }
            ('e' | 'E', Some('\'')) => {
                i = quoted(i + 1, '\'', true);
                tokens.push(Token::Text);
            }
            ('"', _) => {
                i = quoted(i, '"', false);
                let inside = chars.get(start + 1..i.saturating_sub(1)).unwrap_or(&[]);
                let name: String = inside.iter().collect();
                tokens.push(Token::Quoted(name.replace("\"\"", "\"")));
            }
            ('$', Some(d)) if d.is_ascii_digit() => {
                i += 1;
                while at(i).is_some_and(|c| c.is_ascii_digit()) {
                    i += 1;
                }
                tokens.push(Token::Param);
            }
            ('$', _) => match dollar_quote_end(&chars, i) {
                Some(end) => {
                    i = end;
                    tokens.push(Token::Text);
                }
                None => i += 1,
            },
            (c, _) if word(c) => {
                while at(i).is_some_and(|c| word(c) || c == '$') {
                    i += 1;
                }
                let text: String = chars.get(start..i).unwrap_or(&[]).iter().collect();
                tokens.push(Token::Word(text.to_lowercase()));
            }
            (c, _) => {
                if !c.is_whitespace() {
                    tokens.push(Token::Sign(c));
                }
                i += 1;
            }
        }
    }
    tokens
}

/// The index after a block comment, which may hold others.
fn comment_end(chars: &[char], start: usize) -> usize {
    let mut depth = 0_usize;
    let mut i = start;
    while i < chars.len() {
        match (chars.get(i), chars.get(i + 1)) {
            (Some('/'), Some('*')) => {
                depth += 1;
                i += 2;
            }
            (Some('*'), Some('/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    break;
                }
            }
            _ => i += 1,
        }
    }
    i
}

/// The index after `$tag$ ... $tag$`, if one opens at `start`.
fn dollar_quote_end(chars: &[char], start: usize) -> Option<usize> {
    let rest = chars.get(start + 1..)?;
    let length = rest.iter().position(|&c| c == '$')?;
    let tag = chars.get(start..start + length + 2)?;
    let named = rest.get(..length)?;
    if !named.iter().all(|&c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let body = start + tag.len();
    let close = chars.get(body..)?.windows(tag.len()).position(|w| w == tag);
    // An unterminated string runs to the end, as Postgres would report.
    Some(close.map_or(chars.len(), |at| body + at + tag.len()))
}

/// The part of a select a position is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clause {
    /// Conditions here limit nothing: the select list, `SET`, `RETURNING`, `ORDER BY`, ...
    Other,
    /// A list of tables; a comma starts the next one, and an `ON` holds conditions.
    From,
    /// `WHERE` or `HAVING`.
    Filter,
}

/// An open bracket, or the statement itself.
#[derive(Debug, Clone, Copy)]
struct Frame {
    /// Which select it belongs to: a condition limits only reads of its own.
    select: usize,
    clause: Clause,
}

/// A place that needs a scope condition.
#[derive(Clone)]
struct Need {
    table: String,
    /// What qualifies the table's columns: its alias, or its own name.
    qualifier: String,
    column: &'static str,
    kind: Unscoped,
    select: usize,
}

/// A comparison of a column with a bound value or the current scope.
struct Condition {
    qualifier: Option<String>,
    column: String,
    select: usize,
    /// How many needs came before it; it can satisfy only those.
    after: usize,
}

/// Words that can follow a table name and are not its alias.
const AFTER_TABLE: [&str; 32] = [
    "cross",
    "do",
    "except",
    "fetch",
    "for",
    "from",
    "full",
    "group",
    "having",
    "inner",
    "intersect",
    "join",
    "left",
    "limit",
    "natural",
    "offset",
    "on",
    "order",
    "overriding",
    "returning",
    "right",
    "select",
    "set",
    "table",
    "tablesample",
    "to",
    "union",
    "using",
    "values",
    "when",
    "where",
    "window",
];

/// Words before `TABLE` where it is not the command that reads one.
const NAMES_A_TABLE: [&str; 15] = [
    "add",
    "alter",
    "create",
    "drop",
    "for",
    "foreign",
    "lock",
    "on",
    "reindex",
    "returns",
    "set",
    "temp",
    "temporary",
    "truncate",
    "unlogged",
];

/// Words after `(` that make it a select of its own.
const OPENS_SELECT: [&str; 8] = [
    "delete", "insert", "merge", "select", "table", "update", "values", "with",
];

struct Reader<'a> {
    tokens: &'a [Token],
    registry: &'a TableRegistry,
    frames: Vec<Frame>,
    selects: usize,
    needs: Vec<Need>,
    conditions: Vec<Condition>,
    truncated: Vec<String>,
    /// The table of the current `INSERT INTO`, for its `DO UPDATE`.
    inserted: Option<Need>,
    /// The target of the current `MERGE INTO`, for its `NOT MATCHED BY SOURCE`.
    merged: Option<Need>,
}

/// The tenant tables that `sql` leaves without a scope condition, in order of appearance.
pub(super) fn unscoped(sql: &str, registry: &TableRegistry) -> Vec<(String, Unscoped)> {
    let tokens = tokenize(sql);
    let mut reader = Reader {
        tokens: &tokens,
        registry,
        frames: Vec::new(),
        selects: 0,
        needs: Vec::new(),
        conditions: Vec::new(),
        truncated: Vec::new(),
        inserted: None,
        merged: None,
    };
    reader.read();
    reader.judge()
}

impl Reader<'_> {
    fn at(&self, i: usize) -> Option<&Token> {
        self.tokens.get(i)
    }

    fn is(&self, i: usize, word: &str) -> bool {
        self.at(i).is_some_and(|t| t.is(word))
    }

    fn sign(&self, i: usize, sign: char) -> bool {
        self.at(i) == Some(&Token::Sign(sign))
    }

    /// Whether the token before `i` is one of `words`.
    fn follows(&self, i: usize, words: &[&str]) -> bool {
        i.checked_sub(1)
            .is_some_and(|p| words.iter().any(|w| self.is(p, w)))
    }

    /// Whether a statement or a branch of a set operation can start at `i`.
    fn starts_statement(&self, i: usize) -> bool {
        i.checked_sub(1).is_none_or(|p| {
            [';', '(', ')'].iter().any(|&s| self.sign(p, s))
                || self.follows(i, &["union", "intersect", "except", "all", "distinct"])
        })
    }

    fn frame(&self) -> Frame {
        self.frames.last().copied().unwrap_or(Frame {
            select: 0,
            clause: Clause::Other,
        })
    }

    fn enter(&mut self, clause: Clause) {
        if let Some(frame) = self.frames.last_mut() {
            frame.clause = clause;
        }
    }

    /// Starts the next select in the current bracket.
    fn next_select(&mut self) {
        self.selects += 1;
        let select = self.selects;
        self.frames.pop();
        self.frames.push(Frame {
            select,
            clause: Clause::Other,
        });
    }

    fn read(&mut self) {
        self.next_select();
        let mut i = 0;
        while let Some(token) = self.at(i) {
            i = match token {
                Token::Sign(sign) => self.read_sign(*sign, i),
                Token::Word(word) => {
                    let word = word.clone();
                    match self.read_keyword(&word, i) {
                        Some(next) => next,
                        None => self.read_condition(i),
                    }
                }
                Token::Quoted(_) => self.read_condition(i),
                Token::Param | Token::Text => i + 1,
            };
        }
    }

    fn read_sign(&mut self, sign: char, i: usize) -> usize {
        match sign {
            '(' => {
                let mut frame = self.frame();
                // `NOT (...)` and `FILTER (...)` limit nothing around them.
                let own = OPENS_SELECT.iter().any(|w| self.is(i + 1, w))
                    || self.follows(i, &["not", "filter"]);
                if own {
                    self.selects += 1;
                    frame = Frame {
                        select: self.selects,
                        clause: Clause::Other,
                    };
                    if self.follows(i, &["not"]) {
                        frame.clause = Clause::Filter;
                    }
                }
                self.frames.push(frame);
                // A bracketed join: `FROM (a JOIN b ON ...)`.
                if !own && frame.clause == Clause::From && self.expects_table(i) {
                    return self.read_table(i + 1);
                }
            }
            ')' if self.frames.len() > 1 => {
                self.frames.pop();
            }
            ',' if self.frame().clause == Clause::From && !self.inside_call() => {
                return self.read_table(i + 1);
            }
            ';' => {
                self.frames.truncate(1);
                self.inserted = None;
                self.merged = None;
                self.next_select();
            }
            _ => {}
        }
        i + 1
    }

    /// Whether the innermost bracket is part of a table list's expression, such as a function
    /// call, so that its commas separate arguments.
    fn inside_call(&self) -> bool {
        self.frames.len() > 1
            && self
                .frames
                .iter()
                .rev()
                .nth(1)
                .is_some_and(|outer| outer.select == self.frame().select)
    }

    /// Whether a table, not an expression, stands at `i` in a table list.
    fn expects_table(&self, i: usize) -> bool {
        self.follows(i, &["from", "join", "lateral"])
            || i.checked_sub(1)
                .is_some_and(|p| self.sign(p, ',') || self.sign(p, '('))
    }

    /// Handles a keyword at `i` and returns where to go on, or `None` for any other word.
    fn read_keyword(&mut self, word: &str, i: usize) -> Option<usize> {
        match word {
            // `IS DISTINCT FROM` compares.
            "from" if self.follows(i, &["distinct"]) && !self.is(i.wrapping_sub(2), "select") => {}
            "from" => {
                self.enter(Clause::From);
                return Some(self.read_table(i + 1));
            }
            "using" if !self.sign(i + 1, '(') => {
                self.enter(Clause::From);
                return Some(self.read_table(i + 1));
            }
            "join" => return Some(self.read_table(i + 1)),
            // Not `DO UPDATE`, `FOR UPDATE`, `FOR NO KEY UPDATE`, `THEN UPDATE`.
            "update" if self.follows(i, &["do"]) => {
                if let Some(mut need) = self.inserted.take() {
                    need.select = self.frame().select;
                    self.needs.push(need);
                }
            }
            "update" if !self.follows(i, &["for", "key", "then"]) => {
                return Some(self.read_table(i + 1));
            }
            "into" if self.follows(i, &["merge"]) => {
                let (need, next) = self.table_at(i + 1, Unscoped::Read);
                self.merged.clone_from(&need);
                self.needs.extend(need);
                return Some(next);
            }
            // Reaches every row of the target that the `ON` did not match.
            "source" if self.follows(i, &["by"]) && self.follows(i - 1, &["matched"]) => {
                self.needs.extend(self.merged.clone());
                self.enter(Clause::Filter);
            }
            "into" if self.follows(i, &["insert"]) => {
                let (need, next) = self.table_at(i + 1, Unscoped::Upsert);
                self.inserted = need;
                return Some(next);
            }
            "table"
                if !self.follows(i, &NAMES_A_TABLE)
                    // A label: `SELECT kind AS table FROM ...`.
                    && !AFTER_TABLE.iter().any(|w| self.is(i + 1, w)) =>
            {
                return Some(self.read_table(i + 1));
            }
            "copy" if self.starts_statement(i) => return Some(self.read_copy(i + 1)),
            "truncate" if self.starts_statement(i) => return Some(self.read_truncate(i + 1)),
            "where" | "having" => self.enter(Clause::Filter),
            "on" if self.is(i + 1, "conflict") => self.enter(Clause::Other),
            "select" | "set" | "group" | "order" | "limit" | "offset" | "fetch" | "for"
            | "window" | "returning" | "matched" => self.enter(Clause::Other),
            "union" | "intersect" | "except" => self.next_select(),
            _ => return None,
        }
        Some(i + 1)
    }

    /// Notes the table at `i`, if a tenant table is named there, and returns the index after it.
    fn read_table(&mut self, i: usize) -> usize {
        let (need, next) = self.table_at(i, Unscoped::Read);
        self.needs.extend(need);
        next
    }

    /// `COPY t [(columns)] TO` reads the table; `COPY t FROM` writes it.
    fn read_copy(&mut self, i: usize) -> usize {
        let (need, next) = self.table_at(i, Unscoped::Read);
        let after = if self.sign(next, '(') {
            (next..self.tokens.len())
                .find(|&n| self.sign(n, ')'))
                .map_or(next, |n| n + 1)
        } else {
            next
        };
        if self.is(after, "to") {
            self.needs.extend(need);
        }
        next
    }

    fn read_truncate(&mut self, start: usize) -> usize {
        let mut i = start + usize::from(self.is(start, "table"));
        while self.at(i).is_some() && !self.sign(i, ';') {
            if self.is(i, "cascade") {
                self.truncated.push("CASCADE".to_owned());
            }
            let (need, next) = self.table_at(i, Unscoped::Truncate);
            self.truncated.extend(need.map(|n| n.table));
            i = next.max(i + 1);
        }
        i
    }

    /// Reads `[ONLY] [(] [schema.]table [)] [*] [[AS] alias]` and returns the need it creates, if the
    /// table is a tenant table, with the index after it.
    fn table_at(&self, start: usize, kind: Unscoped) -> (Option<Need>, usize) {
        let mut i = start;
        while self.is(i, "only") || self.is(i, "lateral") {
            i += 1;
        }
        let wrapped = i > start && self.is(i - 1, "only") && self.sign(i, '(');
        i += usize::from(wrapped);
        let Some(mut table) = self.at(i).and_then(Token::name) else {
            return (None, i);
        };
        let mut schema = None;
        i += 1;
        while self.sign(i, '.') {
            let Some(next) = self.at(i + 1).and_then(Token::name) else {
                break;
            };
            schema = Some(table);
            table = next;
            i += 2;
        }
        i += usize::from(wrapped);
        i += usize::from(self.sign(i, '*'));
        i += usize::from(self.is(i, "as"));
        let alias = match self.at(i) {
            Some(Token::Quoted(alias)) => Some(alias),
            Some(Token::Word(word)) if !AFTER_TABLE.contains(&word.as_str()) => Some(word),
            _ => None,
        };
        // The list of a truncate has no aliases, only `CASCADE` and the like.
        let alias = alias.filter(|_| kind != Unscoped::Truncate);
        i += usize::from(alias.is_some());
        let need = self
            .registry
            .scope_column(schema, table)
            .map(|column| Need {
                table: schema.map_or_else(|| table.to_owned(), |s| format!("{s}.{table}")),
                qualifier: alias.map_or(table, String::as_str).to_owned(),
                column,
                kind,
                select: self.frame().select,
            });
        (need, i)
    }

    /// Notes a comparison whose left side is the column name at `i`, `[[schema.]table.]column`.
    fn read_condition(&mut self, i: usize) -> usize {
        let Some(mut column) = self.at(i).and_then(Token::name) else {
            return i + 1;
        };
        let mut qualifier = None;
        let mut end = i + 1;
        while self.sign(end, '.') {
            let Some(next) = self.at(end + 1).and_then(Token::name) else {
                break;
            };
            qualifier = Some(column);
            column = next;
            end += 2;
        }
        let counts = self.frame().clause != Clause::Other && !self.follows(i, &["not"]);
        if counts && self.compares(end) {
            self.conditions.push(Condition {
                qualifier: qualifier.map(str::to_owned),
                column: column.to_owned(),
                select: self.frame().select,
                after: self.needs.len(),
            });
        }
        end
    }

    /// Whether `= $1`, `= ANY($1)`, `= kit.current_scope()` or `IN ($1, ...)` stands at `i`.
    fn compares(&self, i: usize) -> bool {
        let param = |i: usize| self.at(i) == Some(&Token::Param);
        if self.is(i, "in") {
            return self.sign(i + 1, '(') && param(i + 2);
        }
        self.sign(i, '=')
            && (param(i + 1)
                || self.is(i + 1, "any") && self.sign(i + 2, '(') && param(i + 3)
                || self.is(i + 1, "kit")
                    && self.sign(i + 2, '.')
                    && self.is(i + 3, "current_scope"))
    }

    /// Gives each need the first fitting condition that no other need has taken.
    fn judge(mut self) -> Vec<(String, Unscoped)> {
        let mut missing = Vec::new();
        for (at, need) in self.needs.iter().enumerate() {
            let fits = self.conditions.iter().position(|c| {
                c.after > at
                    && c.select == need.select
                    && c.column == need.column
                    && c.qualifier.as_ref().is_none_or(|q| *q == need.qualifier)
            });
            match fits {
                Some(taken) => {
                    self.conditions.remove(taken);
                }
                None => missing.push((need.table.clone(), need.kind)),
            }
        }
        missing.extend(self.truncated.into_iter().map(|t| (t, Unscoped::Truncate)));
        missing
    }
}
