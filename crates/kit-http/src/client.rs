//! Who sent a request, as the reverse proxy says.

use std::net::IpAddr;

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

/// The client as a rate limit counts it: the address itself for IPv4, also when it is written as IPv6, and the /64
/// network for IPv6, of which one customer has the whole. Text that is no address counts as it is.
#[must_use]
pub fn client_network(address: &str) -> String {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => format!("{:x?}", &v6.segments()[..4]),
        },
        Ok(v4) => v4.to_string(),
        Err(_) => address.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn an_ipv6_customer_is_one_client() {
        let same = client_network("2001:db8:1:2::1");
        assert_eq!(client_network("2001:db8:1:2:ffff::9"), same);
        assert_ne!(client_network("2001:db8:1:3::1"), same);
        assert_eq!(client_network("::ffff:192.0.2.1"), "192.0.2.1");
        assert_eq!(client_network("192.0.2.1"), "192.0.2.1");
        assert_eq!(client_network("unknown"), "unknown");
    }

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
