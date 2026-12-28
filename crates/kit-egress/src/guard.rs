//! Requests to addresses that somebody else chose: see [`Guard`].

use std::{
    error::Error,
    fmt,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use reqwest::{
    Client, Method, StatusCode, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, LOCATION, PROXY_AUTHORIZATION},
    redirect,
};
use tokio::{sync::Semaphore, time::timeout};
use tracing::{Instrument, Span, field, info_span, warn};

use crate::{
    body::{BodyError, ResponseExt},
    config::{ConfigError, DEFAULT_CONNECT_TIMEOUT, DIRECT},
    egress::EgressError,
    public::{Lookup, NotPublic, host_may_be_public, is_not_public, is_public, system_lookup},
    rules::HostPattern,
};

/// Longest URL that is asked for, in bytes. Signed media addresses are long, so it is above the usual 2048.
const MAX_URL: usize = 8192;

/// How long [`GuardRequest::start_of_body`] waits for the body once the headers are there.
pub const SAMPLE_LIMIT: Duration = Duration::from_secs(2);

/// Longest name that DNS knows.
const MAX_HOST: usize = 253;

/// What a [`Guard`] lets through. One request can only lower the limits.
#[derive(Debug, Clone)]
pub struct GuardPolicy {
    /// `None`: every public host, on any port.
    hosts: Option<Vec<HostPattern>>,
    /// Host and port of single services, beside `hosts`.
    origins: Vec<(String, u16)>,
    max_redirects: u8,
    timeout: Duration,
    max_body: usize,
}

impl GuardPolicy {
    /// Any public host on any port, for an address a person typed in, such as a webhook. No redirect is followed,
    /// an answer may take 10 seconds and have 256 KiB.
    pub fn any_public() -> Self {
        Self {
            hosts: None,
            origins: Vec::new(),
            max_redirects: 0,
            timeout: Duration::from_secs(10),
            max_body: 256 << 10,
        }
    }

    /// Only these hosts, on port 443, for an address that arrives in somebody's data, such as media in a webhook.
    /// A pattern is a host, or `*.example.com` for its subdomains without itself. Up to 3 redirects are followed,
    /// within the list; an answer may take 30 seconds and have 256 KiB.
    ///
    /// # Errors
    ///
    /// [`ConfigError::InvalidHostPattern`] for a pattern that is neither.
    pub fn hosts<I>(patterns: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let hosts = patterns
            .into_iter()
            .map(|p| HostPattern::parse(p.as_ref()))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            hosts: Some(hosts),
            max_redirects: 3,
            timeout: Duration::from_secs(30),
            ..Self::any_public()
        })
    }

    /// Also lets through one host on one port. Without effect on [`GuardPolicy::any_public`].
    ///
    /// # Errors
    ///
    /// [`ConfigError::InvalidHostPattern`] if `host` is not a plain host name.
    pub fn origin(mut self, host: &str, port: u16) -> Result<Self, ConfigError> {
        match HostPattern::parse(host)? {
            HostPattern::Exact(host) => self.origins.push((host, port)),
            HostPattern::Under(_) => return Err(ConfigError::InvalidHostPattern(host.to_owned())),
        }
        Ok(self)
    }

    /// How many redirects a `GET` or `HEAD` follows. With 0, a redirect is the answer.
    #[must_use]
    pub fn max_redirects(mut self, max: u8) -> Self {
        self.max_redirects = max;
        self
    }

    /// The time for everything: names, connections, redirects and the body.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The largest body of an answer, in bytes. The headers are not part of it; the HTTP client itself takes at most a
    /// few hundred kilobytes of them.
    #[must_use]
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }

    fn allows(&self, host: &str, port: u16) -> bool {
        let Some(hosts) = &self.hosts else {
            return true;
        };
        (port == 443 && hosts.iter().any(|h| h.matches(host)))
            || self.origins.iter().any(|(h, p)| h == host && *p == port)
    }
}

/// Why a guarded request has no answer. The first five are refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GuardErrorKind {
    /// Not a URL, longer than 8192 bytes, or with a user name or password in it.
    InvalidUrl,
    /// Another scheme than `https`.
    NotHttps,
    /// The policy does not name the host with this port.
    HostNotAllowed,
    /// The host is, or resolves to, an address that is not public. One such address among others is enough.
    NotPublic,
    /// One more redirect than the policy follows.
    TooManyRedirects,
    /// The body is larger than allowed. The rest of it was not read.
    TooLarge,
    /// The time was over.
    Timeout,
    /// The name does not resolve, or the connection failed.
    Network,
}

