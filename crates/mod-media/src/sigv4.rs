//! AWS Signature Version 4 for S3, written out (no AWS SDK): query-string presigning of
//! `UNSIGNED-PAYLOAD` requests, which is all the module needs (PUT/GET for browsers, HEAD, GET,
//! PUT and DELETE for the server). Checked against the published AWS test vectors in the tests below.

use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const SERVICE: &str = "s3";

type HmacSha256 = Hmac<Sha256>;

/// Longest validity SigV4 allows (seven days).
pub(crate) const MAX_EXPIRES_SECS: u32 = 604_800;

pub(crate) struct Credentials<'a> {
    pub access_key_id: &'a str,
    pub secret_key: &'a str,
    pub region: &'a str,
}

/// One request to presign. `path` is the raw (unencoded) absolute path, e.g. `/bucket/a b.txt`;
/// `host` includes the port when it is not the scheme's default.
pub(crate) struct Presign<'a> {
    pub method: &'a str,
    pub scheme: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    /// Extra query parameters (unencoded), e.g. `response-content-type`.
    pub query: &'a [(&'a str, &'a str)],
    /// Extra signed headers (name, value). The caller must send exactly these values. Each name once, and
    /// no runs of spaces inside a value: those would have to be merged for the signature.
    pub headers: &'a [(&'a str, &'a str)],
    pub expires_secs: u32,
    pub now: DateTime<Utc>,
}

/// The complete presigned URL.
pub(crate) fn presign(creds: &Credentials<'_>, req: &Presign<'_>) -> String {
    let amz_date = req.now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = &amz_date[..8];
    let scope = format!("{date}/{}/{SERVICE}/aws4_request", creds.region);

    // Signed headers: host plus the caller's, lower-cased, sorted by name.
    let mut headers: Vec<(String, String)> = vec![("host".into(), req.host.into())];
    headers.extend(
        req.headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_owned())),
    );
    headers.sort();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let credential = format!("{}/{scope}", creds.access_key_id);
    let expires = req.expires_secs.min(MAX_EXPIRES_SECS).to_string();
    let mut query: Vec<(String, String)> = req
        .query
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    query.extend([
        ("X-Amz-Algorithm".to_owned(), ALGORITHM.to_owned()),
        ("X-Amz-Credential".to_owned(), credential),
        ("X-Amz-Date".to_owned(), amz_date.clone()),
        ("X-Amz-Expires".to_owned(), expires),
        ("X-Amz-SignedHeaders".to_owned(), signed_headers.clone()),
    ]);
    let canonical_query = canonical_query(&query);
    let canonical_uri = uri_encode(req.path, false);

    let canonical = canonical_request(
        req.method,
        &canonical_uri,
        &canonical_query,
        &headers,
        &signed_headers,
        UNSIGNED_PAYLOAD,
    );
    let to_sign = string_to_sign(&amz_date, &scope, &canonical);
    let key = signing_key(creds.secret_key, date, creds.region);
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    format!(
        "{}://{}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}",
        req.scheme, req.host
    )
}

/// Query string in canonical form: keys and values encoded, sorted.
fn canonical_query(params: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// `headers` are (lower-case name, value) sorted by name; values are trimmed here.
pub(crate) fn canonical_request(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    headers: &[(String, String)],
    signed_headers: &str,
    payload_hash: &str,
) -> String {
    let block: String = headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{block}\n{signed_headers}\n{payload_hash}"
    )
}

pub(crate) fn string_to_sign(amz_date: &str, scope: &str, canonical_request: &str) -> String {
    format!(
        "{ALGORITHM}\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    )
}

pub(crate) fn signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, SERVICE.as_bytes());
    hmac(&k, b"aws4_request")
}

pub(crate) fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    // HMAC accepts keys of any length, so building the MAC cannot fail.
    let mut mac = HmacSha256::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// SigV4 URI encoding: everything except `A-Za-z0-9-._~` is `%XX` (upper-case); `/` stays when
