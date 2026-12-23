//! The merged trail read from its newest row to its end, for the export.
//!
//! [`Audit::merged`] serves one page and forgets the rest: walking a long trail with it asks every
//! source for a full page each time and keeps one page of them all. This keeps what a source has
//! answered until it is used, so each source is asked once per batch of its own rows.

use std::{collections::VecDeque, sync::Arc};

use ports::audit::{AuditCursor, AuditEntry, AuditFilter, AuditSource};

use crate::Audit;

/// Rows one source is asked for at a time.
const READ: usize = 500;

/// One source and what it has answered but nobody has taken yet.
struct Feed {
    source: Arc<dyn AuditSource>,
    rows: VecDeque<AuditEntry>,
    /// The last row read.
    after: Option<AuditCursor>,
    /// No older rows are left to read.
    ended: bool,
}

pub(crate) struct Trail<'a> {
    audit: &'a Audit,
    filter: &'a AuditFilter,
    feeds: Vec<Feed>,
}

impl<'a> Trail<'a> {
    /// The trail of the named sources, of all when `only` is empty.
    pub(crate) fn new(audit: &'a Audit, filter: &'a AuditFilter, only: &[String]) -> Self {
        let feeds = audit.chosen(only).map(|source| Feed {
            source: source.clone(),
            rows: VecDeque::new(),
            after: None,
            ended: false,
        });
        Trail {
            audit,
            filter,
            feeds: feeds.collect(),
        }
    }

    /// The next `n` rows, newest first by time and then id; fewer only at the end. A connection is
    /// held during this call only, never while the rows go to a slow client.
    pub(crate) async fn next(&mut self, n: usize) -> Result<Vec<AuditEntry>, String> {
        let mut out = Vec::with_capacity(n);
        let mut conn = None;
        while out.len() < n {
            for f in &mut self.feeds {
                if f.ended || !f.rows.is_empty() {
                    continue;
                }
                let conn = match &mut conn {
                    Some(c) => c,
                    none => none.insert(self.audit.connection().await?),
                };
                let rows = f
                    .source
                    .entries(conn, self.filter, f.after.as_ref(), READ as i64)
                    .await
                    .map_err(|e| format!("{}: {e}", f.source.source()))?;
                f.ended = rows.len() < READ;
                f.after = rows.last().map(|e| AuditCursor { at: e.at, id: e.id });
                f.rows = rows.into();
            }
            let head = |f: &Feed| f.rows.front().map(|e| (e.at, e.id));
            // `None` is less than any row, so it wins only when every feed is empty.
            let newest = self.feeds.iter_mut().max_by_key(|f| head(f));
            let Some(row) = newest.and_then(|f| f.rows.pop_front()) else {
                break;
            };
            out.push(row);
        }
        Ok(out)
    }
}
