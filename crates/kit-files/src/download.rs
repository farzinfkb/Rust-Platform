use crate::range::{ByteRange, RangeRequest, parse_range};

/// Longest file name in characters that a download gets; the extension is kept.
const MAX_NAME: usize = 150;

/// What is known of a file that is to be sent. Name and type may come from the person who uploaded it.
#[derive(Debug, Clone, Copy)]
pub struct DownloadFile<'a> {
    size: u64,
    name: Option<&'a str>,
    content_type: Option<&'a str>,
    inline: bool,
}

impl<'a> DownloadFile<'a> {
    /// A file of `size` bytes, to be saved and not shown.
    #[must_use]
    pub fn new(size: u64) -> Self {
        Self {
            size,
            name: None,
            content_type: None,
            inline: false,
        }
    }

    /// Its name; without one it is saved as `file`.
    #[must_use]
    pub fn name(mut self, name: &'a str) -> Self {
        self.name = Some(name);
        self
    }

    /// Its type; see [`served_type`] for what becomes of it.
    #[must_use]
    pub fn content_type(mut self, content_type: &'a str) -> Self {
        self.content_type = Some(content_type);
        self
    }

    /// Lets the browser show it if [`may_show_inline`] allows its type.
    #[must_use]
    pub fn inline(mut self) -> Self {
        self.inline = true;
        self
    }
}

/// How to answer a request for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Download {
    /// 200, 206 for a part, or 416 with an empty body.
    pub status: u16,
    /// Names in lower case; the values are ASCII.
    pub headers: Vec<(&'static str, String)>,
    /// The part to read from the store; `None` is the whole file, or nothing with status 416.
    pub range: Option<ByteRange>,
}

/// Decides how to send a file: status, headers and the part that `range`, the `Range` header of the request, asks for.
///
/// Whoever uploaded the file cannot have it run as a page of this site: active types lose their type, the browser must not
/// guess another, and a sandbox holds what it opens anyway, except for audio and video that it may play. Nobody else's cache may keep it.
///
/// For a `HEAD` request pass `None`, since a range is for `GET` only, and send the answer without a body. An `If-Range` header
/// needs a comparison that this function cannot make: pass `None` for such a request too, unless the host makes it.
#[must_use]
pub fn download(file: &DownloadFile<'_>, range: Option<&str>) -> Download {
    let mut headers = vec![
        ("accept-ranges", "bytes".to_owned()),
        ("cache-control", "private, no-store".to_owned()),
        ("x-content-type-options", "nosniff".to_owned()),
    ];
    let size = file.size;
    let (status, range, length) = match parse_range(range, size) {
        RangeRequest::Full => (200, None, size),
        RangeRequest::Part(part) => {
            headers.push((
                "content-range",
                format!("bytes {}-{}/{size}", part.start, part.end),
            ));
            (206, Some(part), part.len())
        }
        RangeRequest::Unsatisfiable => {
            headers.push(("content-range", format!("bytes */{size}")));
            headers.push(("content-length", "0".to_owned()));
            headers.push((
                "content-security-policy",
                "default-src 'none'; sandbox".to_owned(),
            ));
            return Download {
                status: 416,
                headers,
                range: None,
            };
        }
    };
    let kind = served_type(file.content_type);
    let shown = file.inline && may_show_inline(&kind);
    let how = if shown { "inline" } else { "attachment" };
    let name = attachment_name(file.name);
    // Browsers do not play what they open in a sandbox. Audio and video have nothing to run in one.
    let policy = if shown && !kind.starts_with("image/") {
        "default-src 'none'; media-src 'self'"
    } else {
        "default-src 'none'; sandbox"
    };
    headers.push(("content-security-policy", policy.to_owned()));
    headers.push(("content-disposition", format!("{how}; {name}")));
    headers.push(("content-length", length.to_string()));
    headers.push(("content-type", kind));
    Download {
        status,
        headers,
        range,
    }
}

/// The type to send for a file that was stored with `content_type`: in lower case and without parameters. Only types that no
/// browser runs pass: images, audio, video and fonts, plain text and CSV, PDF, JSON, archives and office documents. All
/// others, among them HTML, SVG, XML, scripts and style sheets, become `application/octet-stream`.
#[must_use]
pub fn served_type(content_type: Option<&str>) -> String {
    let token = |t: &str| {
        !t.is_empty()
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    content_type
        .and_then(|t| t.split(';').next())
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| t.len() <= 127)
        .filter(|t| {
            t.split_once('/')
                .is_some_and(|(kind, sub)| token(kind) && token(sub) && is_passive(kind, sub))
        })
        .unwrap_or_else(|| "application/octet-stream".to_owned())
}

