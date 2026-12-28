//! The steps of a request to an operation.

use std::any::TypeId;
use std::future::Future;
use std::sync::{Arc, PoisonError};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest as _, FromRequestParts as _, RawPathParams, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodFilter, on};
use kit_http::{ApiError, ErrorCode, JsonBody, Path, Query};
use kit_idempotency::core::Fingerprint;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::{Args, Idem, Make, OnOperation, OperationCx, OperationRecord, OperationRules, Spec};
use crate::route::Method;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Run,
    Preview,
}

/// With an answer that the limiter gave: nothing was done.
#[derive(Clone, Copy)]
pub(crate) struct RefusedBeforeWork;

struct Plan {
    spec: Spec,
    purpose: Purpose,
    rules: OperationRules,
}

pub(super) fn handler<S, P, Q, B, O, F, Fut>(spec: Spec, purpose: Purpose, f: F) -> Make<S>
where
    S: Clone + Send + Sync + 'static,
    P: DeserializeOwned + Send + 'static,
    Q: DeserializeOwned + Send + 'static,
    B: DeserializeOwned + Send + 'static,
    O: Serialize + Send + 'static,
    F: Fn(S, OperationCx, Args<P, Q, B>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<O, ApiError>> + Send + 'static,
{
    Box::new(move |rules| {
        let method = match spec.method {
            Method::Get => MethodFilter::GET,
            Method::Post => MethodFilter::POST,
            Method::Put => MethodFilter::PUT,
            Method::Patch => MethodFilter::PATCH,
            Method::Delete => MethodFilter::DELETE,
        };
        let plan = Arc::new(Plan {
            spec,
            purpose,
            rules: rules.clone(),
        });
        on(method, move |State(state): State<S>, request: Request| {
            let (plan, f) = (Arc::clone(&plan), f.clone());
            async move { plan.serve(state, request, f).await }
        })
    })
}

pub(super) fn is_unit<T: 'static>() -> bool {
    TypeId::of::<T>() == TypeId::of::<()>()
}

/// `()` as the type that it is.
fn unit<T: DeserializeOwned>() -> Result<T, ApiError> {
    serde_json::from_value(Value::Null).map_err(|e| ApiError::logged("operation", e))
}

/// The arguments of a request, and how they were sent.
struct Sent<A> {
    args: A,
    params: Value,
    body: Value,
}

impl Plan {
    async fn serve<S, P, Q, B, O, F, Fut>(
        &self,
        state: S,
        request: Request,
        f: F,
    ) -> Result<Response, ApiError>
    where
        P: DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + Send + 'static,
        B: DeserializeOwned + Send + 'static,
        O: Serialize + Send + 'static,
        S: Send + 'static,
        F: FnOnce(S, OperationCx, Args<P, Q, B>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<O, ApiError>> + Send + 'static,
    {
        let (parts, body) = request.into_parts();
        let mut cx = OperationCx::new(&parts);
        // Only what is done counts, as for the limits of a tool.
        if let Some(class) = self.spec.rate
            && self.purpose == Purpose::Run
        {
            let Some(limiter) = &self.rules.limiter else {
                return Err(ApiError::logged("operation", "no limiter"));
            };
            if let Err(refusal) = limiter.count(class, &cx).await {
                let mut refusal = refusal.into_response();
                refusal.extensions_mut().insert(RefusedBeforeWork);
                return Ok(refusal);
            }
        }
        let headers = parts.headers.clone();
        let hear = parts.extensions.get::<OnOperation>().cloned();
        let mut sent = read::<P, Q, B>(parts, body).await?;
        cx.if_match = match self.spec.if_match {
            Some(true) => Some(kit_http::etag::require_if_match(&headers)?),
            Some(false) => kit_http::etag::optional_if_match(&headers)?,
            None => None,
        };
        if let Some(version) = cx.if_match {
            sent.params["if_match"] = version.into();
        }
        if self.purpose == Purpose::Preview {
            return Ok(Json(f(state, cx, sent.args).await?).into_response());
        }
        let key = self.key(&headers)?;
        let record = Recorder::begin(hear, &self.spec, &sent, &cx);
        let change = Arc::clone(&cx.change);
        let response = match key {
            None => f(state, cx, sent.args).await.map(|done| self.answer(&done)),
            Some(key) => self.once(key, state, cx, sent, f).await,
        };
        let mut response = response.unwrap_or_else(ApiError::into_response);
        let version = change.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(version) = version.version.filter(|_| response.status().is_success()) {
            response.headers_mut().extend(kit_http::etag::tag(version));
        }
        drop(version);
        Ok(record.end(response))
    }

    fn key<'h>(&self, headers: &'h HeaderMap) -> Result<Option<&'h str>, ApiError> {
        Ok(match self.spec.idem {
            Idem::None => None,
            Idem::Optional => kit_idempotency::key(headers)?,
            Idem::Required => Some(kit_idempotency::required_key(headers)?),
        })
    }

    fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.spec.status).unwrap_or_default()
    }

    fn answer<O: Serialize>(&self, done: &O) -> Response {
        match self.status() {
            StatusCode::NO_CONTENT => StatusCode::NO_CONTENT.into_response(),
            status => (status, Json(done)).into_response(),
        }
    }

    async fn once<S, A, O, F, Fut>(
        &self,
        key: &str,
        state: S,
        cx: OperationCx,
        sent: Sent<A>,
        f: F,
    ) -> Result<Response, ApiError>
    where
        S: Send + 'static,
        A: Send + 'static,
        O: Serialize + Send + 'static,
        F: FnOnce(S, OperationCx, A) -> Fut + Send + 'static,
        Fut: Future<Output = Result<O, ApiError>> + Send + 'static,
    {
        let Some(once) = &self.rules.idempotency else {
            return Err(ApiError::logged("operation", "no place for keys"));
        };
        let route = format!("{} {}", self.spec.method.upper(), self.spec.path);
        let request = Fingerprint::of(&route, &sent.params, &sent.body);
        let owner = cx.owner()?;
        let work = move |claim| {
            let claim = Some(claim);
            f(state, OperationCx { claim, ..cx }, sent.args)
        };
        let answer = once.run(owner, key, request, self.status(), work).await?;
        Ok(answer.into_response())
    }
}

