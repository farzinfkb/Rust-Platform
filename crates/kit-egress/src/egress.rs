//! Client pool, request builder, failover and health tracking.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use bytes::Bytes;
use reqwest::{
    Client, Method, Proxy, Response, Url,
    header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHORIZATION},
    redirect,
};
use tracing::{Instrument, field, info_span, warn};

use crate::{
    breaker::BreakerState,
    config::{BreakerConfig, ConfigError, DIRECT, EgressConfig, MAX_COOLDOWN_SECS, RelayConfig},
    public::{Lookup, PublicResolver, host_may_be_public, is_not_public, system_lookup},
    rules::{Policy, RuleSet, normalize_host},
    secret::Secret,
};

/// Why an attempt failed (coarse; safe to log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Could not connect (including connect timeout and proxy tunnel refusal).
    Connect,
    /// The overall request timeout elapsed after connecting: the time for connecting is always
    /// shorter, so a dead route is a [`ErrorKind::Connect`].
    Timeout,
    /// Any other failure, such as a connection dropped mid-exchange; also reported for errors
    /// raised before anything was sent.
    Other,
}

impl ErrorKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Timeout => "timeout",
            Self::Other => "other",
        }
    }
}

/// Why a request or client could not be produced. An HTTP error status is not an error here: it
/// arrives as a normal response.
#[derive(Debug, thiserror::Error)]
pub enum EgressError {
    /// The request was refused before sending: the URL does not parse, is not `http(s)`, has no
    /// host, or names a host that is not public, or resolves to no public address, on a
    /// [`EgressRequest::public_only`] request. Holds a fixed reason, never the URL.
    #[error("invalid url: {0}")]
    InvalidUrl(&'static str),
    /// The HTTP client for a route could not be constructed.
    #[error("could not build http client for route `{route}`")]
    ClientBuild {
        /// `direct` or the relay name.
        route: String,
        /// The builder's error, stripped of any URL.
        #[source]
        source: reqwest::Error,
    },
    /// The request failed on the last route that was tried.
    #[error("request via route `{route}` failed ({})", kind.as_str())]
    Transport {
        /// `direct` or the relay name.
        route: String,
        /// Coarse cause, the same value as [`EgressError::kind`].
        kind: ErrorKind,
        /// The underlying error, stripped of its URL.
        #[source]
        source: reqwest::Error,
    },
}

impl EgressError {
    /// The coarse cause; [`ErrorKind::Other`] for every variant but [`EgressError::Transport`].
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Transport { kind, .. } => *kind,
            _ => ErrorKind::Other,
        }
    }
}

/// Snapshot of a tracked failure scope (a relay, or one destination behind a route).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHealth {
    /// What the breaker tracks: a relay name when the relay itself cannot be reached, or
    /// `route@host` (`direct@example.com`, `relay-a@example.com:8443` for a port other than 443) when
    /// one destination cannot be reached through that route.
    pub scope: String,
    /// Connect failures since the last response through this scope.
    pub consecutive_failures: u32,
    /// `true` while the scope is being skipped. `false` below the threshold and after the cooldown.
    pub open: bool,
}

enum RouteKind {
    Direct,
    Relay {
        url: Url,
        username: Option<Secret>,
        password: Option<Secret>,
    },
}

struct Route {
    name: String,
    kind: RouteKind,
}

struct Inner {
    routes: Vec<Route>,
    rules: RuleSet,
    breaker_cfg: BreakerConfig,
    clients: Mutex<HashMap<ClientKey, Client>>,
    /// Only failing scopes have an entry; a success removes it.
    breakers: Mutex<HashMap<Scope, BreakerState>>,
    /// Name resolution of `public_only` requests on the direct route.
    lookup: Lookup,
}

/// What a pooled client was built for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ClientKey {
    route: usize,
    connect_timeout: Duration,
    public_only: bool,
    http1_only: bool,
}