fn is_passive(kind: &str, sub: &str) -> bool {
    if sub == "xml" || sub.ends_with("+xml") {
        return false;
    }
    match kind {
        "image" | "audio" | "video" | "font" => true,
        "text" => matches!(sub, "plain" | "csv"),
        "application" => {
            sub.starts_with("vnd.")
                || matches!(
                    sub,
                    "pdf"
                        | "json"
                        | "rtf"
                        | "msword"
                        | "zip"
                        | "gzip"
                        | "x-tar"
                        | "x-7z-compressed"
                )
        }
        _ => false,
    }
}

/// Whether a browser may show this type itself: PNG, JPEG, GIF and WebP images, and the usual audio and video files. A playlist
/// is none of them, since it names other addresses.
#[must_use]
pub fn may_show_inline(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "audio/mpeg"
            | "audio/mp3"
            | "audio/mp4"
            | "audio/x-m4a"
            | "audio/aac"
            | "audio/ogg"
            | "audio/opus"
            | "audio/webm"
            | "audio/wav"
            | "audio/wave"
            | "audio/x-wav"
            | "audio/flac"
            | "audio/x-flac"
            | "video/mp4"
            | "video/webm"
            | "video/ogg"
            | "video/quicktime"
            | "video/x-m4v"
            | "video/mpeg"
    )
}

