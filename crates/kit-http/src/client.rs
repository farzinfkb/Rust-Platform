//! Who sent a request, as the reverse proxy says.

use axum::http::HeaderMap;

/// The client address that the reverse proxy puts in `header`, trimmed; `"unknown"` when the header is
/// missing, sent more than once, empty, not ASCII or longer than 64 bytes. As a rate-limit key that is one
/// bucket shared by everybody without a usable address: too strict rather than too loose.
///
/// The proxy must **set** the header. One that passes on what the client sent lets anybody choose their
/// address. The text is not checked to be an address: parse it before using it as one.
pub fn client_ip(headers: &HeaderMap, header: &str) -> String {
    let mut sent = headers.get_all(header).iter();
    let only = match (sent.next(), sent.next()) {
        (Some(v), None) => v.to_str().ok(),
        _ => None,
    };
    only.map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .unwrap_or("unknown")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn only_one_plausible_value_counts() {
        let of = |values: &[&[u8]]| {
            let mut h = HeaderMap::new();
            for v in values {
                h.append("x-real-ip", HeaderValue::from_bytes(v).expect("header"));
            }
            client_ip(&h, "x-real-ip")
        };
        assert_eq!(of(&[b" 192.0.2.7 "]), "192.0.2.7");
        assert_eq!(of(&[b"2001:db8::7"]), "2001:db8::7");
        assert_eq!(of(&[&[b'1'; 64]]).len(), 64);
        let unusable: [&[&[u8]]; 5] = [
            &[],
            &[b"  "],
            &[&[b'1'; 65]],
            &[b"\xd9\xa1"],
            &[b"192.0.2.7", b"192.0.2.8"],
        ];
        for values in unusable {
            assert_eq!(of(values), "unknown", "{values:?}");
        }
    }
}
