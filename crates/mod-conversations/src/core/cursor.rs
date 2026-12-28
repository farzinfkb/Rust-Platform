use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Datelike as _, SecondsFormat, Utc};
use uuid::Uuid;

/// Longer than every cursor this module writes.
const MAX_CHARS: usize = 200;
/// In place of the time of a row that has none yet.
const NO_TIME: &str = "null";

/// The place after a row in a list, as text for a client: base64url of `<time>|<id>`, with the rank in front in a list
/// that is ordered by one.
///
/// The time has all six digits of a second that the database keeps: a rounded one would skip rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// Of the ordering by priority: the highest comes first.
    pub rank: Option<i16>,
    /// The time of the row.
    pub at: SortTime,
    /// Its id.
    pub id: Uuid,
}

/// The time by which a row is sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortTime {
    /// It has none yet and comes before all others.
    None,
    /// In RFC 3339 and UTC, for the database to read.
    At(String),
}

impl SortTime {
    /// Of a time as the database gives it.
    #[must_use]
    pub fn new(at: Option<DateTime<Utc>>) -> Self {
        // The database keeps microseconds, so nothing is lost.
        at.map_or(Self::None, |at| {
            Self::At(at.to_rfc3339_opts(SecondsFormat::Micros, true))
        })
    }

    /// For the database, which sorts rows without a time as `infinity`.
    #[must_use]
    pub fn as_sql(&self) -> &str {
        match self {
            Self::None => "infinity",
            Self::At(at) => at,
        }
    }
}

impl Cursor {
    /// The text for a client.
    #[must_use]
    pub fn encode(&self) -> String {
        let at = match &self.at {
            SortTime::None => NO_TIME,
            SortTime::At(at) => at,
        };
        let id = self.id;
        URL_SAFE_NO_PAD.encode(match self.rank {
            Some(rank) => format!("{rank}|{at}|{id}"),
            None => format!("{at}|{id}"),
        })
    }

    /// Reads what [`encode`](Self::encode) wrote. `None`, and with it the first page, for everything else: clients can
    /// send what they like, and none of it reaches the database.
    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        if text.len() > MAX_CHARS {
            return None;
        }
        let text = String::from_utf8(URL_SAFE_NO_PAD.decode(text).ok()?).ok()?;
        let mut parts = text.rsplit('|');
        let id = Uuid::try_parse(parts.next()?).ok()?;
        let at = match parts.next()? {
            NO_TIME => SortTime::None,
            at if is_time(at) => SortTime::At(at.to_owned()),
            _ => return None,
        };
        let rank = match parts.next() {
            None => None,
            Some(rank @ ("0" | "1" | "2")) => rank.parse().ok(),
            Some(_) => return None,
        };
        parts.next().is_none().then_some(Self { rank, at, id })
    }
}

/// A time the database takes, with at most the digits it keeps.
fn is_time(text: &str) -> bool {
    text.len() <= "2026-01-01T00:00:00.000000Z".len()
        && text.ends_with('Z')
        && text
            .parse::<DateTime<Utc>>()
            .is_ok_and(|at| (1970..=9999).contains(&at.year()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str) -> Option<Cursor> {
        Cursor::decode(&URL_SAFE_NO_PAD.encode(text))
    }

    #[test]
    fn what_was_written_is_read() {
        let id = Uuid::from_u128(7);
        for at in [
            SortTime::None,
            SortTime::At("2026-05-01T10:11:12.123456Z".to_owned()),
        ] {
            for rank in [None, Some(0), Some(2)] {
                let at = at.clone();
                let cursor = Cursor { rank, at, id };
                assert_eq!(Cursor::decode(&cursor.encode()), Some(cursor));
            }
        }
        // Clients may still hold one with milliseconds.
        let old = raw(&format!("2026-05-01T10:11:12.123Z|{id}")).unwrap();
        assert_eq!(old.at.as_sql(), "2026-05-01T10:11:12.123Z");
        assert_eq!(SortTime::None.as_sql(), "infinity");
    }

    #[test]
    fn everything_else_is_the_first_page() {
        let id = Uuid::from_u128(7);
        for text in [
            String::new(),
            "x".to_owned(),
            format!("|{id}"),
            format!("infinity|{id}"),
            format!("2026-05-01|{id}"),
            format!("2026-05-01T10:11:12+01:00|{id}"),
            format!("2026-05-01T10:11:12.1234567Z|{id}"),
            format!("1969-05-01T10:11:12Z|{id}"),
            format!("+12026-05-01T10:11:12Z|{id}"),
            "2026-05-01T10:11:12Z|7".to_owned(),
            format!("9|null|{id}"),
            format!("0|0|null|{id}"),
        ] {
            assert_eq!(raw(&text), None, "{text}");
        }
        assert_eq!(Cursor::decode("not base64!"), None);
        assert_eq!(Cursor::decode(&"A".repeat(10_000)), None);
    }
}