/// The parameters `filename` and `filename*` (RFC 6266) of a `Content-Disposition` header.
///
/// Control characters and those that turn the direction of the text around are removed: with one, `exe.fdp` could read as a
/// PDF. A `/` or `\` becomes `_`.
#[must_use]
pub fn attachment_name(name: Option<&str>) -> String {
    let turns = |c: char| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let clean: String = name
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !turns(*c))
        .map(|c| if matches!(c, '/' | '\\') { '_' } else { c })
        .collect();
    let clean = match clean.trim() {
        "" | "." | ".." => "file".to_owned(),
        name => shorten(name),
    };
    // Browsers that know only `filename` decode `%` in it.
    let ascii: String = clean
        .chars()
        .map(|c| match c {
            '"' | '%' => '_',
            c if c.is_ascii() => c,
            _ => '_',
        })
        .collect();
    let mut encoded = String::with_capacity(clean.len());
    for b in clean.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(char::from(b));
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn shorten(name: &str) -> String {
    let len = name.chars().count();
    if len <= MAX_NAME {
        return name.to_owned();
    }
    let ending = name
        .rsplit_once('.')
        .map(|(_, e)| e)
        .filter(|e| (1..=16).contains(&e.chars().count()));
    let keep = MAX_NAME - ending.map_or(0, |e| e.chars().count() + 1);
    let mut short: String = name.chars().take(keep).collect();
    if let Some(ending) = ending {
        short.push('.');
        short.push_str(ending);
    }
    short
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed test should panic")]
mod tests {
    use super::*;

    fn header<'a>(d: &'a Download, name: &str) -> Option<&'a str> {
        let mut found = d.headers.iter().filter(|(n, _)| *n == name);
        let value = found.next().map(|(_, v)| v.as_str());
        assert!(found.next().is_none(), "{name} twice");
        value
    }

    #[test]
    fn active_and_odd_types_lose_their_type() {
        for (given, sent) in [
            ("image/PNG", "image/png"),
            ("application/pdf", "application/pdf"),
            ("text/plain; charset=utf-7", "text/plain"),
            ("audio/webm;codecs=opus", "audio/webm"),
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            ("application/vnd.ms-excel", "application/vnd.ms-excel"),
        ] {
            assert_eq!(served_type(Some(given)), sent);
        }
        for given in [
            "text/html",
            "TEXT/HTML",
            "image/svg+xml",
            "application/xhtml+xml",
            "text/xml",
            "text/javascript",
            "application/ecmascript",
            "text/jscript",
            "text/livescript",
            "text/css",
            "text/xsl",
            "application/xml",
            "application/vnd.mozilla.xul+xml",
            "application/x-shockwave-flash",
            "multipart/x-mixed-replace",
            "message/rfc822",
            "; text/plain",
            "text",
            "text/",
            "/plain",
            "a/b/c",
            "text/pl ain",
            "text/plain\r\nx: y",
            "",
        ] {
            assert_eq!(
                served_type(Some(given)),
                "application/octet-stream",
                "{given:?}"
            );
        }
        assert_eq!(served_type(None), "application/octet-stream");
    }

    #[test]
    fn a_name_cannot_break_the_header_or_mislead() {
        assert_eq!(
            attachment_name(Some("report.pdf")),
            "filename=\"report.pdf\"; filename*=UTF-8''report.pdf"
        );
        assert_eq!(
            attachment_name(Some("a\"b\\c/d\r\n%41(1)*'.txt")),
            "filename=\"a_b_c_d_41(1)*'.txt\"; filename*=UTF-8''a%22b_c_d%2541%281%29%2A%27.txt"
        );
        assert_eq!(
            attachment_name(Some("سند.pdf")),
            "filename=\"___.pdf\"; filename*=UTF-8''%D8%B3%D9%86%D8%AF.pdf"
        );
        assert_eq!(
            attachment_name(Some("x\u{202e}fdp.exe\u{2066}")),
            "filename=\"xfdp.exe\"; filename*=UTF-8''xfdp.exe"
        );
        for nothing in [None, Some(""), Some(" \u{200f}"), Some("..")] {
            assert_eq!(
                attachment_name(nothing),
                "filename=\"file\"; filename*=UTF-8''file"
            );
        }
    }

    #[test]
    fn a_long_name_keeps_its_ending() {
        let long = format!("{}.tar", "ب".repeat(400));
        assert_eq!(shorten(&long).chars().count(), MAX_NAME);
        assert!(shorten(&long).ends_with("ب.tar"));
        assert_eq!(shorten(&"x".repeat(400)), "x".repeat(MAX_NAME));
        assert_eq!(shorten(&format!("x.{}", "y".repeat(400))).len(), MAX_NAME);
    }

    #[test]
    fn a_file_is_saved_unless_it_may_be_shown() {
        let how = |t: &str| {
            let d = download(&DownloadFile::new(3).content_type(t).inline(), None);
            header(&d, "content-disposition")
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        };
        assert_eq!(how("image/png"), "inline");
        assert_eq!(how("Video/mp4"), "inline");
        for saved in [
            "image/svg+xml",
            "text/plain",
            "application/pdf",
            "image/avif",
        ] {
            assert_eq!(how(saved), "attachment", "{saved}");
        }
        let d = download(&DownloadFile::new(3).content_type("image/png"), None);
        assert!(
            header(&d, "content-disposition")
                .unwrap()
                .starts_with("attachment;")
        );
    }

    #[test]
    fn whole_part_and_nothing() {
        let file = DownloadFile::new(10)
            .name("a.png")
            .content_type("image/png");
        let whole = download(&file, None);
        assert_eq!((whole.status, whole.range), (200, None));
        assert_eq!(header(&whole, "content-length"), Some("10"));
        assert_eq!(header(&whole, "content-range"), None);
        assert_eq!(header(&whole, "content-type"), Some("image/png"));

        let part = download(&file, Some("bytes=4-"));
        assert_eq!(
            (part.status, part.range),
            (206, Some(ByteRange { start: 4, end: 9 }))
        );
        assert_eq!(header(&part, "content-length"), Some("6"));
        assert_eq!(header(&part, "content-range"), Some("bytes 4-9/10"));

        let nothing = download(&file, Some("bytes=10-"));
        assert_eq!((nothing.status, nothing.range), (416, None));
        assert_eq!(header(&nothing, "content-range"), Some("bytes */10"));
        assert_eq!(header(&nothing, "content-length"), Some("0"));

        for d in [whole, part, nothing] {
            assert_eq!(header(&d, "x-content-type-options"), Some("nosniff"));
            assert_eq!(header(&d, "cache-control"), Some("private, no-store"));
            assert!(
                header(&d, "content-security-policy")
                    .unwrap()
                    .contains("sandbox")
            );
            assert!(
                d.headers
                    .iter()
                    .all(|(_, v)| v.bytes().all(|b| (32..127).contains(&b)))
            );
        }
    }

    #[test]
    fn what_a_browser_plays_is_not_sandboxed() {
        let policy = |file: DownloadFile<'_>| {
            header(&download(&file, None), "content-security-policy")
                .unwrap()
                .to_owned()
        };
        let file = |t| DownloadFile::new(3).content_type(t);
        assert!(!may_show_inline("audio/mpegurl"), "a playlist");
        for played in ["video/mp4", "audio/webm"] {
            assert_eq!(
                policy(file(played).inline()),
                "default-src 'none'; media-src 'self'"
            );
            assert!(policy(file(played)).contains("sandbox"));
        }
        for other in ["image/png", "text/html"] {
            assert!(policy(file(other).inline()).contains("sandbox"));
        }
    }
}