impl GuardErrorKind {
    /// A stable name in snake case, for a log or an API.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidUrl => "invalid_url",
            Self::NotHttps => "not_https",
            Self::HostNotAllowed => "host_not_allowed",
            Self::NotPublic => "not_public",
            Self::TooManyRedirects => "too_many_redirects",
            Self::TooLarge => "too_large",
            Self::Timeout => "timeout",
            Self::Network => "network",
        }
    }
}

/// A guarded request that was refused or failed. Holds the host but never the path or the query, which may carry a
/// token.
#[derive(Debug, thiserror::Error)]
#[error("guarded request to `{host}` failed ({})", kind.as_str())]
pub struct GuardError {
    /// What went wrong.
    pub kind: GuardErrorKind,
    /// The host it went wrong at, which after a redirect is not the one asked for. Empty for what is not a URL or is
    /// too long.
    pub host: String,
    /// The error of the client, stripped of its URL.
    #[source]
    source: Option<reqwest::Error>,
}

impl GuardError {
    fn new(kind: GuardErrorKind, host: impl Into<String>) -> Self {
        Self {
            kind,
            host: host.into(),
            source: None,
        }
    }

    fn record(&self, span: &Span) {
        span.record("host", self.host.as_str());
        span.record("outcome", self.kind.as_str());
        span.in_scope(|| warn!(kind = self.kind.as_str(), "guarded request failed"));
    }

    fn client(url: &Url, source: reqwest::Error) -> Self {
        let kind = if is_not_public(&source) {
            GuardErrorKind::NotPublic
        } else if source.is_timeout() {
            GuardErrorKind::Timeout
        } else {
            GuardErrorKind::Network
        };
        Self {
            source: Some(source.without_url()),
            ..Self::new(kind, host(url))
        }
    }
}

/// An answer, read to its end.
#[derive(Clone)]
#[non_exhaustive]
pub struct GuardResponse {
    /// Any status: an error status is an answer too.
    pub status: StatusCode,
    /// Where the answer is from, which after a redirect is not the address asked for.
    pub url: Url,
    /// The headers of the answer.
    pub headers: HeaderMap,
    /// The body as it was sent: no compression is asked for or undone.
    pub body: Bytes,
}

