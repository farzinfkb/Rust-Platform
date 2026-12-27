//! Minimal `multipart/form-data` body builder (the egress client sends buffered bodies).

use serde_json::Value;

/// A file of a form.
pub(crate) struct FilePart<'a> {
    /// The name of the part.
    pub(crate) name: &'a str,
    /// The name the recipient sees.
    pub(crate) filename: &'a str,
    pub(crate) mime: &'a str,
    pub(crate) data: &'a [u8],
}

/// What the head of a part and its line ends take at most, for names of ordinary length.
const PART_ROOM: usize = 512;

/// `(content-type header, body)` of a form with every member of `params` as a field and with `files`.
/// Telegram takes numbers as text, and lists and objects as JSON.
pub(crate) fn body(params: &Value, files: &[FilePart<'_>]) -> (String, Vec<u8>) {
    let mut form = Multipart::new();
    for (name, value) in params.as_object().into_iter().flatten() {
        match value {
            Value::String(s) => form.text(name, s),
            other => form.text(name, &other.to_string()),
        }
    }
    // Once for all files: growing by doubling would hold a large one two times over.
    let room = files.iter().map(|f| f.data.len() + PART_ROOM).sum();
    form.buf.reserve_exact(room);
    for f in files {
        form.file(f.name, f.filename, f.mime, f.data);
    }
    form.finish()
}

struct Multipart {
    boundary: String,
    buf: Vec<u8>,
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\'))
        .collect()
}

impl Multipart {
    fn new() -> Self {
        Self {
            boundary: format!("kittg{}", kit_db::new_id().simple()),
            buf: Vec::new(),
        }
    }

    fn text(&mut self, name: &str, value: &str) {
        self.buf.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                self.boundary,
                clean(name),
                value
            )
            .as_bytes(),
        );
    }

    fn file(&mut self, name: &str, filename: &str, mime: &str, data: &[u8]) {
        let head = format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            self.boundary,
            clean(name),
            clean(filename),
            clean(mime)
        );
        self.buf.extend_from_slice(head.as_bytes());
        self.buf.extend_from_slice(data);
        self.buf.extend_from_slice(b"\r\n");
    }

    /// `(content-type header, body)`
    fn finish(mut self) -> (String, Vec<u8>) {
        self.buf
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (
            format!("multipart/form-data; boundary={}", self.boundary),
            self.buf,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_files_fit_in_what_is_reserved_once() {
        let data = [7; 100_000];
        let file = |name| FilePart {
            name,
            filename: "a.bin",
            mime: "application/octet-stream",
            data: &data,
        };
        let params = serde_json::json!({"chat_id": 1});
        let (_, body) = body(&params, &[file("file0"), file("file1")]);
        assert!(body.len() > 200_000);
        assert!(body.capacity() < 202_000, "{}", body.capacity());
    }

    #[test]
    fn a_name_cannot_break_out_of_its_header() {
        let file = FilePart {
            name: "document",
            filename: "a\"\r\nX: y.txt",
            mime: "text/plain",
            data: b"z",
        };
        let (_, body) = body(
            &serde_json::json!({"reply_parameters": {"message_id": 5}}),
            &[file],
        );
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("filename=\"aX: y.txt\"\r\n"), "{body}");
        assert!(body.contains("\r\n\r\n{\"message_id\":5}\r\n"), "{body}");
    }
}
