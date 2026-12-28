//! The public list of models of the gateway.

use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kit_egress::Egress;
use ports::llm_catalog::{
    ModelCaps, ModelCatalogPort, ModelCheck, ModelInfo, ModelNeed, ModelPrice,
};
use serde_json::Value;
use tokio::sync::Mutex;

use super::{
    decimal::scaled_up_json,
    http::{Call, Failure, json},
    provider,
    wire::{count, take_list, take_text},
};
use crate::core::{ModelRoute, ProviderId, catalog_id_of};

/// Models asked for at a time, and how often at most: a list that never ends is cut.
const PAGE: usize = 500;
const MAX_PAGES: usize = 20;
const MAX_PAGE_BYTES: usize = 8 << 20;
/// The whole list may take as long as this many requests.
const MAX_TIMEOUTS: u32 = 4;

/// Settings of an [`OpenRouterCatalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogConfig {
    /// How long a list is used. The default is six hours.
    pub ttl: Duration,
    /// How old the list may be to say that a model does not exist, and how long nothing is asked again after a
    /// failure. The default is a minute.
    pub fresh: Duration,
    /// The limit of one request, and a quarter of that of a list with many pages. The default is five seconds.
    pub timeout: Duration,
    /// Another address of the gateway, without `/models`.
    pub base_url: Option<String>,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        CatalogConfig {
            ttl: Duration::from_secs(6 * 60 * 60),
            fresh: Duration::from_secs(60),
            timeout: Duration::from_secs(5),
            base_url: None,
        }
    }
}

struct List {
    /// By name.
    models: Vec<ModelInfo>,
    read_at: Instant,
}

impl List {
    fn find(&self, route: &str) -> Option<&ModelInfo> {
        let id = catalog_id_of(self.models.iter().map(|m| m.id.as_str()), route)?;
        self.models.iter().find(|m| m.id == id)
    }
}

/// [`ModelCatalogPort`] with the list of OpenRouter, which needs no key. It is kept in memory, so share one per
/// process. A list that cannot be read again stays in use. A direct route is looked up by
/// [`catalog_id_of`]; the price is then the one at the gateway, which is as a rule that of the provider.
pub struct OpenRouterCatalog {
    egress: Arc<Egress>,
    config: CatalogConfig,
    list: RwLock<Option<Arc<List>>>,
    /// Held while the list is read, so that one call asks for all. When the last attempt failed.
    failed_at: Mutex<Option<Instant>>,
}

impl fmt::Debug for OpenRouterCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenRouterCatalog")
            .field("config", &self.config)
            .field("models", &self.kept().map(|l| l.models.len()))
            .finish_non_exhaustive()
    }
}

impl OpenRouterCatalog {
    /// A catalog that has read nothing yet.
    #[must_use]
    pub fn new(egress: Arc<Egress>, config: CatalogConfig) -> Self {
        OpenRouterCatalog {
            egress,
            config,
            list: RwLock::new(None),
            failed_at: Mutex::new(None),
        }
    }

    fn kept(&self) -> Option<Arc<List>> {
        let list = self.list.read().unwrap_or_else(PoisonError::into_inner);
        list.clone()
    }

    /// A list not older than `age`, or the one there is when none can be read. Without `wait` an old one is also taken
    /// while another call reads.
    async fn read(&self, age: Duration, wait: bool) -> Option<Arc<List>> {
        let young = |list: &Option<Arc<List>>| {
            list.as_ref()
                .is_some_and(|list| list.read_at.elapsed() < age)
        };
        let kept = self.kept();
        if young(&kept) {
            return kept;
        }
        let mut failed_at = match self.failed_at.try_lock() {
            Ok(free) => free,
            Err(_) if kept.is_some() && !wait => return kept,
            Err(_) => self.failed_at.lock().await,
        };
        // Another call may have read it meanwhile.
        let kept = self.kept();
        if young(&kept) || failed_at.is_some_and(|at| at.elapsed() < self.config.fresh) {
            return kept;
        }
        // Counts as failed until it is done, should the caller give up.
        *failed_at = Some(Instant::now());
        let limit = self.config.timeout.saturating_mul(MAX_TIMEOUTS);
        let read = tokio::time::timeout(limit, self.fetch()).await;
        match read.unwrap_or(Err(Failure::Timeout)) {
            Ok(models) => {
                *failed_at = None;
                let list = Arc::new(List {
                    models,
                    read_at: Instant::now(),
                });
                *self.list.write().unwrap_or_else(PoisonError::into_inner) = Some(list.clone());
                Some(list)
            }
            Err(failure) => {
                *failed_at = Some(Instant::now());
                tracing::warn!(failure = ?failure, kept = kept.is_some(), "llm model list not read");
                kept
            }
        }
    }