/// The status, host and size only.
impl fmt::Debug for GuardResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardResponse")
            .field("status", &self.status)
            .field("host", &self.url.host_str())
            .field("body_bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// How the guard reaches the network; tests replace it.
#[derive(Clone, Copy)]
struct Net {
    scheme: &'static str,
    lookup: Lookup,
    public: fn(IpAddr) -> bool,
}

const INTERNET: Net = Net {
    scheme: "https",
    lookup: system_lookup,
    public: is_public,
};

/// Names that one guard looks up at the same time. The system's resolver cannot be stopped, so without a limit names
/// that never answer would take every blocking thread of the process.
const LOOKUPS: usize = 64;

/// The resolver of one guard. Its places are its own: slow names in one guard hold up no other.
#[derive(Clone)]
struct Names {
    net: Net,
    places: Arc<Semaphore>,
}

impl Names {
    /// All addresses of a name, if every one is public: which of them is connected to is not ours to choose.
    async fn resolve(self, name: String) -> Result<Vec<SocketAddr>, Box<dyn Error + Send + Sync>> {
        let place = self.places.acquire_owned().await?;
        let lookup = (self.net.lookup)(name);
        // A task of its own: the place is taken until the thread is free, also when nobody waits any more.
        let found = tokio::spawn(async move {
            let _place = place;
            lookup.await
        })
        .await??;
        if found.is_empty() {
            return Err("the host has no address".into());
        }
        if !found.iter().all(|a| (self.net.public)(a.ip())) {
            return Err(NotPublic.into());
        }
        Ok(found)
    }
}

/// The connection gets the very addresses that were checked, so a name cannot answer differently a second time.
impl Resolve for Names {
    fn resolve(&self, name: Name) -> Resolving {
        let found = Names::resolve(self.clone(), name.as_str().to_owned());
        Box::pin(async move { Ok(Box::new(found.await?.into_iter()) as Addrs) })
    }
}

/// A client for URLs that a user or a third party chose, so that they cannot make the server reach its own network
/// or an address outside a list.
///
/// Every address of a request, the one asked for and each one it redirects to, must be `https`, hold no user name, fit
/// the [`GuardPolicy`] and be public. The addresses of its name are checked where the connection is made.
///
/// It always connects directly: a relay resolves names itself, so nothing here could check what it connects to. The rules
/// of an [`EgressConfig`](crate::EgressConfig) therefore do not apply. Where the network needs a relay, use
/// [`EgressRequest::public_only`](crate::EgressRequest::public_only) and let the relay refuse private addresses.
///
/// ```no_run
/// # async fn demo(url: &str) -> Result<(), Box<dyn std::error::Error>> {
/// use kit_egress::{Guard, GuardPolicy, Method};
///
/// let media = Guard::new(GuardPolicy::hosts(["*.cdn.example"])?.max_body(20 << 20))?;
/// let picture = media.request(Method::GET, url).send().await?;
/// # Ok(()) }
/// ```
///
/// Clones share their connections.
#[derive(Clone)]
pub struct Guard {
    policy: Arc<GuardPolicy>,
    client: Client,
    names: Names,
}

impl fmt::Debug for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guard")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl Guard {
    /// A client for `policy`. Keep it: each one has its own connections.
    ///
    /// # Errors
    ///
    /// [`EgressError::ClientBuild`] if the HTTP client cannot be built.
    pub fn new(policy: GuardPolicy) -> Result<Self, EgressError> {
        Self::on(INTERNET, policy)
    }

    fn on(net: Net, policy: GuardPolicy) -> Result<Self, EgressError> {
        let names = Names {
            net,
            places: Arc::new(Semaphore::new(LOOKUPS)),
        };
        let client = Client::builder()
            .use_rustls_tls()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .redirect(redirect::Policy::none())
            .no_proxy()
            // Another crate of the host may have switched these on.
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate()
            // The hosts are not ours, so there may be any number of them.
            .pool_idle_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(2)
            .dns_resolver(Arc::new(names.clone()))
            .build()
            .map_err(|source| EgressError::ClientBuild {
                route: DIRECT.to_owned(),
                source: source.without_url(),
            })?;
        Ok(Self {
            policy: Arc::new(policy),
            client,
            names,
        })
    }

    /// Starts a request; nothing is checked or sent until [`GuardRequest::send`].
    pub fn request(&self, method: Method, url: &str) -> GuardRequest {
        GuardRequest {
            guard: self.clone(),
            method,
            url: url.to_owned(),
            headers: HeaderMap::new(),
            body: None,
            timeout: self.policy.timeout,
            max_body: self.policy.max_body,
            start_only: false,
        }
    }

    /// Whether `url` would be let through now, for a form that stores it. Resolves the name but connects to nothing.
    /// Returns the URL in its normal form. A later request checks everything again.
    ///
    /// # Errors
    ///
    /// The refusals of [`GuardErrorKind`], [`GuardErrorKind::Network`] for a name that does not resolve and
    /// [`GuardErrorKind::Timeout`].
    pub async fn check(&self, url: &str) -> Result<Url, GuardError> {
        let span = span("check");
        let answer = self.look_up(url).instrument(span.clone()).await;
        match &answer {
            Ok(url) => {
                span.record("host", host(url));
                span.record("outcome", "ok");
            }
            Err(e) => e.record(&span),
        }
        answer
    }

    async fn look_up(&self, url: &str) -> Result<Url, GuardError> {
        let url = self.checked(Url::parse(url))?;
        let name = host(&url).to_owned();
        // The form of an address is checked already, and a resolver need not know one in brackets.
        if name.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() {
            return Ok(url);
        }
        let kind = match timeout(self.policy.timeout, self.names.clone().resolve(name)).await {
            Ok(Ok(_)) => return Ok(url),
            Ok(Err(e)) if is_not_public(&*e) => GuardErrorKind::NotPublic,
            Ok(Err(_)) => GuardErrorKind::Network,
            Err(_) => GuardErrorKind::Timeout,
        };
        Err(GuardError::new(kind, host(&url)))
    }

    /// Everything that can be told from the text of a URL.
    fn checked<E>(&self, url: Result<Url, E>) -> Result<Url, GuardError> {
        let url = url.map_err(|_| GuardError::new(GuardErrorKind::InvalidUrl, ""))?;
        if url.as_str().len() > MAX_URL || host(&url).len() > MAX_HOST {
            return Err(GuardError::new(GuardErrorKind::InvalidUrl, ""));
        }
        let name = host(&url);
        let port = url.port_or_known_default().unwrap_or_default();
        let kind = if url.scheme() != self.names.net.scheme {
            GuardErrorKind::NotHttps
        } else if !url.username().is_empty() || url.password().is_some() {
            GuardErrorKind::InvalidUrl
        } else if !host_may_be_public(&url) {
            GuardErrorKind::NotPublic
        } else if !self.policy.allows(name, port) {
            GuardErrorKind::HostNotAllowed
        } else {
            return Ok(url);
        };
        Err(GuardError::new(kind, name))
    }
}

