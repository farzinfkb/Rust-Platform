//! Storage configuration from environment variables (names in docs/rebuild/env.md).

use std::fmt;

use kit_egress::{Secret, Url};

/// Where objects live and how they are addressed. Present only when every variable is set.
#[derive(Clone)]
pub struct MediaConfig {
    /// S3 endpoint browsers reach (presigned URLs point here), no trailing slash, no path.
    pub endpoint: Url,
    /// S3 endpoint the server itself uses for HEAD and DELETE (defaults to `endpoint`).
    pub internal_endpoint: Url,
    pub region: String,
    pub bucket_public: String,
    pub bucket_private: String,
    pub access_key_id: String,
    pub secret_key: Secret,
    /// Base URL under which the public bucket's objects are served (no trailing slash): the
    /// permanent URL of an object is `<base>/<object key>`.
    pub public_base_url: String,
}

impl fmt::Debug for MediaConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaConfig")
            .field("endpoint", &self.endpoint.as_str())
            .field("region", &self.region)
            .field("bucket_public", &self.bucket_public)
            .field("bucket_private", &self.bucket_private)
            .finish_non_exhaustive()
    }
}

/// Variable names read by [`MediaConfig::from_lookup`].
const REQUIRED: [&str; 6] = [
    "MEDIA_S3_ENDPOINT",
    "MEDIA_S3_BUCKET_PUBLIC",
    "MEDIA_S3_BUCKET_PRIVATE",
    "MEDIA_S3_ACCESS_KEY_ID",
    "MEDIA_S3_SECRET_KEY",
    "MEDIA_PUBLIC_BASE_URL",
];

impl MediaConfig {
    /// `Ok(None)` when none of the required variables is set (media disabled). Setting only some
    /// of them is an error, so a typo cannot silently turn media off. In production the
    /// browser-facing URLs must be `https` (a page cannot PUT to plain http).
    pub fn from_lookup(
        var: &dyn Fn(&str) -> Option<String>,
        production: bool,
    ) -> Result<Option<Self>, String> {
        let set: Vec<&str> = REQUIRED
            .iter()
            .copied()
            .filter(|k| var(k).is_some())
            .collect();
        if set.is_empty() {
            return Ok(None);
        }
        if let Some(missing) = REQUIRED.iter().find(|k| !set.contains(k)) {
            return Err(format!(
                "media storage is partly configured: {missing} is not set (set all of {} or none)",
                REQUIRED.join(", ")
            ));
        }
        let get = |k: &str| var(k).map(|v| v.trim().to_owned()).unwrap_or_default();
        let endpoint = parse_endpoint("MEDIA_S3_ENDPOINT", &get("MEDIA_S3_ENDPOINT"), production)?;
        let internal_endpoint = match var("MEDIA_S3_INTERNAL_ENDPOINT") {
            Some(v) => parse_endpoint("MEDIA_S3_INTERNAL_ENDPOINT", v.trim(), false)?,
            None => endpoint.clone(),
        };
        let bucket_public = bucket("MEDIA_S3_BUCKET_PUBLIC", &get("MEDIA_S3_BUCKET_PUBLIC"))?;
        let bucket_private = bucket("MEDIA_S3_BUCKET_PRIVATE", &get("MEDIA_S3_BUCKET_PRIVATE"))?;
        if bucket_public == bucket_private {
            return Err("MEDIA_S3_BUCKET_PUBLIC and MEDIA_S3_BUCKET_PRIVATE must differ".into());
        }
        let base = get("MEDIA_PUBLIC_BASE_URL")
            .trim_end_matches('/')
            .to_owned();
        let parsed = Url::parse(&base).map_err(|_| "MEDIA_PUBLIC_BASE_URL is not a valid URL")?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("MEDIA_PUBLIC_BASE_URL must be an http(s) URL".into());
        }
        if production && parsed.scheme() != "https" {
            return Err("MEDIA_PUBLIC_BASE_URL must be https in production and staging".into());
        }
        Ok(Some(Self {
            endpoint,
            internal_endpoint,
            region: var("MEDIA_S3_REGION")
                .map_or_else(|| "garage".to_owned(), |r| r.trim().to_owned()),
            bucket_public,
            bucket_private,
            access_key_id: get("MEDIA_S3_ACCESS_KEY_ID"),
            secret_key: Secret::new(get("MEDIA_S3_SECRET_KEY")),
            public_base_url: base,
        }))
    }

    /// The permanent URL of an object in the public bucket.
    pub fn public_url(&self, object_key: &str) -> String {
        format!("{}/{object_key}", self.public_base_url)
    }
}