    async fn fetch(&self) -> Result<Vec<ModelInfo>, Failure> {
        let base = self.config.base_url.as_deref();
        let base = base.unwrap_or(provider::base_url(ProviderId::OpenRouter));
        let base = base.trim_end_matches('/');
        let mut models = Vec::new();
        let mut seen = HashSet::new();
        for page in 0..MAX_PAGES {
            let url = format!("{base}/models?limit={PAGE}&offset={}", page * PAGE);
            let call = Call {
                url: &url,
                headers: Vec::new(),
                body: None,
                timeout: self.config.timeout,
                max: MAX_PAGE_BYTES,
            };
            let mut answer = json(&self.egress, call).await?;
            if !answer.get("data").is_some_and(Value::is_array) {
                return Err(Failure::Unreadable);
            }
            let rows = take_list(&mut answer, "data");
            let (before, last) = (models.len(), rows.len() < PAGE);
            let new = rows.into_iter().filter_map(model);
            models.extend(new.filter(|m| seen.insert(m.id.clone())));
            // Without paging every page is the first one again.
            if last || models.len() == before {
                break;
            }
        }
        if models.is_empty() {
            return Err(Failure::Unreadable);
        }
        models.sort_by_cached_key(|m| (m.name.to_lowercase(), m.id.clone()));
        Ok(models)
    }
}

/// A row of the list. `None` when no route can name it.
fn model(mut row: Value) -> Option<ModelInfo> {
    let id = take_text(&mut row, "id")?;
    ModelRoute::parse(&id)?;
    let name = take_text(&mut row, "name").unwrap_or_else(|| id.clone());
    let mut info = ModelInfo::new(id, name);
    info.context_length = count(&row, "/context_length");
    // Dollars per token; a price that depends on the call is given as -1.
    let price = |pointer| scaled_up_json(row.pointer(pointer)?, 12);
    info.price = price("/pricing/prompt")
        .zip(price("/pricing/completion"))
        .map(|(input, output)| ModelPrice::new(input, output));
    let parameters = row.get("supported_parameters").and_then(Value::as_array);
    let inputs = row.pointer("/architecture/input_modalities");
    let inputs = inputs.and_then(Value::as_array);
    info.caps = parameters.zip(inputs).map(|(parameters, inputs)| {
        let reads = |what: &str| inputs.iter().any(|i| i == what);
        let mut caps = ModelCaps::default();
        caps.tools = parameters.iter().any(|p| p == "tools");
        caps.image = reads("image");
        caps.file = reads("file");
        caps.audio = reads("audio");
        caps
    });
    Some(info)
}

#[async_trait]
impl ModelCatalogPort for OpenRouterCatalog {
    async fn list(&self) -> Option<Vec<ModelInfo>> {
        Some(self.read(self.config.ttl, false).await?.models.clone())
    }

    async fn info(&self, route: &str) -> Option<ModelInfo> {
        self.read(self.config.ttl, false)
            .await?
            .find(route)
            .cloned()
    }

    async fn check(&self, route: &str, needs: &[ModelNeed]) -> ModelCheck {
        let Some(parsed) = ModelRoute::parse(route) else {
            return ModelCheck::Unknown;
        };
        let Some(mut list) = self.read(self.config.ttl, false).await else {
            return ModelCheck::Unreachable;
        };
        if list.find(route).is_none() {
            if parsed.provider() != ProviderId::OpenRouter {
                return ModelCheck::Ok;
            }
            // It may be newer than the list.
            let Some(newer) = self.read(self.config.fresh, true).await else {
                return ModelCheck::Unreachable;
            };
            list = newer;
        }
        let Some(model) = list.find(route) else {
            return if list.read_at.elapsed() < self.config.fresh {
                ModelCheck::Unknown
            } else {
                ModelCheck::Unreachable
            };
        };
        let lacks = |need: &&ModelNeed| model.caps.is_some_and(|caps| !caps.has(**need));
        needs
            .iter()
            .find(lacks)
            .map_or(ModelCheck::Ok, |need| ModelCheck::Lacks(*need))
    }
}
