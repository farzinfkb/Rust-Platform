//! A workspace behind the gate, with a provider that answers what the test wants.
#![allow(dead_code, reason = "each file of tests uses a part")]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kit_crypto::Key;
use kit_db::sqlx::pool::PoolConnection;
use kit_db::sqlx::{self, AssertSqlSafe, PgPool, Postgres};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_egress::Secret;
use kit_llm::core::{ModelRoute, ProviderId};
use kit_llm::{KeyCheck, KeyContext, KeyResolver, ListError, ListedModel, StaticKeys};
use kit_tenant::ScopeId;
use mod_ai_usage::core::{LimitRule, Period};
use mod_ai_usage::{
    AiUsage, KeyVault, MIGRATIONS, ProviderAdmin, TaskSpec, UsageGate, UsageWarning, Workspaces,
};
use ports::PortError;
use ports::llm_catalog::{ModelCatalogPort, ModelCheck, ModelInfo, ModelNeed, ModelPrice};
use ports::llm_chat::{
    CallMeta, ChatError, ChatMessage, ChatRequest, ChatResponse, ChatStop, ChatUsage, ContentPart,
    LlmChatPort,
};

pub(crate) const REPLY: &str = "reply";
pub(crate) const DIGEST: &str = "digest";
pub(crate) const MAIN: &str = "acme/large";
pub(crate) const SPARE: &str = "other/small";
pub(crate) const DIRECT: &str = "direct/anthropic/model-x";
pub(crate) const PERSON: Uuid = Uuid::from_u128(1);
pub(crate) const OWN_KEY: &str = "sk-own-0123456789abcd";

pub(crate) type Answer = Result<ChatResponse, ChatError>;

/// Answers in turn, and with [`paid`] when nothing is left.
#[derive(Default)]
pub(crate) struct Provider {
    pub(crate) asked: Mutex<Vec<ChatRequest>>,
    pub(crate) answers: Mutex<VecDeque<Answer>>,
    /// Holds every call while somebody has it.
    pub(crate) gate: tokio::sync::Mutex<()>,
    /// Where it gets the key of a call, when a test cares.
    pub(crate) keys: Mutex<Option<Arc<KeyVault>>>,
}

#[async_trait]
impl LlmChatPort for Provider {
    fn is_configured(&self) -> bool {
        true
    }

    async fn chat(&self, request: ChatRequest) -> Answer {
        let route = request.model.route.clone();
        let scope = request.meta.scope.unwrap_or(ScopeId::from_uuid(PERSON));
        self.asked.lock().unwrap().push(request);
        let _open = self.gate.lock().await;
        let keys = self.keys.lock().unwrap().clone();
        if let Some(keys) = keys {
            let provider = ModelRoute::parse(&route).unwrap().provider();
            let key = KeyContext::new(Some(scope), provider, REPLY);
            let key = keys.resolve(&key).await;
            key.map_err(|_| ChatError::KeysUnavailable)?;
        }
        let next = self.answers.lock().unwrap().pop_front();
        next.unwrap_or_else(|| Ok(paid(&route, 2_000)))
    }
}

/// An answer that cost this much.
pub(crate) fn paid(route: &str, cost: u64) -> ChatResponse {
    let mut answer = unpaid(route, 100, 10);
    answer.usage.cost_micro_usd = Some(cost);
    answer
}

/// An answer of a provider that does not say what it cost.
pub(crate) fn unpaid(route: &str, input: u32, output: u32) -> ChatResponse {
    let parts = vec![ContentPart::Text("hello".to_owned())];
    let mut answer = ChatResponse::new(route, parts, ChatStop::EndTurn);
    answer.usage = ChatUsage::new(input, output);
    answer
}

/// What the application tells, and what it hears.
pub(crate) struct Shops {
    pub(crate) zone: Mutex<String>,
    pub(crate) budget: Mutex<Option<u64>>,
    pub(crate) heard: Mutex<Vec<UsageWarning>>,
    pub(crate) deaf: Mutex<bool>,
}

#[async_trait]
impl Workspaces for Shops {
    async fn time_zone(&self, _: ScopeId) -> Result<String, PortError> {
        Ok(self.zone.lock().unwrap().clone())
    }

    async fn shared_daily_budget(&self, _: ScopeId) -> Result<Option<u64>, PortError> {
        Ok(*self.budget.lock().unwrap())
    }

    async fn warn(&self, _: ScopeId, warning: &UsageWarning) -> Result<(), PortError> {
        if *self.deaf.lock().unwrap() {
            return Err(PortError("no line".to_owned()));
        }
        self.heard.lock().unwrap().push(warning.clone());
        Ok(())
    }
}

