//! ID token verification: the key cache, the signature and the claims.

use super::*;

#[derive(Clone)]
struct Jwk {
    kid: String,
    n: Vec<u8>,
    e: Vec<u8>,
}

#[derive(Default)]
struct JwksCache {
    keys: Vec<Jwk>,
    fetched_at: Option<Instant>,
    fresh_until: Option<Instant>,
    /// Google is not asked again before this.
    next_attempt: Option<Instant>,
}

/// Seconds before another try after a failed fetch, when the configured interval is longer: one
/// lost request must not stop every sign-in for that long.
const RETRY_SECS: u64 = 3;

/// Google configuration, outbound client and the key cache (held in `Auth`).
pub(crate) struct GoogleState {
    pub(super) cfg: GoogleConfig,
    pub(super) http: Arc<dyn GoogleHttp>,
    jwks: Mutex<JwksCache>,
    /// Held while the keys are fetched: sign-ins that arrive meanwhile wait for them.
    fetching: tokio::sync::Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl GoogleState {
    pub(crate) fn new(cfg: GoogleConfig, http: Arc<dyn GoogleHttp>) -> Self {
        Self {
            cfg,
            http,
            jwks: Mutex::new(JwksCache::default()),
            fetching: tokio::sync::Mutex::new(()),
        }
    }

    /// The key from the cache while the cache is fresh.
    fn fresh_key(&self, kid: &str) -> Option<Jwk> {
        let c = lock(&self.jwks);
        c.fresh_until
            .filter(|t| Instant::now() < *t)
            .and_then(|_| c.keys.iter().find(|k| k.kid == kid).cloned())
    }

    /// The signing key for `kid`: from the cache while it is fresh, otherwise (also for an
    /// unknown `kid`, i.e. rotation) from Google. Google is contacted at most once per
    /// `jwks_min_refetch_secs`, or once per [`RETRY_SECS`] while fetches fail or are cut off.
    async fn key_for(&self, kid: &str) -> Result<Jwk, &'static str> {
        if let Some(k) = self.fresh_key(kid) {
            return Ok(k);
        }
        let _fetching = self.fetching.lock().await;
        // Another sign-in may have fetched the keys while this one waited.
        if let Some(k) = self.fresh_key(kid) {
            return Ok(k);
        }
        let now = Instant::now();
        let min_refetch = StdDuration::from_secs(self.cfg.jwks_min_refetch_secs);
        let retry = min_refetch.min(StdDuration::from_secs(RETRY_SECS));
        let fetch = {
            let mut c = lock(&self.jwks);
            let allowed = c.next_attempt.is_none_or(|t| now >= t);
            if allowed {
                // The short pause first: when the browser hangs up, this future ends inside the fetch.
                c.next_attempt = Some(now + retry);
            }
            allowed
        };
        if fetch {
            match self.fetch_jwks().await {
                Ok((keys, ttl)) => {
                    let mut c = lock(&self.jwks);
                    c.next_attempt = Some(now + min_refetch);
                    c.keys = keys;
                    c.fetched_at = Some(Instant::now());
                    c.fresh_until = Some(Instant::now() + StdDuration::from_secs(ttl));
                    return c
                        .keys
                        .iter()
                        .find(|k| k.kid == kid)
                        .cloned()
                        .ok_or("unknown_kid");
                }
                Err(reason) => {
                    tracing::warn!(reason, "google jwks fetch failed");
                    lock(&self.jwks).next_attempt = Some(Instant::now() + retry);
                }
            }
        }
        // Throttled or Google unreachable: a stale set may still know the key.
        let c = lock(&self.jwks);
        let usable = c
            .fetched_at
            .is_some_and(|t| now.duration_since(t) < MAX_STALE);
        usable
            .then(|| c.keys.iter().find(|k| k.kid == kid).cloned())
            .flatten()
            .ok_or("unknown_kid")
    }

    async fn fetch_jwks(&self) -> Result<(Vec<Jwk>, u64), &'static str> {
        let reply = self
            .http
            .get(&self.cfg.jwks_uri)
            .await
            .map_err(|_| "transport")?;
        if reply.status != 200 {
            return Err("status");
        }
        let doc: Value = serde_json::from_slice(&reply.body).map_err(|_| "json")?;
        let keys: Vec<Jwk> = doc["keys"]
            .as_array()
            .ok_or("shape")?
            .iter()
            .filter_map(parse_jwk)
            .collect();
        if keys.is_empty() {
            return Err("no_keys");
        }
        let ttl = reply.max_age.unwrap_or(DEFAULT_TTL).clamp(MIN_TTL, MAX_TTL);
        Ok((keys, ttl))
    }
}