/// `encode_slash` is false (paths).
pub(crate) fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            b'/' if !encode_slash => out.push('/'),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    // The example credentials from the AWS documentation (not real).
    const ACCESS: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EMPTY_SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn doc_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap()
    }

    /// "Authenticating requests: using query parameters", example "GET Object" presigned URL.
    #[test]
    fn aws_presigned_get_vector() {
        let url = presign(
            &Credentials {
                access_key_id: ACCESS,
                secret_key: SECRET,
                region: "us-east-1",
            },
            &Presign {
                method: "GET",
                scheme: "https",
                host: "examplebucket.s3.amazonaws.com",
                path: "/test.txt",
                query: &[],
                headers: &[],
                expires_secs: 86_400,
                now: doc_time(),
            },
        );
        assert_eq!(
            url,
            "https://examplebucket.s3.amazonaws.com/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    fn sign_headers(
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        payload_hash: &str,
    ) -> String {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let signed = headers
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canonical = canonical_request(method, uri, "", &headers, &signed, payload_hash);
        let scope = "20130524/us-east-1/s3/aws4_request";
        let to_sign = string_to_sign("20130524T000000Z", scope, &canonical);
        hex(&hmac(
            &signing_key(SECRET, "20130524", "us-east-1"),
            to_sign.as_bytes(),
        ))
    }

    /// Header-signed "GET Object" with a Range header.
    #[test]
    fn aws_get_object_header_vector() {
        let sig = sign_headers(
            "GET",
            "/test.txt",
            &[
                ("host", "examplebucket.s3.amazonaws.com"),
                ("range", "bytes=0-9"),
                ("x-amz-content-sha256", EMPTY_SHA),
                ("x-amz-date", "20130524T000000Z"),
            ],
            EMPTY_SHA,
        );
        assert_eq!(
            sig,
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    /// Header-signed "PUT Object": the key `test$file.text` needs encoding.
    #[test]
    fn aws_put_object_header_vector() {
        let body_hash = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
        assert_eq!(
            hex(&Sha256::digest(b"Welcome to Amazon S3.")),
            body_hash,
            "body hash of the documentation example"
        );
        let sig = sign_headers(
            "PUT",
            &uri_encode("/test$file.text", false),
            &[
                ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("host", "examplebucket.s3.amazonaws.com"),
                ("x-amz-content-sha256", body_hash),
                ("x-amz-date", "20130524T000000Z"),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
            body_hash,
        );
        assert_eq!(
            sig,
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn uri_encoding_rules() {
        assert_eq!(uri_encode("a b/c+d~e.f-g_h", false), "a%20b/c%2Bd~e.f-g_h");
        assert_eq!(uri_encode("a/b", true), "a%2Fb");
        assert_eq!(uri_encode("é", true), "%C3%A9");
        assert_eq!(uri_encode("test$file.text", false), "test%24file.text");
    }

    #[test]
    fn extra_headers_and_query_are_signed_and_sorted() {
        let creds = Credentials {
            access_key_id: ACCESS,
            secret_key: SECRET,
            region: "garage",
        };
        let url = presign(
            &creds,
            &Presign {
                method: "PUT",
                scheme: "http",
                host: "127.0.0.1:23900",
                path: "/bucket/a.png",
                query: &[("response-content-type", "image/png")],
                headers: &[("Content-Type", "image/png"), ("content-length", "12")],
                expires_secs: 600,
                now: doc_time(),
            },
        );
        assert!(url.starts_with("http://127.0.0.1:23900/bucket/a.png?"));
        assert!(url.contains("X-Amz-SignedHeaders=content-length%3Bcontent-type%3Bhost"));
        assert!(url.contains("response-content-type=image%2Fpng"));
        assert!(url.contains("X-Amz-Expires=600"));
        // Changing a signed header value changes the signature.
        let other = presign(
            &creds,
            &Presign {
                method: "PUT",
                scheme: "http",
                host: "127.0.0.1:23900",
                path: "/bucket/a.png",
                query: &[("response-content-type", "image/png")],
                headers: &[("Content-Type", "image/png"), ("content-length", "13")],
                expires_secs: 600,
                now: doc_time(),
            },
        );
        assert_ne!(url, other);
    }

    #[test]
    fn expiry_is_capped() {
        let url = presign(
            &Credentials {
                access_key_id: ACCESS,
                secret_key: SECRET,
                region: "r",
            },
            &Presign {
                method: "GET",
                scheme: "https",
                host: "h",
                path: "/k",
                query: &[],
                headers: &[],
                expires_secs: u32::MAX,
                now: doc_time(),
            },
        );
        assert!(url.contains("X-Amz-Expires=604800"));
    }
}
