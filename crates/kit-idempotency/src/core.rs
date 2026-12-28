//! The parts without a database: reading the header, telling whether two requests are the same, and ids from keys.

use std::fmt::Write as _;

use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The name of the header.
pub const HEADER: &str = "Idempotency-Key";
/// Marks an answer that was given before.
pub const REPLAYED_HEADER: &str = "Idempotent-Replayed";
/// The longest key, in bytes.
pub const MAX_KEY: usize = 255;

/// Why a request does not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Refusal {
    /// The route needs a key, and there is none.
    #[error("send an Idempotency-Key header with this request")]
    KeyRequired,
    /// The key is empty, too long, sent twice, or has other characters than visible ASCII.
    #[error("the Idempotency-Key must be 1 to 255 visible ASCII characters")]
    KeyInvalid,
    /// The key was used for another request.
    #[error("this Idempotency-Key was already used with another request")]
    KeyReused,
    /// The first request with the key has not ended.
    #[error("a request with this Idempotency-Key is still running, try again in a moment")]
    InProgress,
    /// The first request made its change, and its answer was lost.
    #[error(
        "a request with this Idempotency-Key has made its change, but its answer was lost: look the result up"
    )]
    ResultUnknown,
}

impl Refusal {
    /// All of them, for documents of an API.
    pub const ALL: [Self; 5] = [
        Self::KeyRequired,
        Self::KeyInvalid,
        Self::KeyReused,
        Self::InProgress,
        Self::ResultUnknown,
    ];

    /// The code for a program.
    pub const fn code(self) -> &'static str {
        match self {
            Self::KeyRequired => "idempotency_key_required",
            Self::KeyInvalid => "idempotency_key_invalid",
            Self::KeyReused => "idempotency_key_reused",
            Self::InProgress => "idempotency_in_progress",
            Self::ResultUnknown => "idempotency_result_unknown",
        }
    }

    /// The status of the answer.
    pub const fn status(self) -> u16 {
        match self {
            Self::KeyRequired | Self::KeyInvalid => 400,
            Self::KeyReused => 422,
            Self::InProgress | Self::ResultUnknown => 409,
        }
    }
}

/// The key in the values of the header [`HEADER`]. `None`: the client sent none.
///
/// # Errors
///
/// [`Refusal::KeyInvalid`]: it is malformed, or there are two.
pub fn key<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> Result<Option<&'a str>, Refusal> {
    let mut values = values.into_iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let well_formed = (1..=MAX_KEY).contains(&value.len())
        && value.iter().all(u8::is_ascii_graphic)
        && values.next().is_none();
    let key = std::str::from_utf8(value).ok().filter(|_| well_formed);
    key.map(Some).ok_or(Refusal::KeyInvalid)
}

/// [`key`] on a route that needs one.
///
/// # Errors
///
/// [`Refusal::KeyRequired`]: there is none. [`Refusal::KeyInvalid`]: it is malformed.
pub fn required_key<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> Result<&'a str, Refusal> {
    key(values)?.ok_or(Refusal::KeyRequired)
}

/// Tells one request from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// Of a request. `route` is the method and the template of the path, such as `POST /items/{id}`, never the address
    /// itself, and `params` what the address has in the place of the names. The order of names in an object does not count.
    pub fn of(route: &str, params: &Value, body: &Value) -> Self {
        let mut text = String::new();
        // An array tells where one part ends and the next begins.
        write_array(&mut text, [&Value::from(route), params, body]);
        Self(Sha256::digest(text).into())
    }

    /// Its bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// The value as JSON without spaces and with the names of every object in order.
pub fn canonical_json(value: &Value) -> String {
    let mut text = String::new();
    write_value(&mut text, value);
    text
}

fn write_value(text: &mut String, value: &Value) {
    match value {
        Value::Array(items) => write_array(text, items),
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_unstable_by_key(|(name, _)| *name);
            text.push('{');
            for (i, (name, value)) in fields.into_iter().enumerate() {
                if i > 0 {
                    text.push(',');
                }
                write_plain(text, &Value::from(name.as_str()));
                text.push(':');
                write_value(text, value);
            }
            text.push('}');
        }
        plain => write_plain(text, plain),
    }
}

