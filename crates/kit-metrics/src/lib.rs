//! Prometheus text-format metrics, hand-rolled (no global recorder, nothing to configure).
//!
//! * [`Metrics::layer`] is an axum middleware that counts every request by **route template**
//!   (the matched pattern such as `/api/v1/orders/{id}`, never the raw path), method and status
//!   class (`2xx`, `4xx`, ...), and records a latency histogram. A request whose handler never
//!   finished, because the client went away, has the status `cancelled`: it is in the totals, but in
//!   no error rate built on `5xx`. A handler that panics counts as `5xx`. Requests that matched no route
//!   share the label `unmatched`, so scanners cannot grow the series. A hard cap on distinct
//!   series folds anything beyond it into one `other` series.
//!   A request ends when its response **headers** are ready: an event stream or a download that is
//!   still being sent is no longer in flight, its latency is the time to the headers, and a body that
//!   fails midway keeps the class of its status.
//! * [`endpoint`] is the scrape handler: `Authorization: Bearer <token>`, compared in constant
//!   time; without a configured token it answers 503 (the endpoint is unavailable).
//! * Gauges from other sources (job queue, DB pool) come from a [`Collector`] run at scrape time.
//!
//! The scrape endpoint is meant to be reached on localhost or an internal network only; the
//! token is a second line of defence, not a reason to expose it publicly.

use std::{
    collections::HashMap,
    fmt::Write as _,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicI64, Ordering},
    },
    time::Instant,
};

use axum::{
    body::Body,
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::Response,
};
use subtle::ConstantTimeEq;

/// Latency bucket upper bounds in seconds.
const BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
/// Most distinct (route, method, class) series kept.
const MAX_SERIES: usize = 2000;
const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Extra text-format lines produced at scrape time (gauges that live in the database or pool).
pub type Collector = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = String> + Send>> + Send + Sync>;

#[derive(Default, Clone)]
struct Series {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

/// Method and status class.
type Labels = (&'static str, &'static str);

/// The series by route. The route is looked up on its own, so a request copies its text only when it is the
/// first of that route.
#[derive(Default)]
struct Registry {
    routes: HashMap<Arc<str>, HashMap<Labels, Series>>,
    /// Series over all routes, for [`MAX_SERIES`].
    len: usize,
}

impl Registry {
    fn update(&mut self, route: &str, labels: Labels, change: impl FnOnce(&mut Series)) {
        let known = self
            .routes
            .get(route)
            .is_some_and(|s| s.contains_key(&labels));
        let route = if known || self.len < MAX_SERIES {
            route
        } else {
            "other"
        };
        if !self.routes.contains_key(route) {
            self.routes.insert(route.into(), HashMap::new());
        }
        if let Some(series) = self.routes.get_mut(route) {
            change(series.entry(labels).or_insert_with(|| {
                self.len += 1;
                Series::default()
            }));
        }
    }
}

#[derive(Default)]
struct Inner {
    series: Mutex<Registry>,
    in_flight: AtomicI64,
}

/// Shared registry; cheap to clone.
#[derive(Clone, Default)]
pub struct Metrics {
    inner: Arc<Inner>,
}

fn method_label(m: &axum::http::Method) -> &'static str {
    match m.as_str() {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        _ => "OTHER",
    }
}