fn span(method: &str) -> Span {
    info_span!(
        "egress.guard",
        method,
        host = field::Empty,
        redirects = field::Empty,
        status = field::Empty,
        latency_ms = field::Empty,
        outcome = field::Empty,
    )
}

fn host(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

/// A request of a [`Guard`]. Its `Debug` shows neither the URL nor what is sent.
pub struct GuardRequest {
    guard: Guard,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Option<Bytes>,
    timeout: Duration,
    max_body: usize,
    start_only: bool,
}

impl fmt::Debug for GuardRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardRequest")
            .field("method", &self.method)
            .field("headers", &self.headers.len())
            .field("body_bytes", &self.body.as_ref().map(Bytes::len))
            .field("timeout", &self.timeout)
            .field("max_body", &self.max_body)
            .field("start_only", &self.start_only)
            .finish_non_exhaustive()
    }
}

impl GuardRequest {
    /// Sets a header. It is for the scheme, host and port of the first URL: a redirect to another one is followed without
    /// any header or body set here.
    #[must_use]
    pub fn header(mut self, name: HeaderName, mut value: HeaderValue) -> Self {
        if name == AUTHORIZATION || name == PROXY_AUTHORIZATION {
            value.set_sensitive(true);
        }
        self.headers.insert(name, value);
        self
    }

    /// Sets the body. No `Content-Type` is added.
    #[must_use]
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(Bytes::from(body.into()));
        self
    }

    /// Less time than the policy gives; more has no effect.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = self.timeout.min(timeout);
        self
    }

    /// A smaller body than the policy allows; a larger one has no effect.
    #[must_use]
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = self.max_body.min(bytes);
        self
    }

    /// For whoever needs the status, and of the body at most a sample: one that is longer than allowed is cut there, and
    /// one that breaks off is what had come by then. Neither is an error any more. The body has [`SAMPLE_LIMIT`] after the
    /// headers, or what is left of the time for all if that is less, so that one that never ends costs little.
    #[must_use]
    pub fn start_of_body(mut self) -> Self {
        self.start_only = true;
        self
    }

    /// Sends the request, follows redirects as the policy says and reads the answer. Nothing is tried twice.
    ///
    /// # Errors
    ///
    /// Every [`GuardErrorKind`]. An error status is not an error.
    pub async fn send(self) -> Result<GuardResponse, GuardError> {
        let span = span(self.method.as_str());
        let started = Instant::now();
        let answer = self.answer(started).instrument(span.clone()).await;
        span.record("latency_ms", started.elapsed().as_millis() as u64);
        match &answer {
            Ok(a) => {
                span.record("host", host(&a.url));
                span.record("status", a.status.as_u16());
                span.record("outcome", "ok");
            }
            Err(e) => e.record(&span),
        }
        answer
    }

    async fn answer(mut self, started: Instant) -> Result<GuardResponse, GuardError> {
        let limit = self.timeout;
        let mut at = String::new();
        let (url, answer) = timeout(limit, self.follow(&mut at))
            .await
            .unwrap_or_else(|_| Err(GuardError::new(GuardErrorKind::Timeout, at)))?;
        let left = limit.saturating_sub(started.elapsed());
        if self.start_only {
            return Ok(self.read_start(url, answer, left.min(SAMPLE_LIMIT)).await);
        }
        let late = GuardError::new(GuardErrorKind::Timeout, host(&url));
        timeout(left, self.read(url, answer))
            .await
            .unwrap_or(Err(late))
    }

    /// The answer that is no redirect to follow, before its body. `at` is the host being asked, for whoever stops
    /// waiting.
    async fn follow(&mut self, at: &mut String) -> Result<(Url, reqwest::Response), GuardError> {
        let mut url = self.guard.checked(Url::parse(&self.url))?;
        let may_follow = self.guard.policy.max_redirects > 0
            && matches!(self.method, Method::GET | Method::HEAD);
        let mut redirects = 0;
        loop {
            host(&url).clone_into(at);
            let mut request = self
                .guard
                .client
                .request(self.method.clone(), url.clone())
                .headers(self.headers.clone());
            if let Some(body) = &self.body {
                request = request.body(body.clone());
            }
            let answer = request
                .send()
                .await
                .map_err(|e| GuardError::client(&url, e))?;
            let target = match answer.headers().get(LOCATION) {
                Some(to) if may_follow && is_redirect(answer.status()) => to,
                _ => return Ok((url, answer)),
            };
            if redirects == self.guard.policy.max_redirects {
                return Err(GuardError::new(
                    GuardErrorKind::TooManyRedirects,
                    host(&url),
                ));
            }
            redirects += 1;
            Span::current().record("redirects", redirects);
            let next = match target.to_str() {
                Ok(to) => self.guard.checked(url.join(to))?,
                Err(_) => return Err(GuardError::new(GuardErrorKind::InvalidUrl, host(&url))),
            };
            if next.origin() != url.origin() {
                self.headers.clear();
                self.body = None;
            }
            url = next;
        }
    }

    async fn read(&self, url: Url, answer: reqwest::Response) -> Result<GuardResponse, GuardError> {
        let (status, headers) = (answer.status(), answer.headers().clone());
        match answer.bytes_capped(self.max_body).await {
            Ok(body) => Ok(GuardResponse {
                status,
                url,
                headers,
                body,
            }),
            Err(BodyError::TooLarge { .. }) => {
                Err(GuardError::new(GuardErrorKind::TooLarge, host(&url)))
            }
            Err(BodyError::Read(e)) => Err(GuardError::client(&url, e)),
        }
    }

    async fn read_start(
        &self,
        url: Url,
        mut answer: reqwest::Response,
        left: Duration,
    ) -> GuardResponse {
        let (status, headers) = (answer.status(), answer.headers().clone());
        let mut start = BytesMut::new();
        let reading = async {
            while start.len() < self.max_body
                && let Ok(Some(chunk)) = answer.chunk().await
            {
                let room = self.max_body - start.len();
                start.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
        };
        // Late or not, what came is there.
        let _ = timeout(left, reading).await;
        GuardResponse {
            status,
            url,
            headers,
            body: start.freeze(),
        }
    }
}

