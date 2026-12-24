//! Minimal `multipart/form-data` body builder (the egress client sends buffered bodies).

pub(crate) struct Multipart {
    boundary: String,
    buf: Vec<u8>,
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\'))
        .collect()
}

impl Multipart {
    pub(crate) fn new() -> Self {
        Self {
            boundary: format!("kittg{}", kit_db::new_id().simple()),
            buf: Vec::new(),
        }
    }

    pub(crate) fn text(&mut self, name: &str, value: &str) {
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

    pub(crate) fn file(&mut self, name: &str, filename: &str, mime: &str, data: &[u8]) {
        let head = format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            self.boundary,
            clean(name),
            clean(filename),
            clean(mime)
        );
        // Once, with room for what `finish` appends: growing by doubling would hold a large
        // file two times over.
        self.buf
            .reserve(head.len() + data.len() + self.boundary.len() + 16);
        self.buf.extend_from_slice(head.as_bytes());
        self.buf.extend_from_slice(data);
        self.buf.extend_from_slice(b"\r\n");
    }

    /// `(content-type header, body)`
    pub(crate) fn finish(mut self) -> (String, Vec<u8>) {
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
    fn a_file_is_reserved_once_including_the_end() {
        let mut form = Multipart::new();
        form.text("chat_id", "1");
        form.file(
            "document",
            "a.bin",
            "application/octet-stream",
            &[7; 100_000],
        );
        let reserved = form.buf.capacity();
        let (_, body) = form.finish();
        assert_eq!(body.capacity(), reserved);
        assert!(reserved < 101_000, "{reserved}");
    }
}