fn write_array<'a>(text: &mut String, items: impl IntoIterator<Item = &'a Value>) {
    text.push('[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        write_value(text, item);
    }
    text.push(']');
}

fn write_plain(text: &mut String, value: &Value) {
    // Writing to a string does not fail.
    let _ = write!(text, "{value}");
}

/// The id that a key of `owner` stands for, always the same: a UUID from the SHA-1 of `<owner>\n<key>`, in the form of
/// version 5. A row that has it as its own unique key is not made twice, even when the claim of the key is long gone.
///
/// The scope is not part of it, for the form is fixed: give it an owner that works in one scope only, such as an access key.
/// For a person who works in several, the same key in two of them stands for the same id.
pub fn derived_uuid(owner: Uuid, key: &str) -> Uuid {
    let hash = Sha1::new()
        .chain_update(owner.hyphenated().to_string())
        .chain_update("\n")
        .chain_update(key)
        .finalize();
    let mut bytes = [0; 16];
    for (byte, hashed) in bytes.iter_mut().zip(hash) {
        *byte = hashed;
    }
    uuid::Builder::from_sha1_bytes(bytes).into_uuid()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_are_visible_ascii() {
        let longest = [b'k'; MAX_KEY];
        for good in [&b"a"[..], b"!~", &longest] {
            assert_eq!(key([good]).unwrap().unwrap().as_bytes(), good);
        }
        let too_long = [b'k'; MAX_KEY + 1];
        for bad in [
            &b""[..],
            b"a b",
            b" a",
            b"a\x7f",
            b"\0",
            &too_long,
            "کلید".as_bytes(),
            b"\xff",
        ] {
            assert_eq!(key([bad]), Err(Refusal::KeyInvalid), "{bad:?}");
        }
        assert_eq!(key([&b"a"[..], b"a"]), Err(Refusal::KeyInvalid));
        assert_eq!(key([]), Ok(None));
        assert_eq!(required_key([]), Err(Refusal::KeyRequired));
        assert_eq!(required_key([&b"a"[..]]), Ok("a"));
    }

    #[test]
    fn the_order_of_names_does_not_count() {
        let one: Value = serde_json::from_str(r#"{"b":[1,{"y":null,"x":"\n"}],"a":2.5}"#).unwrap();
        let two: Value = serde_json::from_str(r#"{"a":2.5,"b":[1,{"x":"\n","y":null}]}"#).unwrap();
        assert_eq!(
            canonical_json(&one),
            r#"{"a":2.5,"b":[1,{"x":"\n","y":null}]}"#
        );
        let params = json!({"id": "7"});
        let route = "POST /items/{id}";
        let first = Fingerprint::of(route, &params, &one);
        assert_eq!(first, Fingerprint::of(route, &params, &two));
        for other in [
            Fingerprint::of("PUT /items/{id}", &params, &one),
            Fingerprint::of(route, &json!({"id": "8"}), &one),
            Fingerprint::of(route, &params, &json!({"b": [{"y": null, "x": "\n"}, 1]})),
            Fingerprint::of(route, &one, &params),
        ] {
            assert_ne!(first, other);
        }
    }

    #[test]
    fn a_key_stands_for_one_id() {
        let owner = Uuid::from_u128(0x0192_4f3e_7a10_7c3b_9d55_0123_4567_89ab);
        let id = derived_uuid(owner, "order-1");
        assert_eq!(id.to_string(), "4ade3f75-1ecd-5de7-b9de-47dcda1ced23");
        assert_eq!(id.get_version_num(), 5);
        assert_ne!(id, derived_uuid(owner, "order-2"));
        assert_ne!(id, derived_uuid(Uuid::nil(), "order-1"));
    }

    #[test]
    fn every_refusal_has_a_code_of_its_own() {
        let mut codes = Refusal::ALL.map(Refusal::code).to_vec();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), Refusal::ALL.len());
        let statuses = Refusal::ALL.map(Refusal::status);
        assert_eq!(statuses, [400, 400, 422, 409, 409]);
    }
}