fn class_label(status: u16) -> &'static str {
    match status {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

/// Prometheus label value escaping.
fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// One running request. It is recorded on drop, which also covers a client that disconnects
/// mid-request and a handler that panics: no request is missed and the gauge never drifts.
struct Running {
    metrics: Metrics,
    /// `None` when no route matched.
    route: Option<MatchedPath>,
    method: &'static str,
    started: Instant,
    /// Status class of the response; `None` until there is one.
    class: Option<&'static str>,
}

impl Running {
    fn enter(metrics: Metrics, route: Option<MatchedPath>, method: &'static str) -> Self {
        metrics.inner.in_flight.fetch_add(1, Ordering::Relaxed);
        Self {
            metrics,
            route,
            method,
            started: Instant::now(),
            class: None,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.metrics.inner.in_flight.fetch_sub(1, Ordering::Relaxed);
        let class = self.class.unwrap_or_else(|| {
            if std::thread::panicking() {
                class_label(500)
            } else {
                "cancelled"
            }
        });
        let seconds = self.started.elapsed().as_secs_f64();
        let route = self.route.as_ref().map_or("unmatched", MatchedPath::as_str);
        self.metrics.add(route, self.method, class, seconds);
    }
}

impl Metrics {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one finished request. `route` must be a template, never a raw path.
    pub fn record(&self, route: &str, method: &'static str, status: u16, seconds: f64) {
        self.add(route, method, class_label(status), seconds);
    }

    fn add(&self, route: &str, method: &'static str, class: &'static str, seconds: f64) {
        // One NaN or negative sample would spoil the sum for the life of the process.
        let seconds = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        let mut map = self
            .inner
            .series
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.update(route, (method, class), |s| {
            s.count += 1;
            s.sum += seconds;
            for (i, le) in BUCKETS.iter().enumerate() {
                if seconds <= *le {
                    s.buckets[i] += 1;
                }
            }
        });
    }

    /// axum middleware: `.layer(middleware::from_fn_with_state(metrics, Metrics::layer))`.
    /// Must be applied with `Router::layer` (not around it) so the matched route is known.
    pub async fn layer(State(m): State<Metrics>, req: Request, next: Next) -> Response {
        let route = req.extensions().get::<MatchedPath>().cloned();
        let mut running = Running::enter(m, route, method_label(req.method()));
        let resp = next.run(req).await;
        running.class = Some(class_label(resp.status().as_u16()));
        resp
    }

    /// The HTTP metrics in Prometheus text format.
    #[must_use]
    pub fn render(&self) -> String {
        // Copied under the lock and written after it: requests wait for the copy only.
        let mut rows: Vec<(Arc<str>, Labels, Series)> = self
            .inner
            .series
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .routes
            .iter()
            .flat_map(|(route, series)| {
                series
                    .iter()
                    .map(|(labels, s)| (Arc::clone(route), *labels, s.clone()))
            })
            .collect();
        rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let mut out = String::new();
        out.push_str(
            "# HELP app_http_requests_total Requests by route template, method and status class.\n",
        );
        out.push_str("# TYPE app_http_requests_total counter\n");
        for (route, (method, class), s) in &rows {
            let _ = writeln!(
                out,
                "app_http_requests_total{{route=\"{}\",method=\"{method}\",status=\"{class}\"}} {}",
                esc(route),
                s.count
            );
        }
        out.push_str(
            "# HELP app_http_request_duration_seconds Time to the response headers by route template.\n",
        );
        out.push_str("# TYPE app_http_request_duration_seconds histogram\n");
        for (route, (method, class), s) in &rows {
            let labels = format!(
                "route=\"{}\",method=\"{method}\",status=\"{class}\"",
                esc(route)
            );
            for (i, le) in BUCKETS.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "app_http_request_duration_seconds_bucket{{{labels},le=\"{le}\"}} {}",
                    s.buckets[i]
                );
            }
            let _ = writeln!(
                out,
                "app_http_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {}",
                s.count
            );
            let _ = writeln!(
                out,
                "app_http_request_duration_seconds_sum{{{labels}}} {}",
                s.sum
            );
            let _ = writeln!(
                out,
                "app_http_request_duration_seconds_count{{{labels}}} {}",
                s.count
            );
        }
        out.push_str(
            "# HELP app_http_requests_in_flight Requests whose response has not started.\n",
        );
        out.push_str("# TYPE app_http_requests_in_flight gauge\n");
        let _ = writeln!(
            out,
            "app_http_requests_in_flight {}",
            self.inner.in_flight.load(Ordering::Relaxed).max(0)
        );
        out
    }
}

/// Scrape endpoint state.
#[derive(Clone)]
pub struct Endpoint {
    /// The registry whose HTTP metrics are served.
    pub metrics: Metrics,
    /// Bearer token; `None` or an empty one makes the endpoint answer 503.
    pub token: Option<Arc<str>>,
    /// Extra lines appended to the HTTP metrics on each authorised scrape. After two seconds the scrape goes
    /// on without them: the collector is dropped and `app_metrics_collector_up` is 0.
    pub collector: Option<Collector>,
}

/// Constant-time token check of an `Authorization` header. An empty configured `token` matches
/// nothing. Only the length of the token can be learned from timing, never its content.
#[must_use]
pub fn bearer_matches(headers: &HeaderMap, token: &str) -> bool {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, rest) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
        })
        .unwrap_or("");
    !token.is_empty() && bool::from(given.as_bytes().ct_eq(token.as_bytes()))
}

fn plain(status: StatusCode, body: &'static str) -> Response {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    r
}

/// How long a scrape waits for the collector. Scrapers give up after ten seconds, and a collector that
/// waits for a busy database must not take the HTTP metrics down with it.
const COLLECTOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `GET /metrics` handler.
pub async fn endpoint(State(e): State<Endpoint>, headers: HeaderMap) -> Response {
    let Some(token) = e.token.as_deref().filter(|t| !t.is_empty()) else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "metrics unavailable\n");
    };
    if !bearer_matches(&headers, token) {
        let mut r = plain(StatusCode::UNAUTHORIZED, "unauthorized\n");
        r.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return r;
    }
    let mut body = e.metrics.render();
    if let Some(c) = &e.collector {
        let extra = tokio::time::timeout(COLLECTOR_TIMEOUT, c()).await;
        body.push_str("# TYPE app_metrics_collector_up gauge\n");
        body.push_str(if extra.is_ok() {
            "app_metrics_collector_up 1\n"
        } else {
            "app_metrics_collector_up 0\n"
        });
        body.push_str(&extra.unwrap_or_default());
    }
    let mut r = Response::new(Body::from(body));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(CONTENT_TYPE),
    );
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    r
}

/// Escapes a label value for collectors that write their own lines.
#[must_use]
pub fn escape_label(v: &str) -> String {
    esc(v)
}