/// Reads the parts that the types ask for.
async fn read<P, Q, B>(mut parts: Parts, body: Body) -> Result<Sent<Args<P, Q, B>>, ApiError>
where
    P: DeserializeOwned + Send + 'static,
    Q: DeserializeOwned + Send + 'static,
    B: DeserializeOwned + Send + 'static,
{
    let path = if is_unit::<P>() {
        unit()?
    } else {
        Path::<P>::from_request_parts(&mut parts, &()).await?.0
    };
    let mut in_path = Map::new();
    if let Ok(raw) = RawPathParams::from_request_parts(&mut parts, &()).await {
        in_path.extend(
            raw.iter()
                .map(|(name, value)| (name.to_owned(), value.into())),
        );
    }
    let mut in_query = Map::new();
    let query = if is_unit::<Q>() {
        unit()?
    } else {
        let pairs = Query::<Vec<(String, String)>>::from_request_parts(&mut parts, &()).await?;
        in_query.extend(
            pairs
                .0
                .into_iter()
                .map(|(name, value)| (name, value.into())),
        );
        Query::<Q>::from_request_parts(&mut parts, &()).await?.0
    };
    let params = json!({"path": in_path, "query": in_query});
    let (body, raw) = if is_unit::<B>() {
        (unit()?, Value::Null)
    } else {
        let whole = Request::from_parts(parts.clone(), body);
        let bytes = Bytes::from_request(whole, &()).await?;
        let again = Request::from_parts(parts, Body::from(bytes.clone()));
        let JsonBody(body) = JsonBody::<B>::from_request(again, &()).await?;
        let raw = serde_json::from_slice(&bytes);
        let bad = |_| ApiError::validation().field("body", "body_malformed");
        (body, raw.map_err(bad)?)
    };
    Ok(Sent {
        args: Args { path, query, body },
        params,
        body: raw,
    })
}

/// Tells of a request that runs.
struct Recorder(Option<(OnOperation, OperationRecord, OperationCx)>);

impl Recorder {
    fn begin<A>(hear: Option<OnOperation>, spec: &Spec, sent: &Sent<A>, cx: &OperationCx) -> Self {
        Self(hear.map(|hear| {
            let args = json!({
                "path": sent.params["path"],
                "query": sent.params["query"],
                "body": sent.body,
            });
            let record = OperationRecord {
                operation: spec.id,
                args: spec.kept.map_or_else(|| args.clone(), |keep| keep(&args)),
                before: None,
                target_id: None,
                status: None,
                error_code: None,
                replayed: false,
            };
            (hear.0)(&record);
            (hear, record, cx.clone())
        }))
    }

    fn end(self, response: Response) -> Response {
        if let Some((hear, mut record, cx)) = self.0 {
            {
                let mut change = cx.change();
                record.before = change.before.take();
                record.target_id = change.target_id.take();
            }
            record.status = Some(response.status());
            record.error_code = response.extensions().get::<ErrorCode>().map(|c| c.0);
            record.replayed = response
                .headers()
                .contains_key(kit_idempotency::core::REPLAYED_HEADER);
            (hear.0)(&record);
        }
        response
    }
}