/// What one breaker covers: a route index and one [`destination`] behind it, or the whole relay
/// (`None`).
type Scope = (usize, Option<String>);

/// Cheap to clone; share one instance per process.
///
/// Holds the rules, the pooled clients and the breaker state; clones share all three.
///
/// ```no_run
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// use kit_egress::{Egress, EgressConfig, ResponseExt};
///
/// // The default configuration connects directly to every host.
/// let egress = Egress::new(EgressConfig::default())?;
/// let response = egress.get("https://example.com/feed")?.public_only().send().await?;
/// let body = response.bytes_capped(64 * 1024).await?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Egress {
    inner: Arc<Inner>,
}

impl fmt::Debug for Egress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.inner.routes.iter().map(|r| r.name.as_str()).collect();
        f.debug_struct("Egress").field("routes", &names).finish()
    }
}

/// Longest wait for the TCP connection that tells a dead relay from a dead destination.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Failure scopes kept before the closed ones are forgotten.
const MAX_SCOPES: usize = 1_024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn parse_relay(r: &RelayConfig) -> Result<Url, ConfigError> {
    let bad = |reason| ConfigError::InvalidRelay {
        name: r.name.clone(),
        reason,
    };
    let url = Url::parse(&r.url).map_err(|_| bad("url is not valid"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad("url scheme must be http or https"));
    }
    if url.host_str().is_none() {
        return Err(bad("url has no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("credentials must use username/password, not the url"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("url must not have a query or fragment"));
    }
    if r.password.is_some() && r.username.is_none() {
        return Err(bad("password given without username"));
    }
    Ok(url)
}

impl Egress {
    /// Validates `config` and builds the route table. No connection is made and no client is built
    /// yet.
    ///
    /// # Errors
    ///
    /// Any [`ConfigError`]: a bad relay, route list, host pattern, timeout or breaker setting.
    pub fn new(config: EgressConfig) -> Result<Self, ConfigError> {
        let mut routes = vec![Route {
            name: DIRECT.to_owned(),
            kind: RouteKind::Direct,
        }];
        let mut index: HashMap<String, usize> = HashMap::from([(DIRECT.to_owned(), 0)]);
        for relay in &config.relays {
            if relay.name.is_empty() || relay.name == DIRECT {
                return Err(ConfigError::ReservedRelayName(relay.name.clone()));
            }
            let url = parse_relay(relay)?;
            if index.insert(relay.name.clone(), routes.len()).is_some() {
                return Err(ConfigError::DuplicateRelay(relay.name.clone()));
            }
            routes.push(Route {
                name: relay.name.clone(),
                kind: RouteKind::Relay {
                    url,
                    username: relay.username.clone(),
                    password: relay.password.clone(),
                },
            });
        }
        if config.breaker.failure_threshold == 0 {
            return Err(ConfigError::ZeroThreshold);
        }
        if config.breaker.cooldown_secs > MAX_COOLDOWN_SECS {
            return Err(ConfigError::CooldownTooLong);
        }
        let rules = RuleSet::build(&config.rules, &config.default, &index)?;
        Ok(Self {
            inner: Arc::new(Inner {
                routes,
                rules,
                breaker_cfg: config.breaker,
                clients: Mutex::default(),
                breakers: Mutex::default(),
                lookup: system_lookup,
            }),
        })
    }

    /// The reused `reqwest::Client` for the first currently-healthy route of
    /// `host`'s rule. Requests made directly with it get **no failover**; prefer
    /// [`Egress::request`] unless a library needs a raw client.
    ///
    /// **Never use it for a URL a user or a third party chose.** The client connects to any
    /// address, private ones included: the check of [`EgressRequest::public_only`] is not part of
    /// it. It also sends every request along the route of `host`, whatever host the request names.
    ///
    /// **Set a timeout on each request.** Only the rule's connect timeout is built in; `timeout_ms` is
    /// applied by [`Egress::request`], so without one a server that never answers is waited for forever.
    ///
    /// # Errors
    ///
    /// [`EgressError::ClientBuild`] if the client of the chosen route cannot be built.
    pub fn client_for(&self, host: &str) -> Result<Client, EgressError> {
        let host = normalize_host(host);
        let policy = self.inner.rules.lookup(&host);
        // The host is also its name as a destination on port 443, which such a client is mostly for.
        let route = self.inner.candidates(policy, &host, Instant::now())[0];
        self.inner.client(ClientKey {
            route,
            connect_timeout: policy.connect_timeout,
            public_only: false,
            http1_only: false,
        })
    }

    /// Names of the routes (in order) that `host` would use.
    pub fn routes_for(&self, host: &str) -> Vec<String> {
        let host = normalize_host(host);
        self.inner
            .rules
            .lookup(&host)
            .routes
            .iter()
            .map(|&i| self.inner.routes[i].name.clone())
            .collect()
    }

    /// Starts a request; nothing is sent until [`EgressRequest::send`].
    ///
    /// # Errors
    ///
    /// [`EgressError::InvalidUrl`] if `url` does not parse, is not `http` or `https`, or has no
    /// host.
    pub fn request(&self, method: Method, url: &str) -> Result<EgressRequest, EgressError> {
        let url = Url::parse(url).map_err(|_| EgressError::InvalidUrl("not a valid url"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(EgressError::InvalidUrl("scheme must be http or https"));
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(EgressError::InvalidUrl("missing host"));
        }
        Ok(EgressRequest {
            egress: self.clone(),
            method,
            url,
            headers: HeaderMap::new(),
            body: None,
            timeout: None,
            retryable: false,
            public_only: false,
            http1_only: false,
        })
    }

    /// [`Egress::request`] with `GET`.
    ///
    /// # Errors
    ///
    /// As [`Egress::request`].
    pub fn get(&self, url: &str) -> Result<EgressRequest, EgressError> {
        self.request(Method::GET, url)
    }

    /// [`Egress::request`] with `POST`, which is not failed over unless marked
    /// [`EgressRequest::retryable`].
    ///
    /// # Errors
    ///
    /// As [`Egress::request`].
    pub fn post(&self, url: &str) -> Result<EgressRequest, EgressError> {
        self.request(Method::POST, url)
    }

    /// Current breaker state of every scope that has recorded failures.
    pub fn health(&self) -> Vec<RouteHealth> {
        let now = Instant::now();
        let mut v: Vec<_> = lock(&self.inner.breakers)
            .iter()
            .map(|((route, host), s)| RouteHealth {
                scope: self.inner.scope_name(*route, host.as_deref()),
                consecutive_failures: s.consecutive_failures,
                open: s.is_open(now),
            })
            .collect();
        v.sort_by(|a, b| a.scope.cmp(&b.scope));
        v
    }
}

impl Inner {
    fn scope_name(&self, route: usize, host: Option<&str>) -> String {
        let name = &self.routes[route].name;
        host.map_or_else(|| name.clone(), |h| format!("{name}@{h}"))
    }

    /// Which breaker a connect failure counts for. Only a relay that cannot be reached itself is
    /// at fault for all of its destinations; behind a working one, as on `direct`, the failure
    /// belongs to the one destination, so an unreachable gateway does not disable the others.
    async fn failed_scope(&self, route: usize, url: &Url) -> Scope {
        let relay_down = match &self.routes[route].kind {
            RouteKind::Direct => false,
            // Plain HTTP goes to the relay itself; there is no tunnel that could fail.
            RouteKind::Relay { .. } if url.scheme() == "http" => true,
            // A failed tunnel does not say which side failed (a timeout least of all).
            RouteKind::Relay { url: relay, .. } => !accepts_connections(relay).await,
        };
        (route, (!relay_down).then(|| destination(url)))
    }

    /// Routes in preference order, skipping open breakers. If every route is
    /// open, all are returned (failing fast with no attempt would be worse).
    fn candidates(&self, policy: &Policy, destination: &str, now: Instant) -> Vec<usize> {
        let breakers = lock(&self.breakers);
        if breakers.is_empty() {
            return policy.routes.clone();
        }
        let healthy: Vec<usize> = policy
            .routes
            .iter()
            .copied()
            .filter(|&r| {
                ![None, Some(destination.to_owned())]
                    .into_iter()
                    .any(|h| breakers.get(&(r, h)).is_some_and(|s| s.is_open(now)))
            })
            .collect();
        if healthy.is_empty() {
            policy.routes.clone()
        } else {
            healthy
        }
    }

    fn record_failure(&self, scope: Scope) {
        let cfg = self.breaker_cfg;
        let mut breakers = lock(&self.breakers);
        if breakers.len() >= MAX_SCOPES {
            // Many failing hosts (URLs users chose): forget those not being skipped right now. The count
            // of a relay, or of this very scope, goes on: it would never reach the threshold otherwise.
            let now = Instant::now();
            breakers.retain(|k, s| *k == scope || k.1.is_none() || s.is_open(now));
        }
        if let (route, Some(_)) = scope {
            // The relay was reached: its own failures are not consecutive any more.
            breakers.remove(&(route, None));
            if breakers.len() >= MAX_SCOPES && !breakers.contains_key(&scope) {
                return; // all of them are being skipped: this one waits for a free place
            }
        }
        breakers.entry(scope).or_default().on_failure(
            Instant::now(),
            cfg.failure_threshold,
            Duration::from_secs(cfg.cooldown_secs),
        );
    }

    fn record_success(&self, route: usize, destination: &str) {
        let mut breakers = lock(&self.breakers);
        if breakers.is_empty() {
            return;
        }
        breakers.remove(&(route, None));
        breakers.remove(&(route, Some(destination.to_owned())));
    }

    fn client(&self, key: ClientKey) -> Result<Client, EgressError> {
        let mut clients = lock(&self.clients);
        if let Some(c) = clients.get(&key) {
            return Ok(c.clone());
        }
        let r = &self.routes[key.route];
        let build_err = |source: reqwest::Error| EgressError::ClientBuild {
            route: r.name.clone(),
            source: source.without_url(),
        };
        let mut b = Client::builder()
            .use_rustls_tls()
            .connect_timeout(key.connect_timeout)
            .redirect(redirect::Policy::none());
        if key.http1_only {
            b = b.http1_only();
        }
        match &r.kind {
            RouteKind::Direct if key.public_only => {
                b = b
                    .no_proxy()
                    .dns_resolver(Arc::new(PublicResolver(self.lookup)));
            }
            RouteKind::Direct => b = b.no_proxy(),
            RouteKind::Relay {
                url,
                username,
                password,
            } => {
                let mut proxy = Proxy::all(url.as_str()).map_err(build_err)?;
                if let Some(user) = username {
                    let pass = password.as_ref().map_or("", Secret::expose);
                    proxy = proxy.basic_auth(user.expose(), pass);
                }
                b = b.no_proxy().proxy(proxy);
            }
        }
        let client = b.build().map_err(build_err)?;
        clients.insert(key, client.clone());
        Ok(client)
    }
}

/// The destination a breaker counts for: the host, with the port unless it is 443. Another port is
/// another service; a URL a user chose must not make a healthy one look dead.
fn destination(url: &Url) -> String {
    let host = normalize_host(url.host_str().unwrap_or_default());
    match url.port_or_known_default() {
        Some(port) if port != 443 => format!("{host}:{port}"),
        _ => host,
    }
}

/// Whether the relay's address takes a TCP connection.
async fn accepts_connections(relay: &Url) -> bool {
    let (Some(host), Some(port)) = (relay.host_str(), relay.port_or_known_default()) else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, connect).await,
        Ok(Ok(_))
    )
}

/// The connect timeout of a request that may take `total`. It has to end first: the total timeout
/// does not tell a dead route from a slow server, so the breaker would never open. Clients are kept
/// per connect timeout, so a shortened one is rounded down to one of eight steps per power of two.
fn connect_within(configured: Duration, total: Duration) -> Duration {
    if configured < total {
        return configured;
    }
    let ms = u64::try_from(total.as_millis() * 9 / 10).unwrap_or(u64::MAX);
    let step = (ms.checked_ilog2().unwrap_or(0)).saturating_sub(3);
    Duration::from_millis((ms >> step << step).max(1))
}

fn is_idempotent(m: &Method) -> bool {
    matches!(
        *m,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::PUT | Method::DELETE | Method::TRACE
    )
}

fn classify(e: &reqwest::Error) -> ErrorKind {
    if e.is_connect() {
        ErrorKind::Connect
    } else if e.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Other
    }
}