/// The statuses that name another address for the same request.
fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

#[cfg(test)]
mod tests {
    use std::{io, sync::Mutex};

    use reqwest::header::{COOKIE, HOST};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    /// Names under `.example` are this machine, which counts as public here; `rebind.example` also has a private address.
    const LOCAL: Net = Net {
        scheme: "http",
        lookup: |name| {
            Box::pin(async move {
                let at = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 0);
                match name.as_str() {
                    "gone.example" => Err(io::Error::other("no such name")),
                    "empty.example" => Ok(vec![]),
                    "private.example" => Ok(vec![at("10.0.0.7")]),
                    "slow.example" => std::future::pending().await,
                    "rebind.example" => Ok(vec![at("127.0.0.1"), at("10.0.0.7")]),
                    _ => Ok(vec![at("127.0.0.1")]),
                }
            })
        },
        public: |ip| ip.is_loopback() || is_public(ip),
    };

    type Heads = Arc<Mutex<Vec<String>>>;

    /// Answers each connection with what `answer` makes of the path, then closes it unless the answer is to hang.
    async fn serve(answer: impl Fn(&str) -> String + Send + 'static) -> (u16, Heads) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Heads::default();
        let seen = heads.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut buf = [0; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                let answer = answer(head.split(' ').nth(1).unwrap_or_default());
                seen.lock().unwrap().push(head);
                let _ = socket.write_all(answer.as_bytes()).await;
                if answer.contains("x-hang") || answer.is_empty() {
                    held.push(socket);
                }
            }
        });
        (port, heads)
    }

    fn reply(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    fn to(url: &str) -> String {
        reply("302 Found", &format!("location: {url}\r\n"), "")
    }

    fn local(policy: GuardPolicy) -> Guard {
        Guard::on(LOCAL, policy).unwrap()
    }

    /// `a.example` and `b.example` on `port`.
    fn listed(port: u16) -> Guard {
        let none: [&str; 0] = [];
        let policy = GuardPolicy::hosts(none).unwrap();
        local(
            ["a.example", "b.example", "private.example", "slow.example"]
                .iter()
                .fold(policy, |p, h| p.origin(h, port).unwrap()),
        )
    }

    async fn get(g: &Guard, url: &str) -> Result<GuardResponse, GuardErrorKind> {
        let sent = g.request(Method::GET, url).send();
        let answer = timeout(Duration::from_secs(5), sent).await.unwrap();
        answer.map_err(|e| e.kind)
    }

    #[test]
    fn a_listed_host_passes_by_its_text() {
        let policy = GuardPolicy::hosts(["*.cdn.example", "media.example"])
            .unwrap()
            .origin("api.example", 8443)
            .unwrap();
        let g = Guard::new(policy).unwrap();
        let kind = |u: &str| g.checked(Url::parse(u)).map_err(|e| e.kind).err();
        for ok in [
            "https://x.cdn.example/p?q=1",
            "https://a.b.cdn.example/",
            "https://X.CDN.Example:443/",
            "https://media.example/",
            "https://api.example:8443/v1",
        ] {
            assert_eq!(kind(ok), None, "{ok}");
        }
        use GuardErrorKind::*;
        for (url, want) in [
            ("http://x.cdn.example/", NotHttps),
            ("ftp://x.cdn.example/", NotHttps),
            ("file:///etc/passwd", NotHttps),
            ("not a url", InvalidUrl),
            ("https://", InvalidUrl),
            ("https://user:pass@x.cdn.example/", InvalidUrl),
            ("https://user@x.cdn.example/", InvalidUrl),
            ("https://x.cdn.example@evil.example/", InvalidUrl),
            ("https://169.254.169.254/", NotPublic),
            ("https://2130706433/", NotPublic),
            ("https://[::1]/", NotPublic),
            ("https://[::ffff:7f00:1]/", NotPublic),
            ("https://localhost/", NotPublic),
            ("https://redis/", NotPublic),
            ("https://8.8.8.8/", HostNotAllowed),
            ("https://cdn.example/", HostNotAllowed),
            ("https://evilcdn.example/", HostNotAllowed),
            ("https://x.cdn.example.evil.example/", HostNotAllowed),
            ("https://x.cdn.example./", HostNotAllowed),
            ("https://x.cdn.example:8443/", HostNotAllowed),
            ("https://api.example/", HostNotAllowed),
            ("https://api.example:9443/", HostNotAllowed),
        ] {
            assert_eq!(kind(url), Some(want), "{url}");
        }
        let long = format!("https://media.example/{}", "a".repeat(MAX_URL));
        assert_eq!(kind(&long), Some(InvalidUrl));
        let long = Url::parse(&format!("https://{}example/", "a.".repeat(MAX_URL)));
        assert_eq!(g.checked(long).unwrap_err().host, "");
        let long = format!("https://{}example/", "a.".repeat(130));
        assert_eq!(kind(&long), Some(InvalidUrl));
    }

    #[test]
    fn a_typed_address_may_be_any_public_one() {
        let g = Guard::new(GuardPolicy::any_public()).unwrap();
        let ok = |u: &str| g.checked(Url::parse(u)).is_ok();
        assert!(ok("https://shop.example:8443/hook") && ok("https://8.8.8.8/"));
        assert!(!ok("https://10.0.0.1/") && !ok("https://printer.local/"));
    }

    #[test]
    fn a_policy_takes_only_host_names() {
        for bad in [
            "",
            "*",
            "*.",
            "a..example",
            "https://a.example",
            "a.example:1",
        ] {
            assert!(GuardPolicy::hosts([bad]).is_err(), "{bad}");
        }
        assert!(GuardPolicy::any_public().origin("*.a.example", 1).is_err());
    }

    #[tokio::test]
    async fn redirects_are_followed_within_the_policy() {
        static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
        let (port, heads) = serve(|path| match path {
            "/1" => to("/2"),
            "/2" => to("/3"),
            "/3" => to("/end"),
            "/0" => to("/1"),
            "/out" => to("http://c.example/"),
            "/file" => to("file:///etc/passwd"),
            "/private" => to("http://10.0.0.7/"),
            "/resolves" => to(&format!("//private.example:{}/", PORT.get().unwrap())),
            "/slow" => to(&format!("//slow.example:{}/", PORT.get().unwrap())),
            "/user" => to(&format!("//k3y@b.example:{}/", PORT.get().unwrap())),
            "/bare" => reply("302 Found", "", "no address"),
            _ => reply("404 Not Found", "x-kind: end\r\n", "done"),
        })
        .await;
        PORT.set(port).unwrap();
        let g = listed(port);
        let at = |path: &str| format!("http://a.example:{port}{path}");

        let end = get(&g, &at("/1")).await.unwrap();
        assert_eq!((end.status.as_u16(), &end.body[..]), (404, &b"done"[..]));
        assert_eq!(end.url.path(), "/end");
        assert_eq!(end.headers["x-kind"], "end");
        assert_eq!(heads.lock().unwrap().len(), 4);

        use GuardErrorKind::*;
        assert_eq!(get(&g, &at("/0")).await.unwrap_err(), TooManyRedirects);
        assert_eq!(get(&g, &at("/out")).await.unwrap_err(), HostNotAllowed);
        assert_eq!(get(&g, &at("/file")).await.unwrap_err(), NotHttps);
        assert_eq!(get(&g, &at("/private")).await.unwrap_err(), NotPublic);
        assert_eq!(get(&g, &at("/resolves")).await.unwrap_err(), NotPublic);
        assert_eq!(get(&g, &at("/user")).await.unwrap_err(), InvalidUrl);
        assert_eq!(get(&g, &at("/bare")).await.unwrap().status, 302);

        // One time for all of it, and the host that took it.
        let slow = g.request(Method::GET, &at("/slow"));
        let e = slow.timeout(Duration::from_millis(200)).send().await;
        let e = e.unwrap_err();
        assert_eq!((e.kind, &e.host[..]), (Timeout, "slow.example"));

        // Another method, or a policy without redirects: the redirect is the answer.
        let posted = g.request(Method::POST, &at("/1")).send().await.unwrap();
        assert_eq!(posted.status, 302);
        let typed = local(GuardPolicy::any_public());
        assert_eq!(get(&typed, &at("/1")).await.unwrap().status, 302);
    }

    #[tokio::test]
    async fn what_is_sent_stays_with_the_first_origin() {
        static BACK: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let (port, heads) = serve(|path| match path {
            "/same" => to("/same2"),
            "/same2" => reply("200 OK", "", ""),
            _ => to(BACK.get().unwrap()),
        })
        .await;
        let next = format!("http://b.example:{port}/x");
        let (from, other) = serve(move |path| match path {
            "/" => to(&next),
            _ => reply("200 OK", "", ""),
        })
        .await;
        BACK.set(format!("http://a.example:{from}/again")).unwrap();
        let none: [&str; 0] = [];
        let g = local(
            GuardPolicy::hosts(none)
                .unwrap()
                .origin("a.example", port)
                .unwrap()
                .origin("a.example", from)
                .unwrap()
                .origin("b.example", port)
                .unwrap(),
        );
        let send = |url: String| {
            g.request(Method::GET, &url)
                .header(AUTHORIZATION, HeaderValue::from_static("Bearer k3y"))
                .header(COOKIE, HeaderValue::from_static("c=k3y"))
                .body("k3y")
                .send()
        };
        send(format!("http://a.example:{port}/same")).await.unwrap();
        send(format!("http://a.example:{from}/")).await.unwrap();
        let other = other.lock().unwrap();
        assert!(other[0].contains("bearer k3y"));
        assert!(other[1].starts_with("get /again") && !other[1].contains("k3y"));
        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 3);
        assert!(heads[0].contains("bearer k3y") && heads[1].contains("bearer k3y"));
        assert!(heads[2].contains(&format!("{HOST}: b.example")));
        assert!(!heads[2].contains("k3y") && !heads[2].contains("content-length"));
    }

    #[tokio::test]
    async fn one_private_address_refuses_the_host() {
        let (port, heads) = serve(|_| reply("200 OK", "", "")).await;
        let g = local(GuardPolicy::any_public());
        use GuardErrorKind::*;
        for (name, want) in [
            ("private", NotPublic),
            ("rebind", NotPublic),
            ("gone", Network),
            ("empty", Network),
        ] {
            let url = format!("http://{name}.example:{port}/");
            assert_eq!(get(&g, &url).await.unwrap_err(), want, "{name}");
            assert_eq!(g.check(&url).await.unwrap_err().kind, want, "{name}");
        }
        assert_eq!(heads.lock().unwrap().len(), 0, "nothing connected");
        let normal = g.check(&format!("HTTP://A.example:{port}")).await.unwrap();
        assert_eq!(normal.as_str(), format!("http://a.example:{port}/"));
        assert!(g.check("http://8.8.8.8/").await.is_ok());
        assert_eq!(
            heads.lock().unwrap().len(),
            0,
            "a check connects to nothing"
        );
    }

    #[tokio::test]
    async fn the_body_and_the_time_are_limited() {
        let (port, _) = serve(|path| match path {
            "/exact" => reply("200 OK", "", "12345678"),
            "/declared" => "HTTP/1.1 200 OK\r\ncontent-length: 9\r\nx-hang: 1\r\n\r\n".into(),
            "/long" => "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 9\r\n\r\n".into(),
            "/hidden" => "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n123456789".into(),
            "/stalled" => "HTTP/1.1 200 OK\r\ncontent-length: 8\r\nx-hang: 1\r\n\r\n123".into(),
            "/broken" => "HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\n123".into(),
            "/early" => "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\n\r\n".into(),
            "/junk" => "junk\r\n\r\n".into(),
            _ => String::new(),
        })
        .await;
        let g = local(
            GuardPolicy::any_public()
                .max_body(8)
                .timeout(Duration::from_millis(300)),
        );
        let at = |path: &str| format!("http://a.example:{port}{path}");
        use GuardErrorKind::*;
        assert_eq!(get(&g, &at("/exact")).await.unwrap().body.len(), 8);
        for (path, want) in [
            ("/declared", TooLarge),
            ("/hidden", TooLarge),
            ("/stalled", Timeout),
            ("/silent", Timeout),
            ("/broken", Network),
            ("/junk", Network),
        ] {
            assert_eq!(get(&g, &at(path)).await.unwrap_err(), want, "{path}");
        }
        // Whoever wants the start only gets the status in any case.
        for (path, start) in [
            ("/exact", "12345678"),
            ("/declared", ""),
            ("/hidden", "12345678"),
            ("/stalled", "123"),
            ("/broken", "123"),
        ] {
            let sent = g.request(Method::GET, &at(path)).start_of_body().send();
            let answer = timeout(Duration::from_secs(5), sent).await.unwrap();
            let answer = answer.unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(answer.status, StatusCode::OK, "{path}");
            assert_eq!(answer.body, start, "{path}");
        }
        for (path, want) in [("/silent", Timeout), ("/junk", Network)] {
            let sent = g.request(Method::GET, &at(path)).start_of_body().send();
            assert_eq!(sent.await.unwrap_err().kind, want, "{path}");
        }
        // With much time left, a body that never ends does not take it.
        let patient = local(GuardPolicy::any_public().timeout(Duration::from_mins(1)));
        let started = Instant::now();
        let sent = patient.request(Method::GET, &at("/stalled"));
        let answer = sent.start_of_body().send().await.unwrap();
        assert_eq!(answer.body, "123");
        assert!(started.elapsed() < Duration::from_secs(20));
        // Nobody asked to switch protocols: an answer like any other, without a body.
        let early = get(&g, &at("/early")).await.unwrap();
        assert_eq!((early.status.as_u16(), early.body.len()), (101, 0));
        let head = g.request(Method::HEAD, &at("/long")).send().await;
        assert_eq!(head.unwrap().body.len(), 0);
        // One request can lower the limits but not raise them.
        let lower = g.request(Method::GET, &at("/exact")).max_body(7).send();
        assert_eq!(lower.await.unwrap_err().kind, TooLarge);
        let r = g.request(Method::GET, &at("/hidden")).max_body(99);
        assert_eq!(r.send().await.unwrap_err().kind, TooLarge);
        let r = g.request(Method::GET, "http://a.example/");
        assert_eq!(r.timeout(Duration::MAX).timeout, Duration::from_millis(300));
    }

    #[tokio::test]
    async fn slow_names_keep_their_places_in_their_own_guard_only() {
        let g = local(GuardPolicy::any_public().timeout(Duration::from_millis(100)));
        let slow = (0..LOOKUPS).map(|_| {
            let g = g.clone();
            tokio::spawn(async move { g.check("http://slow.example/").await })
        });
        for asked in slow.collect::<Vec<_>>() {
            let e = asked.await.unwrap().unwrap_err();
            assert_eq!(e.kind, GuardErrorKind::Timeout);
        }
        // Nobody waits for them any more, but their lookups still run.
        assert_eq!(g.names.places.available_permits(), 0);
        let e = g.check("http://a.example/").await.unwrap_err();
        assert_eq!(e.kind, GuardErrorKind::Timeout);
        let other = local(GuardPolicy::any_public());
        other.check("http://a.example/").await.unwrap();
        assert_eq!(other.names.places.available_permits(), LOOKUPS);
    }

    #[tokio::test]
    async fn nothing_shows_a_path_or_a_header() {
        let (port, _) = serve(|_| reply("200 OK", "set-cookie: k3y\r\n", "k3y")).await;
        let g = local(GuardPolicy::any_public());
        let r = g
            .request(Method::GET, &format!("http://a.example:{port}/k3y?k3y"))
            .header(COOKIE, HeaderValue::from_static("k3y"));
        let mut shown = format!("{g:?}{r:?}");
        shown += &format!("{:?}", r.send().await.unwrap());
        for url in ["http://gone.example/k3y", "http://k3y@a.example/k3y"] {
            let e = g.request(Method::GET, url).send().await.unwrap_err();
            shown += &format!("{e} {e:?}");
        }
        assert!(!shown.contains("k3y"), "{shown}");
        assert!(shown.contains("`gone.example` failed (network)"), "{shown}");
    }
}