fn parse_endpoint(name: &str, value: &str, require_https: bool) -> Result<Url, String> {
    let url = Url::parse(value.trim_end_matches('/'))
        .map_err(|_| format!("{name} is not a valid URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!("{name} must be an http(s) URL"));
    }
    if !url.path().trim_matches('/').is_empty() || url.query().is_some() {
        return Err(format!("{name} must be an origin without a path"));
    }
    if require_https && url.scheme() != "https" {
        return Err(format!("{name} must be https in production and staging"));
    }
    Ok(url)
}

fn bucket(name: &str, value: &str) -> Result<String, String> {
    let ok = (3..=63).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    if ok {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "{name} must be 3-63 characters of a-z, 0-9, `-` and `.`"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| m.get(k).cloned()
    }

    const FULL: &[(&str, &str)] = &[
        ("MEDIA_S3_ENDPOINT", "https://s3.example.test/"),
        ("MEDIA_S3_BUCKET_PUBLIC", "media-public"),
        ("MEDIA_S3_BUCKET_PRIVATE", "media-private"),
        ("MEDIA_S3_ACCESS_KEY_ID", "GKexample"),
        ("MEDIA_S3_SECRET_KEY", "shh-secret"),
        ("MEDIA_PUBLIC_BASE_URL", "https://cdn.example.test/"),
    ];

    #[test]
    fn nothing_set_is_disabled() {
        assert!(
            MediaConfig::from_lookup(&lookup(&[]), true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn full_config_parses_with_defaults() {
        let c = MediaConfig::from_lookup(&lookup(FULL), true)
            .unwrap()
            .unwrap();
        assert_eq!(c.region, "garage");
        assert_eq!(c.endpoint.as_str(), "https://s3.example.test/");
        assert_eq!(c.internal_endpoint, c.endpoint);
        assert_eq!(
            c.public_url("avatar/x.png"),
            "https://cdn.example.test/avatar/x.png"
        );
        assert!(!format!("{c:?}").contains("shh-secret"));
    }

    #[test]
    fn partial_config_is_an_error_naming_the_missing_variable() {
        let err = MediaConfig::from_lookup(&lookup(&FULL[..5]), false).unwrap_err();
        assert!(err.contains("MEDIA_PUBLIC_BASE_URL"), "{err}");
    }

    #[test]
    fn production_requires_https_and_distinct_buckets() {
        let mut http = FULL.to_vec();
        http[0] = ("MEDIA_S3_ENDPOINT", "http://127.0.0.1:23900");
        assert!(MediaConfig::from_lookup(&lookup(&http), true).is_err());
        assert!(
            MediaConfig::from_lookup(&lookup(&http), false)
                .unwrap()
                .is_some()
        );
        let mut same = FULL.to_vec();
        same[2] = ("MEDIA_S3_BUCKET_PRIVATE", "media-public");
        assert!(MediaConfig::from_lookup(&lookup(&same), false).is_err());
    }

    #[test]
    fn endpoint_with_a_path_or_bad_bucket_is_refused() {
        let mut p = FULL.to_vec();
        p[0] = ("MEDIA_S3_ENDPOINT", "https://s3.example.test/prefix");
        assert!(MediaConfig::from_lookup(&lookup(&p), true).is_err());
        let mut b = FULL.to_vec();
        b[1] = ("MEDIA_S3_BUCKET_PUBLIC", "Bad_Bucket");
        assert!(MediaConfig::from_lookup(&lookup(&b), true).is_err());
    }

    #[test]
    fn internal_endpoint_may_be_plain_http_in_production() {
        let mut v = FULL.to_vec();
        v.push(("MEDIA_S3_INTERNAL_ENDPOINT", "http://127.0.0.1:23900"));
        let c = MediaConfig::from_lookup(&lookup(&v), true)
            .unwrap()
            .unwrap();
        assert_eq!(c.internal_endpoint.as_str(), "http://127.0.0.1:23900/");
    }
}