/// A buffered, replayable request. Created by [`Egress::request`]. Its `Debug` shows the host
/// and sizes only: a path, a query, a header or a body may carry a credential.
pub struct EgressRequest {
    egress: Egress,
    method: Method,
    url: Url,
    headers: HeaderMap,
    /// Shared, so a failover does not copy it.
    body: Option<Bytes>,
    timeout: Option<Duration>,
    retryable: bool,
    public_only: bool,
    http1_only: bool,
}

impl fmt::Debug for EgressRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressRequest")
            .field("method", &self.method)
            .field("host", &self.url.host_str())
            .field("headers", &self.headers.len())
            .field("body_bytes", &self.body.as_ref().map(Bytes::len))
            .field("timeout", &self.timeout)
            .field("retryable", &self.retryable)
            .finish_non_exhaustive()
    }
}

impl EgressRequest {
    /// `Authorization` / `Proxy-Authorization` values are marked sensitive so
    /// they are hidden from `Debug`.
    pub fn header(mut self, name: HeaderName, mut value: HeaderValue) -> Self {
        if name == AUTHORIZATION || name == PROXY_AUTHORIZATION {
            value.set_sensitive(true);
        }
        self.headers.insert(name, value);
        self
    }

    /// Sets the body, replacing any earlier one. No `Content-Type` is added; set it with
    /// [`EgressRequest::header`].
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(Bytes::from(body.into()));
        self
    }

    /// Overrides the rule's total timeout for this request. When it is not longer than the rule's
    /// connect timeout, connecting gets about nine tenths of it.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Declares a non-idempotent request (e.g. a POST carrying an idempotency
    /// key) safe to retry through the next route.
    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// Refuses private, loopback, link-local and other non-public addresses. Use it for every
    /// URL a user or a third party chose (webhooks, link previews, image imports), so the server
    /// cannot be used to reach its own network.
    ///
    /// On a `direct` route the check runs on the addresses the connection really uses. A relay
    /// resolves names itself: there only IP literals and local names are refused, and the relay
    /// must refuse private destinations.
    pub fn public_only(mut self) -> Self {
        self.public_only = true;
        self
    }

    /// Sends the request with HTTP/1.1, whatever else the server offers. A request that upgrades its
    /// connection, as a WebSocket does, needs it.
    pub fn http1_only(mut self) -> Self {
        self.http1_only = true;
        self
    }

    /// Sends the request along the host's routes and returns the first response, whatever its
    /// status. Redirects are not followed.
    ///
    /// # Errors
    ///
    /// [`EgressError::InvalidUrl`] for a refused [`EgressRequest::public_only`] host (never tried
    /// on another route),
    /// [`EgressError::ClientBuild`] if a route's client cannot be built, and
    /// [`EgressError::Transport`] when the last attempt fails.
    pub async fn send(self) -> Result<Response, EgressError> {
        if self.public_only && !host_may_be_public(&self.url) {
            return Err(EgressError::InvalidUrl("the host is not a public address"));
        }
        let inner = &self.egress.inner;
        let host = normalize_host(self.url.host_str().unwrap_or_default());
        let policy = inner.rules.lookup(&host);
        let total = self.timeout.unwrap_or(policy.timeout);
        let may_failover = self.retryable || is_idempotent(&self.method);
        let destination = destination(&self.url);
        let candidates = inner.candidates(policy, &destination, Instant::now());
        let last = candidates.len() - 1;

        for (attempt, &route) in candidates.iter().enumerate() {
            let route_name = inner.routes[route].name.as_str();
            let span = info_span!(
                "egress.request",
                host = %host,
                route = route_name,
                method = %self.method,
                attempt,
                status = field::Empty,
                latency_ms = field::Empty,
                outcome = field::Empty,
            );
            let client = inner.client(ClientKey {
                route,
                connect_timeout: connect_within(policy.connect_timeout, total),
                public_only: self.public_only,
                http1_only: self.http1_only,
            })?;
            let mut rb = client
                .request(self.method.clone(), self.url.clone())
                .headers(self.headers.clone())
                .timeout(total);
            if let Some(body) = &self.body {
                rb = rb.body(body.clone());
            }
            let started = Instant::now();
            let result = rb.send().instrument(span.clone()).await;
            span.record("latency_ms", started.elapsed().as_millis() as u64);

            match result {
                Ok(resp) => {
                    span.record("status", resp.status().as_u16());
                    span.record("outcome", "ok");
                    inner.record_success(route, &destination);
                    return Ok(resp);
                }
                // A relay would resolve the name itself and might reach what was refused here.
                Err(err) if self.public_only && is_not_public(&err) => {
                    span.record("outcome", "refused");
                    span.in_scope(|| warn!("egress request refused: no public address"));
                    return Err(EgressError::InvalidUrl("the host has no public address"));
                }
                Err(err) => {
                    let kind = classify(&err);
                    span.record("outcome", kind.as_str());
                    if kind == ErrorKind::Connect {
                        // Looking at a relay takes up to a second: the caller waits only as long as
                        // the attempt may still take, and the task records the failure in any case.
                        let recording = tokio::spawn({
                            let (inner, url) = (Arc::clone(inner), self.url.clone());
                            async move {
                                let scope = inner.failed_scope(route, &url).await;
                                inner.record_failure(scope);
                            }
                        });
                        let left = total.saturating_sub(started.elapsed());
                        let _ = tokio::time::timeout(left, recording).await;
                    }
                    let failover = may_failover
                        && attempt < last
                        && matches!(kind, ErrorKind::Connect | ErrorKind::Timeout);
                    if failover {
                        span.in_scope(|| {
                            warn!(error_kind = kind.as_str(), "egress failover to next route");
                        });
                        continue;
                    }
                    span.in_scope(|| {
                        warn!(error_kind = kind.as_str(), "egress request failed");
                    });
                    return Err(EgressError::Transport {
                        route: route_name.to_owned(),
                        kind,
                        source: err.without_url(),
                    });
                }
            }
        }
        unreachable_no_candidates()
    }
}