/// An RSA signing key (`RS256` or no `alg`, `use` = `sig` or absent) with its `kid`.
fn parse_jwk(v: &Value) -> Option<Jwk> {
    if v["kty"].as_str()? != "RSA" {
        return None;
    }
    if v["alg"].as_str().is_some_and(|a| a != "RS256")
        || v["use"].as_str().is_some_and(|u| u != "sig")
    {
        return None;
    }
    Some(Jwk {
        kid: v["kid"].as_str()?.to_owned(),
        n: URL_SAFE_NO_PAD.decode(v["n"].as_str()?).ok()?,
        e: URL_SAFE_NO_PAD.decode(v["e"].as_str()?).ok()?,
    })
}

/// A token split into the signed part, its signature and the decoded header and claims.
struct Parts<'a> {
    signing_input: &'a str,
    signature: Vec<u8>,
    header: Value,
    claims: Value,
}

fn split_token(token: &str) -> Result<Parts<'_>, &'static str> {
    if token.len() > MAX_TOKEN_LEN {
        return Err("too_long");
    }
    let mut it = token.split('.');
    let (Some(h), Some(c), Some(s), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return Err("malformed");
    };
    let dec = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| "malformed");
    let json = |bytes: Vec<u8>| serde_json::from_slice::<Value>(&bytes).map_err(|_| "malformed");
    let signing_input = &token[..h.len() + 1 + c.len()];
    Ok(Parts {
        signing_input,
        signature: dec(s)?,
        header: json(dec(h)?)?,
        claims: json(dec(c)?)?,
    })
}

/// What a verified ID token tells us.
#[derive(Debug)]
pub(crate) struct Verified {
    pub sub: String,
    pub email: String,
    /// Google hosts the address, so its word that the person owns it today counts. For any other
    /// address the check may be years old, and the address somebody else's by now.
    pub email_hosted: bool,
    pub name: Option<String>,
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

/// Claim checks (the signature is already verified). `Err` is a short reason for the log.
fn check_claims(
    claims: &Value,
    client_id: &str,
    nonce_matches: impl Fn(&str) -> bool,
    now: i64,
) -> Result<Verified, &'static str> {
    if !matches!(
        claims["iss"].as_str(),
        Some("https://accounts.google.com" | "accounts.google.com")
    ) {
        return Err("iss");
    }
    let aud_ok = match &claims["aud"] {
        Value::String(a) => a == client_id,
        Value::Array(list) => {
            list.iter().any(|a| a.as_str() == Some(client_id))
                && (list.len() == 1 || claims["azp"].as_str() == Some(client_id))
        }
        _ => false,
    };
    if !aud_ok {
        return Err("aud");
    }
    // `azp`, when present, must be us even for a single audience.
    if claims["azp"].as_str().is_some_and(|a| a != client_id) {
        return Err("azp");
    }
    let exp = int(&claims["exp"]).ok_or("exp")?;
    if exp <= now - SKEW_SECONDS {
        return Err("expired");
    }
    let iat = int(&claims["iat"]).ok_or("iat")?;
    if iat > now + SKEW_SECONDS {
        return Err("iat_future");
    }
    if let Some(nbf) = claims.get("nbf").and_then(int)
        && nbf > now + SKEW_SECONDS
    {
        return Err("nbf");
    }
    match claims["nonce"].as_str() {
        Some(n) if nonce_matches(n) => {}
        _ => return Err("nonce"),
    }
    let sub = claims["sub"].as_str().ok_or("sub")?;
    if sub.is_empty() || sub.len() > 255 {
        return Err("sub");
    }
    let verified = match &claims["email_verified"] {
        Value::Bool(b) => *b,
        Value::String(s) => s == "true",
        _ => false,
    };
    if !verified {
        return Err("email_unverified");
    }
    let email = claims["email"]
        .as_str()
        .and_then(crate::normalize_email)
        .ok_or("email")?;
    let hosted_domain = claims["hd"].as_str().is_some_and(|d| !d.is_empty());
    let email_hosted = hosted_domain
        || ["@gmail.com", "@googlemail.com"]
            .iter()
            .any(|d| email.ends_with(d));
    Ok(Verified {
        sub: sub.to_owned(),
        email,
        email_hosted,
        name: claims["name"].as_str().and_then(crate::me::provider_name),
    })
}

impl GoogleState {
    /// Full verification of an ID token: header, signature, then claims.
    pub(super) async fn verify_id_token(
        &self,
        token: &str,
        nonce_matches: impl Fn(&str) -> bool,
    ) -> Result<Verified, &'static str> {
        let parts = split_token(token)?;
        // Only RS256: `none`, HMAC and everything else is refused before any key is looked at.
        if parts.header["alg"].as_str() != Some("RS256") {
            return Err("alg");
        }
        let kid = parts.header["kid"].as_str().ok_or("kid")?;
        let key = self.key_for(kid).await?;
        RsaPublicKeyComponents {
            n: &key.n,
            e: &key.e,
        }
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            parts.signing_input.as_bytes(),
            &parts.signature,
        )
        .map_err(|_| "signature")?;
        check_claims(
            &parts.claims,
            &self.cfg.client_id,
            nonce_matches,
            Utc::now().timestamp(),
        )
    }
}
