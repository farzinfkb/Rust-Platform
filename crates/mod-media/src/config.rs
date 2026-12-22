//! Storage configuration from environment variables (names at [`MediaConfig::from_lookup`]).

use std::fmt;

use kit_egress::{Secret, Url};

/// Where objects live and how they are addressed. Present only when every variable is set.
#[derive(Clone)]
pub struct MediaConfig {
    /// S3 endpoint browsers reach (presigned URLs point here), no trailing slash, no path.
    pub endpoint: Url,
    /// S3 endpoint of the server's own calls: checking and deleting objects, and moving the bytes of
    /// imports and renditions (`MEDIA_S3_INTERNAL_ENDPOINT`, default `endpoint`).
    pub internal_endpoint: Url,
    /// Region named in request signatures (`MEDIA_S3_REGION`, default `garage`).
    pub region: String,
    /// Bucket of [`Visibility::Public`](crate::Visibility) objects.
    pub bucket_public: String,
    /// Bucket of [`Visibility::Private`](crate::Visibility) objects; differs from `bucket_public`
    /// when loaded from the environment.
    pub bucket_private: String,
    /// Id of the S3 access key that signs every storage URL.
    pub access_key_id: String,
    /// Secret of that access key; redacted from `Debug` output.
    pub secret_key: Secret,
    /// Base URL under which the public bucket's objects are served (no trailing slash): the
    /// permanent URL of an object is `<base>/<object key>`.
    pub public_base_url: String,
    /// Upload URLs cannot overwrite an object (`If-None-Match: *`). Off by default
    /// (`MEDIA_S3_CONDITIONAL_PUT`): it needs a store with conditional writes and a CORS rule that
    /// allows the `If-None-Match` header.
    ///
    /// * Off: until the upload URL expires (10 minutes after it was issued) its holder can replace
    ///   the file, also after `complete` checked it. The new file has the announced type and
    ///   length, but nobody looks at its content again.
    /// * On: the first upload stays, so what `complete` checked is what readers get.
    /// * Either way the URL can store the object again once it was deleted. [`CLEANUP_JOB`]
    ///   removes that copy after the URL expired.
    ///
    /// [`CLEANUP_JOB`]: crate::CLEANUP_JOB
    pub conditional_put: bool,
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
    /// Reads the configuration through `var` (a variable's value by name). `Ok(None)` when none of
    /// the required variables is set (media disabled). A blank value counts as not set.
    ///
    /// * Required: `MEDIA_S3_ENDPOINT`, `MEDIA_S3_BUCKET_PUBLIC`, `MEDIA_S3_BUCKET_PRIVATE`,
    ///   `MEDIA_S3_ACCESS_KEY_ID`, `MEDIA_S3_SECRET_KEY`, `MEDIA_PUBLIC_BASE_URL`.
    /// * Optional: `MEDIA_S3_INTERNAL_ENDPOINT`, `MEDIA_S3_REGION`, `MEDIA_S3_CONDITIONAL_PUT`.
    ///
    /// # Errors
    ///
    /// A message naming the variable (never a value of a secret) when:
    ///
    /// * only some of the required variables are set, so a typo cannot silently turn media off;
    /// * an endpoint or the public base URL is not an `http(s)` URL, an endpoint has a path, or
    ///   the public base URL has a query or a fragment;
    /// * `production` is set and `MEDIA_S3_ENDPOINT` or `MEDIA_PUBLIC_BASE_URL` is not `https` (a
    ///   page cannot PUT to plain http);
    /// * a bucket name is not 3 to 63 characters of `a-z`, `0-9`, `-` and `.`, or both are the same;
    /// * `MEDIA_S3_CONDITIONAL_PUT` is not `0`, `1`, `false` or `true`.
    pub fn from_lookup(
        var: &dyn Fn(&str) -> Option<String>,
        production: bool,
    ) -> Result<Option<Self>, String> {
        let var = |k: &str| var(k).filter(|v| !v.trim().is_empty());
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
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err("MEDIA_PUBLIC_BASE_URL must have no query and no fragment".into());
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
            conditional_put: match var("MEDIA_S3_CONDITIONAL_PUT").as_deref().map(str::trim) {
                None | Some("0" | "false") => false,
                Some("1" | "true") => true,
                Some(_) => return Err("MEDIA_S3_CONDITIONAL_PUT must be 0 or 1".into()),
            },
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
    fn the_public_base_url_takes_a_path_but_no_query() {
        let with = |url| {
            let mut vars = FULL.to_vec();
            vars[5] = ("MEDIA_PUBLIC_BASE_URL", url);
            MediaConfig::from_lookup(&lookup(&vars), true)
        };
        let c = with("https://cdn.example.test/files/").unwrap().unwrap();
        assert_eq!(
            c.public_url("a.png"),
            "https://cdn.example.test/files/a.png"
        );
        assert!(with("https://cdn.example.test/?v=1").is_err());
        assert!(with("https://cdn.example.test/#x").is_err());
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

    #[test]
    fn a_blank_value_counts_as_not_set() {
        for name in REQUIRED {
            let vars: Vec<(&str, &str)> = FULL
                .iter()
                .map(|(k, v)| (*k, if *k == name { "  " } else { *v }))
                .collect();
            let e = MediaConfig::from_lookup(&lookup(&vars), true).unwrap_err();
            assert!(e.contains(&format!("{name} is not set")), "{e}");
        }
        let all: Vec<(&str, &str)> = FULL.iter().map(|(k, _)| (*k, "")).collect();
        assert!(
            MediaConfig::from_lookup(&lookup(&all), true)
                .unwrap()
                .is_none()
        );
        let mut region = FULL.to_vec();
        region.push(("MEDIA_S3_REGION", ""));
        let cfg = MediaConfig::from_lookup(&lookup(&region), true)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.region, "garage");
    }
}