/// `candidates` is never empty (rules require at least one route), so the loop
/// above always returns; this keeps the function total without `unreachable!`.
fn unreachable_no_candidates() -> Result<Response, EgressError> {
    Err(EgressError::InvalidUrl("no route available"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn egress(toml_like: EgressConfig) -> Egress {
        Egress::new(toml_like).unwrap()
    }

    fn cfg(relays: &[(&str, &str)]) -> EgressConfig {
        EgressConfig {
            relays: relays
                .iter()
                .map(|(n, u)| RelayConfig {
                    name: (*n).into(),
                    url: (*u).into(),
                    username: Some(Secret::new("u-secret")),
                    password: Some(Secret::new("p-secret")),
                })
                .collect(),
            ..EgressConfig::default()
        }
    }

    #[test]
    fn debug_output_has_no_credentials() {
        let e = egress(cfg(&[("a", "http://10.0.0.1:3128")]));
        let s = format!("{e:?}");
        assert!(!s.contains("secret") && !s.contains("10.0.0.1"));
        let req = e
            .get("https://x.org/p?token=T0KEN")
            .unwrap()
            .header(AUTHORIZATION, HeaderValue::from_static("Bearer B34RER"));
        let s = format!("{req:?}");
        assert!(!s.contains("B34RER") && !s.contains("T0KEN"), "{s}");
    }

    #[tokio::test]
    async fn public_only_refuses_the_local_network() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let e = egress(EgressConfig::default());
        for host in ["127.0.0.1", "[::1]", "localhost", "2130706433"] {
            let r = e.get(&format!("http://{host}:{port}/")).unwrap();
            assert!(
                matches!(
                    r.public_only().send().await,
                    Err(EgressError::InvalidUrl(_))
                ),
                "{host}"
            );
        }
        // A name that looks public and resolves to a local address fails in the resolver.
        let client = e
            .inner
            .client(ClientKey {
                route: 0,
                connect_timeout: Duration::from_secs(1),
                public_only: true,
                http1_only: false,
            })
            .unwrap();
        assert!(
            client
                .get(format!("http://localhost:{port}/"))
                .send()
                .await
                .unwrap_err()
                .is_connect()
        );
        let none = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
        assert!(none.is_err(), "nothing connected");
    }

    #[tokio::test]
    async fn a_name_with_a_private_address_is_refused_on_every_route() {
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut c = cfg(&[("a", &format!("http://{}", relay.local_addr().unwrap()))]);
        c.default.routes = vec![DIRECT.into(), "a".into()];
        c.breaker.failure_threshold = 1;
        let mut e = egress(c);
        Arc::get_mut(&mut e.inner).unwrap().lookup =
            |_| Box::pin(async { Ok(vec!["10.0.0.7:0".parse().unwrap()]) });

        for _ in 0..2 {
            let sent = e.get("http://intranet.example/").unwrap().public_only();
            let answer = tokio::time::timeout(Duration::from_secs(5), sent.send()).await;
            assert!(
                matches!(answer, Ok(Err(EgressError::InvalidUrl(_)))),
                "{answer:?}"
            );
        }
        assert_eq!(e.health(), [], "a refusal is not a failure of the route");
        let none = tokio::time::timeout(Duration::from_millis(50), relay.accept()).await;
        assert!(none.is_err(), "the relay was not asked");
    }

    #[test]
    fn failing_hosts_do_not_pile_up() {
        let e = egress(EgressConfig::default());
        for i in 0..5_000 {
            e.inner.record_failure((0, Some(format!("h{i}.example"))));
        }
        assert!(e.health().len() <= MAX_SCOPES);
        // User-chosen hosts cannot crowd out the breaker of a relay, not even when all are skipped.
        for i in 0..MAX_SCOPES {
            for _ in 0..3 {
                e.inner
                    .record_failure((0, Some(format!("dead{i}.example"))));
            }
        }
        assert_eq!(e.health().iter().filter(|h| h.open).count(), MAX_SCOPES);
        for _ in 0..3 {
            e.inner.record_failure((0, None));
        }
        let relay = e.health().into_iter().find(|h| h.scope == "direct");
        assert!(relay.is_some_and(|h| h.open));
    }

    #[test]
    fn relay_validation() {
        let bad = |url: &str| Egress::new(cfg(&[("a", url)])).is_err();
        assert!(bad("socks5://h:1"));
        assert!(bad("http://user:pw@h:1"));
        assert!(bad("not a url"));
        assert!(bad("http://h:1/?q=1"));
        assert!(Egress::new(cfg(&[("direct", "http://h:1")])).is_err());
        assert!(Egress::new(cfg(&[("a", "http://h:1"), ("a", "http://h:2")])).is_err());
        assert!(Egress::new(cfg(&[("a", "https://h:443")])).is_ok());
        let mut c = cfg(&[("a", "http://h:1")]);
        c.relays[0].username = None;
        assert!(Egress::new(c).is_err());
        let mut c = cfg(&[]);
        c.breaker.failure_threshold = 0;
        assert!(Egress::new(c).is_err());
        let mut c = cfg(&[]);
        c.breaker.cooldown_secs = MAX_COOLDOWN_SECS;
        assert!(Egress::new(c.clone()).is_ok());
        c.breaker.cooldown_secs += 1;
        assert!(matches!(Egress::new(c), Err(ConfigError::CooldownTooLong)));
    }

    #[test]
    fn config_errors_do_not_leak_urls_or_secrets() {
        let err = Egress::new(cfg(&[("a", "http://user:pw-leak@h:1")])).unwrap_err();
        let s = format!("{err} {err:?}");
        assert!(!s.contains("pw-leak") && !s.contains("h:1"), "{s}");
    }

    #[test]
    fn clients_are_reused_per_route_and_timeout() {
        let e = egress(cfg(&[("a", "http://10.0.0.1:3128")]));
        e.client_for("x.org").unwrap();
        e.client_for("y.org").unwrap();
        assert_eq!(lock(&e.inner.clients).len(), 1);
    }

    #[test]
    fn open_breaker_is_skipped_and_all_open_falls_back_to_all() {
        let mut c = cfg(&[("a", "http://10.0.0.1:1"), ("b", "http://10.0.0.2:1")]);
        c.rules.push(crate::RuleConfig {
            hosts: vec!["x.org".into()],
            routes: vec!["a".into(), "b".into()],
            connect_timeout_ms: None,
            timeout_ms: None,
        });
        c.breaker.failure_threshold = 1;
        let e = egress(c);
        let p = e.inner.rules.lookup("x.org").clone();
        let now = Instant::now();
        assert_eq!(e.inner.candidates(&p, "x.org", now), [1, 2]);
        e.inner.record_failure((1, None));
        assert_eq!(e.inner.candidates(&p, "x.org", now), [2]);
        // Behind relay b only this destination is dead.
        e.inner.record_failure((2, Some("x.org".into())));
        assert_eq!(e.inner.candidates(&p, "y.org", now), [2]);
        assert_eq!(e.inner.candidates(&p, "x.org", now), [1, 2]);
        e.inner.record_success(1, "x.org");
        assert_eq!(e.inner.candidates(&p, "x.org", now), [1]);
    }

    #[test]
    fn direct_breaker_is_per_host() {
        let e = egress(EgressConfig::default());
        e.inner.record_failure((0, Some("gw1.ir".into())));
        let scopes: Vec<_> = e.health().into_iter().map(|h| h.scope).collect();
        assert_eq!(scopes, ["direct@gw1.ir"]);
    }

    #[test]
    fn rejects_bad_request_urls() {
        let e = egress(EgressConfig::default());
        assert!(e.get("ftp://x.org").is_err());
        assert!(e.get("nonsense").is_err());
    }

    #[test]
    fn connecting_always_ends_before_the_request_does() {
        let ms = Duration::from_millis;
        assert_eq!(connect_within(ms(5000), ms(30_000)), ms(5000));
        assert_eq!(connect_within(ms(5000), ms(1000)), ms(896));
        assert_eq!(connect_within(ms(5000), ms(5000)), ms(4096));
        assert_eq!(connect_within(ms(5000), ms(1)), ms(1));
        let mut seen = std::collections::BTreeSet::new();
        for total in 2..=5000 {
            let c = connect_within(ms(5000), ms(total));
            assert!(c < ms(total), "{total}");
            seen.insert(c);
        }
        assert!(seen.len() <= 13 * 8, "{} clients", seen.len());
    }
}