/// Models by route with what they can do. `None`: it does not answer.
#[derive(Default)]
pub(crate) struct Catalog {
    pub(crate) models: Mutex<Option<HashMap<String, Vec<ModelNeed>>>>,
    pub(crate) prices: Mutex<HashMap<String, ModelPrice>>,
}

#[async_trait]
impl ModelCatalogPort for Catalog {
    async fn list(&self) -> Option<Vec<ModelInfo>> {
        None
    }

    async fn info(&self, route: &str) -> Option<ModelInfo> {
        let mut info = ModelInfo::new(route, route);
        info.price = self.prices.lock().unwrap().get(route).copied();
        Some(info)
    }

    async fn check(&self, route: &str, needs: &[ModelNeed]) -> ModelCheck {
        let models = self.models.lock().unwrap();
        let Some(models) = models.as_ref() else {
            return ModelCheck::Unreachable;
        };
        let Some(able) = models.get(route) else {
            return ModelCheck::Unknown;
        };
        let lacking = needs.iter().find(|need| !able.contains(need));
        lacking.map_or(ModelCheck::Ok, |need| ModelCheck::Lacks(*need))
    }
}

/// What the providers say of any key.
pub(crate) struct Office {
    pub(crate) says: Mutex<KeyCheck>,
    pub(crate) models: Mutex<Result<Vec<ListedModel>, ListError>>,
    pub(crate) shown: Mutex<Vec<String>>,
}

#[async_trait]
impl ProviderAdmin for Office {
    async fn check_key(&self, _: ProviderId, key: &Secret) -> KeyCheck {
        self.shown.lock().unwrap().push(key.expose().to_owned());
        *self.says.lock().unwrap()
    }

    async fn list_models(
        &self,
        _: ProviderId,
        key: &Secret,
    ) -> Result<Vec<ListedModel>, ListError> {
        self.shown.lock().unwrap().push(key.expose().to_owned());
        self.models.lock().unwrap().clone()
    }
}

pub(crate) const WORKS: KeyCheck = KeyCheck::Ok {
    limit_micro_usd: Some(5_000_000),
    usage_micro_usd: Some(1_000),
};

pub(crate) struct World {
    pub(crate) test: TestDb,
    pub(crate) usage: AiUsage,
    pub(crate) keys: Arc<KeyVault>,
    pub(crate) gate: Arc<UsageGate>,
    pub(crate) provider: Arc<Provider>,
    pub(crate) office: Arc<Office>,
    pub(crate) catalog: Arc<Catalog>,
    pub(crate) shops: Arc<Shops>,
    pub(crate) scope: ScopeId,
}

pub(crate) fn key(byte: u8) -> Key {
    Key::from_bytes([byte; 32])
}

