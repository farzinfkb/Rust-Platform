/// A part of a file: the bytes `start` to `end`, both included, as in the HTTP headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// First byte, counted from 0.
    pub start: u64,
    /// Last byte.
    pub end: u64,
}

impl ByteRange {
    /// The part of a file of `size` bytes that exists; `None` if none does.
    pub(crate) fn within(self, size: u64) -> Option<Self> {
        let end = self.end.min(size.checked_sub(1)?);
        (self.start <= end).then_some(Self { end, ..self })
    }

    /// Bytes in it; 0 if it ends before it starts.
    pub(crate) fn len(self) -> u64 {
        self.end.saturating_add(1).saturating_sub(self.start)
    }
}

/// What a `Range` header asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeRequest {
    /// The whole file: no header, or one that a server ignores.
    Full,
    /// One part of it, cut to the size of the file.
    Part(ByteRange),
    /// A part that does not exist (status 416).
    Unsatisfiable,
}

/// Reads a `Range` header for a file of `size` bytes. A header that is malformed, has another unit than bytes or asks for
/// several parts is ignored, which the standard allows, and so is any for an empty file.
pub fn parse_range(header: Option<&str>, size: u64) -> RangeRequest {
    let Some((first, last)) = header.filter(|_| size > 0).and_then(parts) else {
        return RangeRequest::Full;
    };
    let range = match (first, last) {
        (Some(start), Some(end)) if start > end => return RangeRequest::Full,
        (Some(start), end) => ByteRange {
            start,
            end: end.unwrap_or(u64::MAX),
        },
        (None, Some(0)) => return RangeRequest::Unsatisfiable,
        (None, Some(n)) => ByteRange {
            start: size.saturating_sub(n),
            end: u64::MAX,
        },
        (None, None) => return RangeRequest::Full,
    };
    range
        .within(size)
        .map_or(RangeRequest::Unsatisfiable, RangeRequest::Part)
}

/// The numbers before and after the dash; `None` if the header is none of a single part.
fn parts(header: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (unit, range) = header.trim().split_once('=')?;
    let (first, last) = range.trim().split_once('-')?;
    unit.eq_ignore_ascii_case("bytes")
        .then_some((number(first)?, number(last)?))
}

/// `Some(None)` for an empty text. A number too big for `u64` is beyond any file.
fn number(text: &str) -> Option<Option<u64>> {
    if text.is_empty() {
        return Some(None);
    }
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| Some(text.parse().unwrap_or(u64::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_cut_to_the_file_or_refused() {
        let part = |start, end| RangeRequest::Part(ByteRange { start, end });
        for (header, want) in [
            ("bytes=0-0", part(0, 0)),
            ("bytes=2-5", part(2, 5)),
            ("Bytes=2-", part(2, 9)),
            ("bytes=2-99", part(2, 9)),
            ("bytes=2-99999999999999999999999", part(2, 9)),
            ("bytes=-3", part(7, 9)),
            ("bytes=-99", part(0, 9)),
            ("bytes=10-", RangeRequest::Unsatisfiable),
            (
                "bytes=99999999999999999999999-",
                RangeRequest::Unsatisfiable,
            ),
            ("bytes=-0", RangeRequest::Unsatisfiable),
            ("bytes=5-2", RangeRequest::Full),
            ("bytes=-", RangeRequest::Full),
            ("bytes=+1-2", RangeRequest::Full),
            ("bytes=0-1,3-4", RangeRequest::Full),
            ("bytes=a-b", RangeRequest::Full),
            ("lines=0-1", RangeRequest::Full),
            ("bytes", RangeRequest::Full),
        ] {
            assert_eq!(parse_range(Some(header), 10), want, "{header}");
        }
        assert_eq!(parse_range(None, 10), RangeRequest::Full);
        for header in ["bytes=0-", "bytes=-5"] {
            assert_eq!(parse_range(Some(header), 0), RangeRequest::Full);
        }
    }
}