impl World {
    /// The application has a key for the gateway, and none for any provider.
    pub(crate) async fn new() -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        let pool = test.db().pool().clone();
        let usage = AiUsage::new(&[
            TaskSpec::new(REPLY, 1_000).needs(ModelNeed::Tools),
            TaskSpec::new(DIGEST, 4_000),
        ]);
        let shared = StaticKeys::new().with(ProviderId::OpenRouter, Secret::new("sk-shared"));
        let office = Arc::new(Office {
            says: Mutex::new(WORKS),
            models: Mutex::new(Ok(Vec::new())),
            shown: Mutex::default(),
        });
        let vault = Arc::new(key(1));
        let keys = KeyVault::new(pool.clone(), vault, Arc::new(shared), office.clone());
        let keys = Arc::new(keys);
        let provider = Arc::new(Provider::default());
        let catalog = Arc::new(Catalog::default());
        let shops = Arc::new(Shops {
            zone: Mutex::new("UTC".to_owned()),
            budget: Mutex::default(),
            heard: Mutex::default(),
            deaf: Mutex::default(),
        });
        let gate = UsageGate::new(
            pool,
            usage.clone(),
            keys.clone(),
            provider.clone(),
            catalog.clone(),
            shops.clone(),
        );
        Self {
            test,
            usage,
            keys,
            gate: Arc::new(gate),
            provider,
            office,
            catalog,
            shops,
            scope: ScopeId::from_uuid(new_id()),
        }
    }

    pub(crate) fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    pub(crate) async fn conn(&self) -> PoolConnection<Postgres> {
        self.pool().acquire().await.unwrap()
    }

    pub(crate) async fn exec(&self, sql: &str) {
        let done = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()));
        done.execute(self.pool()).await.unwrap();
    }

    /// The same world with a gate that asks other providers, too.
    pub(crate) fn patient(&self) -> UsageGate {
        let gate = UsageGate::new(
            self.pool().clone(),
            self.usage.clone(),
            self.keys.clone(),
            self.provider.clone(),
            self.catalog.clone(),
            self.shops.clone(),
        );
        gate.client_fallbacks(true)
    }

    pub(crate) fn will_answer(&self, answers: impl IntoIterator<Item = Answer>) {
        self.provider.answers.lock().unwrap().extend(answers);
    }

    /// Waits until this many calls have reached the provider.
    pub(crate) async fn until_asked(&self, calls: usize) {
        while self.provider.asked.lock().unwrap().len() < calls {
            tokio::task::yield_now().await;
        }
    }

    pub(crate) async fn count(&self, from: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM ai_usage.{from}");
        let count = sqlx::query_scalar(AssertSqlSafe(sql));
        count.fetch_one(self.pool()).await.unwrap()
    }

    pub(crate) async fn limit(&self, rules: &[LimitRule]) {
        let mut conn = self.conn().await;
        let set = self.usage.set_limits(&mut conn, self.scope, rules).await;
        assert_eq!(set.unwrap().len(), rules.len());
    }

    pub(crate) async fn own_key(&self, provider: ProviderId) {
        let key = Secret::new(OWN_KEY);
        let set = self.keys.set(self.scope, provider, &key, Some(PERSON));
        set.await.unwrap();
    }

    pub(crate) async fn ask(&self, task: &str, routes: &[&str]) -> Answer {
        self.gate.chat(request(self.scope, task, routes)).await
    }

    /// `(model, served_model, key_source, status, spent)` of all calls, in the order in which they were made.
    pub(crate) async fn calls(&self) -> Vec<(String, Option<String>, String, String, i64)> {
        sqlx::query_as(
            "SELECT model, served_model, key_source, status, spent_micro_usd FROM ai_usage.ledger
              ORDER BY created_at, id",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// The tokens of the prompts and the answers, in the same order.
    pub(crate) async fn tokens(&self) -> Vec<(Option<i64>, Option<i64>)> {
        sqlx::query_as(
            "SELECT input_tokens, output_tokens FROM ai_usage.ledger ORDER BY created_at, id",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// What the last call left.
    pub(crate) async fn last(&self) -> (String, i64) {
        let last = self.calls().await.pop().unwrap();
        (last.3, last.4)
    }

    /// A call in the past.
    pub(crate) async fn past(&self, scope: ScopeId, ago: &str, model: &str, cost: i64) {
        self.exec(&format!(
            "WITH made AS (
                 INSERT INTO ai_usage.ledger (id, scope_id, task, model, routes, served_model, key_source,
                                              estimate_micro_usd, cost_micro_usd, status, created_at)
                 VALUES ('{}', '{scope}', '{REPLY}', '{model}', ARRAY['{model}'], '{model}', 'shared', 1, {cost},
                         'settled', now() - interval '{ago}')
                 RETURNING *)
             INSERT INTO ai_usage.sums
             SELECT scope_id, date_bin('15 minutes', created_at, 'epoch'), task, served_model, key_source,
                    spent_micro_usd, 1
               FROM made
             ON CONFLICT (scope_id, start_at, task, model, key_source) DO UPDATE
                SET spent_micro_usd = sums.spent_micro_usd + EXCLUDED.spent_micro_usd, requests = sums.requests + 1",
            new_id()
        ))
        .await;
    }
}

pub(crate) fn request(scope: ScopeId, task: &str, routes: &[&str]) -> ChatRequest {
    let meta = CallMeta::of(scope, task);
    let mut request = ChatRequest::new(routes[0], meta, vec![ChatMessage::user("hi")], 100_000);
    request.model.fallbacks = routes[1..].iter().map(|&one| one.to_owned()).collect();
    request
}

pub(crate) fn money(cap: u64) -> LimitRule {
    let mut rule = LimitRule::new(Period::Day);
    rule.cap_micro_usd = Some(cap);
    rule
}

pub(crate) fn calls(cap: u64) -> LimitRule {
    let mut rule = LimitRule::new(Period::Day);
    rule.cap_requests = Some(cap);
    rule
}

pub(crate) fn of_model(mut rule: LimitRule, model: &str) -> LimitRule {
    rule.model = Some(model.to_owned());
    rule
}

pub(crate) fn able(models: &[(&str, &[ModelNeed])]) -> Option<HashMap<String, Vec<ModelNeed>>> {
    let models = models.iter();
    Some(
        models
            .map(|(route, needs)| ((*route).to_owned(), needs.to_vec()))
            .collect(),
    )
}
