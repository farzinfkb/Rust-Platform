//! Conversations read by rules, keywords and a model that does as it is told.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::sqlx::pool::PoolConnection;
use kit_db::sqlx::{self, PgConnection, PgPool, Postgres};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_jobs::Worker;
use kit_kv::{KeyValue, LockExt as _, MemoryKeyValue};
use kit_rules::{Compare, Facts, GroupSpec, RuleSchema};
use kit_tenant::ScopeId;
use mod_triage::core::{Mood, Priority, PrioritySource, Topic, TopicSource};
use mod_triage::{
    CallOutcome, FACT_CATEGORY, FACT_MOOD, FACT_TEXTS, FieldContext, MAX_LIST, MAX_PRIORITY_RULES,
    MIGRATIONS, PriorityRule, PriorityRuleDraft, PriorityRules, Reading, Triage, TriageApp,
    TriageCall, TriageError, TriageField, TriageJob, TriageModel, TriageRead, TriageSettings,
    TriageView, Triaged, ViewMessage, forget, get, hold_priority, list, release_priority,
    restart_topic, set_topic,
};
use ports::PortError;
use ports::llm_chat::{
    ChatError, ChatRequest, ChatResponse, ChatStop, LlmChatPort, OutputFormat, Refusal,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// The application and the model in one.
#[derive(Default)]
struct Fake {
    view: Mutex<Option<TriageView>>,
    settings: Mutex<TriageSettings>,
    answers: Mutex<VecDeque<Result<ChatResponse, ChatError>>>,
    requests: Mutex<Vec<ChatRequest>>,
    priorities: Mutex<Vec<Priority>>,
    calls: Mutex<Vec<TriageCall>>,
    reads: Mutex<Vec<TriageRead>>,
    facts: Mutex<Vec<Facts>>,
    no_model: Mutex<bool>,
    /// So many priorities are not taken.
    refuses: Mutex<usize>,
    /// A call has begun, and may end.
    slow: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    /// Somebody has looked at the conversation, and may go on.
    looks: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

fn at<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap()
}

#[async_trait]
impl TriageApp for Fake {
    async fn view(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        _: Uuid,
    ) -> Result<Option<TriageView>, PortError> {
        let view = at(&self.view).clone();
        let looks = at(&self.looks).clone();
        if let Some((seen, go)) = looks {
            seen.notify_one();
            go.notified().await;
        }
        Ok(view)
    }

    async fn settings(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
    ) -> Result<TriageSettings, PortError> {
        Ok(at(&self.settings).clone())
    }

    async fn model(&self, _: ScopeId, facts: &Facts) -> Result<Option<TriageModel>, PortError> {
        at(&self.facts).push(facts.clone());
        let mut model = TriageModel::new("acme/small");
        model.fallbacks = vec!["acme/large".to_owned()];
        Ok((!*at(&self.no_model)).then_some(model))
    }

    async fn set_priority(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        _: Uuid,
        priority: Priority,
    ) -> Result<(), PortError> {
        let left = std::mem::take(&mut *at(&self.refuses));
        if left > 0 {
            *at(&self.refuses) = left - 1;
            return Err(PortError("the table is locked".to_owned()));
        }
        at(&self.priorities).push(priority);
        Ok(())
    }

    async fn read(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        read: &TriageRead,
    ) -> Result<(), PortError> {
        at(&self.reads).push(read.clone());
        Ok(())
    }

    async fn called(&self, _: ScopeId, call: TriageCall) -> Result<(), PortError> {
        at(&self.calls).push(call);
        Err(PortError("the log is full".to_owned()))
    }
}

#[async_trait]
impl LlmChatPort for Fake {
    fn is_configured(&self) -> bool {
        true
    }

    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, ChatError> {
        at(&self.requests).push(request);
        let slow = at(&self.slow).clone();
        if let Some((begun, go)) = slow {
            begun.notify_one();
            go.notified().await;
        }
        let answer = at(&self.answers).pop_front();
        answer.expect("the model is not asked so often")
    }
}

/// Who the customer says they are.
struct Company;

#[async_trait]
impl TriageField for Company {
    fn name(&self) -> &'static str {
        "company"
    }

    async fn schema(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        _: Uuid,
        view: &TriageView,
    ) -> Result<Option<Value>, PortError> {
        match view.notes.first().map(String::as_str) {
            Some("known") => Ok(None),
            Some("broken") => Err(PortError("no".to_owned())),
            _ => Ok(Some(json!({"type": ["string", "null"]}))),
        }
    }

    fn check(&self, value: Value) -> Option<Value> {
        value.is_string().then_some(value)
    }

    async fn store(
        &self,
        conn: &mut PgConnection,
        context: FieldContext,
        value: Value,
    ) -> Result<(), PortError> {
        let insert = sqlx::query("INSERT INTO public.companies VALUES ($1, $2)");
        let insert = insert.bind(context.subject).bind(&value);
        insert.execute(conn).await?;
        if value == "fails" {
            return Err(PortError("no".to_owned()));
        }
        Ok(())
    }
}

struct World {
    test: TestDb,
    fake: Arc<Fake>,
    locks: Arc<MemoryKeyValue>,
    rules: PriorityRules,
    triage: Triage,
    scope: ScopeId,
    subject: Uuid,
}

impl World {
    async fn new() -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        kit_jobs::migrate(test.db().pool()).await.unwrap();
        let sql = "CREATE TABLE public.companies (subject uuid, name jsonb)";
        sqlx::query(sql).execute(test.db().pool()).await.unwrap();
        let fake = Arc::new(Fake::default());
        at(&fake.settings).reads = true;
        let schema = RuleSchema::new([
            GroupSpec::new("keywords", FACT_TEXTS, Compare::Contains).at_most(20, 60),
            GroupSpec::new("categories", FACT_CATEGORY, Compare::SameKey).at_most(20, 40),
        ]);
        let rules = PriorityRules::new(schema.unwrap());
        let locks = Arc::new(MemoryKeyValue::new());
        let app: Arc<dyn TriageApp> = fake.clone();
        let llm: Arc<dyn LlmChatPort> = fake.clone();
        let store: Arc<dyn KeyValue> = locks.clone();
        let triage = Triage::new(app, llm, store, rules.clone());
        Self {
            test,
            fake,
            locks,
            rules,
            triage: triage.fields(vec![Arc::new(Company)]).unwrap(),
            scope: ScopeId::from_uuid(new_id()),
            subject: new_id(),
        }
    }

    fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    async fn conn(&self) -> PoolConnection<Postgres> {
        self.pool().acquire().await.unwrap()
    }

    /// Runs what is due.
    async fn work(&self) {
        let worker = Worker::new(self.pool().clone()).poll_interval(Duration::from_millis(5));
        let stop = CancellationToken::new();
        let running = tokio::spawn(self.triage.register(worker).run(stop.clone()));
        let due = "SELECT count(*) FROM kit_jobs.jobs
                    WHERE status = 'running' OR (status IN ('queued', 'failed') AND run_at <= now())";
        let over = async {
            while sqlx::query_scalar::<_, i64>(due)
                .fetch_one(self.pool())
                .await
                .unwrap()
                > 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), over)
            .await
            .unwrap();
        stop.cancel();
        running.await.unwrap();
    }

    /// The customer writes. Returns the job.
    fn writes(&self, text: &str) -> TriageJob {
        let message = new_id();
        let mut view = at(&self.fake.view);
        let view = view.get_or_insert_with(|| {
            let mut view = TriageView::new(None, Vec::new());
            view.contact_label = Some("Anna".to_owned());
            view
        });
        view.latest = Some(message);
        view.messages.push(said(true, text));
        TriageJob {
            scope: self.scope,
            subject: self.subject,
            message,
        }
    }

    fn look(&self, change: impl FnOnce(&mut TriageView)) {
        change(at(&self.fake.view).as_mut().unwrap());
    }

    fn answer(&self, value: Value) {
        let mut answer = ChatResponse::new("acme/large", Vec::new(), ChatStop::ToolUse);
        answer.structured = Some(value);
        self.answers(Ok(answer));
    }

    fn answers(&self, answer: Result<ChatResponse, ChatError>) {
        at(&self.fake.answers).push_back(answer);
    }

    fn topics(&self, topics: &[(&str, &[&str])]) {
        let topics = topics.iter().map(|(name, keywords)| Topic {
            name: (*name).to_owned(),
            keywords: keywords.iter().map(|word| (*word).to_owned()).collect(),
        });
        at(&self.fake.settings).topics = topics.collect();
    }

    async fn run(&self, job: TriageJob) -> Triaged {
        self.triage.run(self.pool(), job).await.unwrap()
    }

    async fn reading(&self) -> Reading {
        let mut conn = self.conn().await;
        let reading = get(&mut conn, self.scope, self.subject).await.unwrap();
        reading.expect("something is known")
    }

    async fn rule(&self, name: &str, priority: Priority, conditions: Value) -> PriorityRule {
        let mut conn = self.conn().await;
        let draft = draft(name, priority, conditions);
        let rule = self.rules.create(&mut conn, self.scope, draft).await;
        rule.unwrap()
    }

    fn asked(&self) -> usize {
        at(&self.fake.requests).len()
    }

    /// The names of the values that the model was asked for last.
    fn tool(&self) -> Vec<String> {
        let requests = at(&self.fake.requests);
        let OutputFormat::ForcedTool(tool) = &requests.last().unwrap().output else {
            panic!("no tool");
        };
        let all = tool.input_schema["properties"].as_object().unwrap();
        all.keys().cloned().collect()
    }

    async fn companies(&self) -> Vec<Value> {
        let sql = "SELECT name FROM public.companies";
        sqlx::query_scalar(sql)
            .fetch_all(self.pool())
            .await
            .unwrap()
    }
}

fn said(from_customer: bool, text: &str) -> ViewMessage {
    ViewMessage {
        from_customer,
        text: text.to_owned(),
        shown: None,
        at: Utc::now(),
    }
}

fn draft(name: &str, priority: Priority, conditions: Value) -> PriorityRuleDraft {
    PriorityRuleDraft {
        name: name.to_owned(),
        priority,
        conditions,
        enabled: true,
    }
}

fn full(score: u8) -> Value {
    json!({
        "summary": "Wants boots", "overview": "Asked for boots.", "mood": "worried", "intent": "buy boots",
        "category": "sales", "topic": "Shoes", "score": score, "reason": "ready to buy", "company": "Acme",
    })
}

#[tokio::test]
async fn the_model_reads_a_conversation() {
    let w = World::new().await;
    w.topics(&[("Shoes", &["sneaker"])]);
    let job = w.writes("Do you have boots?");
    w.answer(full(80));
    assert_eq!(w.run(job).await, Triaged::Read);
    let read = w.reading().await;
    assert_eq!(read.summary.as_deref(), Some("Wants boots"));
    assert_eq!(read.overview.as_deref(), Some("Asked for boots."));
    assert_eq!((read.mood, read.score), (Some(Mood::Worried), Some(80)));
    assert_eq!(read.intent.as_deref(), Some("buy boots"));
    assert_eq!(read.category.as_deref(), Some("sales"));
    assert_eq!(read.topic.as_deref(), Some("Shoes"));
    assert_eq!(read.topic_source, Some(TopicSource::Ai));
    assert_eq!(read.read_message, Some(job.message));
    assert_eq!(read.priority_source, PrioritySource::Auto);
    assert_eq!(read.priority_reason.as_deref(), Some("ready to buy"));
    assert_eq!(*at(&w.fake.priorities), [Priority::High]);
    assert_eq!(w.companies().await, ["Acme"]);
    {
        let reads = at(&w.fake.reads);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].priority, Some(Priority::High));
        assert_eq!(reads[0].topic.as_deref(), Some("Shoes"));
        // That the log is full costs nothing.
        let calls = at(&w.fake.calls);
        assert_eq!(calls[0].outcome, CallOutcome::Read);
        assert_eq!(calls[0].reason, "high · sales");
        assert_eq!(calls[0].route.as_deref(), Some("acme/large"));
        let requests = at(&w.fake.requests);
        assert_eq!(requests[0].model.fallbacks, ["acme/large"]);
        assert_eq!(requests[0].meta.scope, Some(w.scope));
        let shown = format!("{:?}{:?}{read:?}{reads:?}", calls[0], requests[0]);
        let shown = format!("{shown}{:?}", at(&w.fake.view));
        for word in ["Anna", "boots", "sales"] {
            assert!(!shown.contains(word), "{shown}");
        }
    }

    // The same message again: no second call.
    assert_eq!(w.run(job).await, Triaged::Rules);
    let known = w.triage.now(w.pool(), job).await.unwrap().unwrap();
    assert_eq!(known.summary.as_deref(), Some("Wants boots"));
    assert_eq!(w.asked(), 1);

    // The next one: what is known goes along, the topic is no question any more.
    let next = w.writes("Hello?");
    w.answer(json!({"summary": "Waits", "score": 50, "category": null, "company": null}));
    let read = w.triage.now(w.pool(), next).await.unwrap().unwrap();
    assert_eq!(read.summary.as_deref(), Some("Waits"));
    assert_eq!(read.overview.as_deref(), Some("Asked for boots."));
    assert_eq!((read.mood, read.category), (Some(Mood::Worried), None));
    assert_eq!(read.topic.as_deref(), Some("Shoes"));
    assert!(!w.tool().contains(&"topic".to_owned()));
    assert_eq!(at(&w.fake.requests)[1].messages.len(), 3);
    let facts = format!("{:?}", at(&w.fake.facts)[1]);
    assert!(facts.contains(FACT_MOOD), "{facts}");
    assert_eq!(w.companies().await.len(), 1);
    // The one before is over.
    assert_eq!(w.run(job).await, Triaged::Ignored);
    w.test.cleanup().await;
}

#[tokio::test]
async fn rules_and_keywords_work_without_a_model() {
    let w = World::new().await;
    w.topics(&[("Shoes", &["boot"])]);
    let words = json!({"keywords": ["refund"]});
    w.rule("Money back", Priority::High, words).await;
    for (why, answer) in [
        ("llm request timed out", Err(ChatError::Timeout)),
        (
            "the answer was cut off",
            Ok(ChatResponse::new("a/b", Vec::new(), ChatStop::MaxTokens)),
        ),
        (
            "the model declined",
            Ok(ChatResponse::new("a/b", Vec::new(), ChatStop::Refusal)),
        ),
        (
            "the answer cannot be read",
            Ok(ChatResponse::new("a/b", Vec::new(), ChatStop::EndTurn)),
        ),
    ] {
        let job = w.writes("A refund for these boots, please");
        w.answers(answer);
        assert_eq!(w.run(job).await, Triaged::Failed, "{why}");
        let calls = at(&w.fake.calls);
        let last = calls.last().unwrap();
        assert_eq!((last.outcome, &*last.reason), (CallOutcome::Failed, why));
    }
    let read = w.reading().await;
    assert_eq!(read.priority_source, PrioritySource::Rule);
    assert_eq!(read.priority_reason.as_deref(), Some("Money back"));
    assert_eq!(read.topic_source, Some(TopicSource::Keyword));
    assert_eq!((read.read_message, read.summary), (None, None));

    // A limit is no failure: another try would not help.
    let job = w.writes("And?");
    w.answers(Err(ChatError::Refused(Refusal {
        code: "limit".to_owned(),
        message: "AI usage limit reached".to_owned(),
        meta: Value::Null,
    })));
    assert_eq!(w.run(job).await, Triaged::Rules);
    {
        let calls = at(&w.fake.calls);
        let last = calls.last().unwrap();
        assert_eq!(last.outcome, CallOutcome::Refused);
        assert_eq!(last.reason, "AI usage limit reached");
    }

    // Nobody to ask, and nobody who wants it.
    let asked = w.asked();
    *at(&w.fake.no_model) = true;
    assert_eq!(w.run(job).await, Triaged::Rules);
    *at(&w.fake.no_model) = false;
    at(&w.fake.settings).reads = false;
    assert_eq!(w.run(job).await, Triaged::Rules);
    assert_eq!(w.asked(), asked);

    // The word is gone from the conversation, and with it what the rule said.
    w.look(|view| view.messages = vec![said(true, "Thanks")]);
    assert_eq!(w.run(job).await, Triaged::Rules);
    let read = w.reading().await;
    assert_eq!(read.priority_source, PrioritySource::Auto);
    assert_eq!(at(&w.fake.priorities).last(), Some(&Priority::Normal));
    let set = at(&w.fake.priorities).len();
    w.run(job).await;
    assert_eq!(at(&w.fake.priorities).len(), set, "nothing to change");
    w.test.cleanup().await;
}

#[tokio::test]
async fn a_rule_sees_the_new_category_and_goes_before_the_score() {
    let w = World::new().await;
    let words = json!({"categories": ["Sales"]});
    let rule = w.rule("Later", Priority::Low, words).await;
    let job = w.writes("Hi");
    w.answer(full(90));
    w.run(job).await;
    assert_eq!(*at(&w.fake.priorities), [Priority::Low]);
    let reason = w.reading().await.priority_reason;
    assert_eq!(reason.as_deref(), Some("Later"));
    let mut conn = w.conn().await;
    let off = PriorityRuleDraft {
        enabled: false,
        ..rule.draft
    };
    let off = w.rules.update(&mut conn, w.scope, rule.id, off).await;
    assert!(!off.unwrap().draft.enabled);
    drop(conn);
    w.answer(full(90));
    w.run(w.writes("Hi again")).await;
    assert_eq!(at(&w.fake.priorities).last(), Some(&Priority::High));
    w.test.cleanup().await;
}

/// A process that was so slow that another one read the conversation in its place.
#[tokio::test]
async fn who_comes_too_late_changes_nothing() {
    let w = World::new().await;
    let words = json!({"keywords": ["refund"]});
    w.rule("Money back", Priority::High, words).await;
    let (begun, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *at(&w.fake.slow) = Some((Arc::clone(&begun), Arc::clone(&go)));
    let job = w.writes("Hi");
    let other = async {
        begun.notified().await;
        *at(&w.fake.slow) = None;
        let later = w.writes("A refund, please");
        // Without the lock, as after its end.
        let key = format!("triage:{}", w.subject);
        w.locks.delete(&key).await.unwrap();
        w.answer(full(50));
        assert_eq!(w.run(later).await, Triaged::Read);
        w.answer(full(10));
        go.notify_one();
        later
    };
    let (done, later) = tokio::join!(w.run(job), other);
    assert_eq!(done, Triaged::Ignored);
    assert_eq!(*at(&w.fake.priorities), [Priority::High]);
    let read = w.reading().await;
    assert_eq!(read.read_message, Some(later.message));

    // The rule matches no longer. The score that it covered counts, though the model does not answer now.
    w.look(|view| view.messages.clear());
    w.answers(Err(ChatError::Timeout));
    assert_eq!(w.run(w.writes("Well?")).await, Triaged::Failed);
    assert_eq!(at(&w.fake.priorities).last(), Some(&Priority::Normal));
    w.answer(full(90));
    let words = json!({"keywords": ["well"]});
    let rule = w.rule("Wells", Priority::Low, words).await;
    w.run(w.writes("Well?")).await;
    let mut conn = w.conn().await;
    w.rules.delete(&mut conn, w.scope, rule.id).await.unwrap();
    drop(conn);
    w.answers(Err(ChatError::Timeout));
    w.run(w.writes("Hello?")).await;
    assert_eq!(at(&w.fake.priorities).last(), Some(&Priority::High));
    w.test.cleanup().await;
}

#[tokio::test]
async fn what_is_not_read() {
    let w = World::new().await;
    let job = w.writes("Hi");
    w.look(|view| view.hold = true);
    assert_eq!(w.run(job).await, Triaged::Ignored);
    w.look(|view| view.hold = false);
    let later = w.writes("Hi again");
    assert_eq!(w.run(job).await, Triaged::Ignored);
    // Nothing in it to read.
    w.look(|view| view.messages = vec![said(true, " ")]);
    assert_eq!(w.run(later).await, Triaged::Rules);
    assert_eq!(w.asked(), 0);
    *at(&w.fake.view) = None;
    assert_eq!(w.run(later).await, Triaged::Ignored);
    w.test.cleanup().await;
}

/// People and the model at the same time: what people do stays.
#[tokio::test]
async fn what_changes_during_the_call() {
    let w = World::new().await;
    w.topics(&[("Shoes", &[]), ("Bags", &[])]);
    let (begun, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *at(&w.fake.slow) = Some((Arc::clone(&begun), Arc::clone(&go)));

    // Somebody sets the priority and the topic.
    let job = w.writes("Hi");
    w.answer(full(90));
    let change = async {
        begun.notified().await;
        let mut conn = w.conn().await;
        let (scope, subject) = (w.scope, w.subject);
        hold_priority(&mut conn, scope, subject).await.unwrap();
        set_topic(&mut conn, scope, subject, Some(" Bags "))
            .await
            .unwrap();
        drop(conn);
        // Another process has to wait, and gets the reading from the one that is under way.
        let other = w.triage.run(w.pool(), job).await;
        assert!(matches!(other, Err(TriageError::Busy)), "{other:?}");
        let other = w.triage.now(w.pool(), job);
        let end = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            go.notify_one();
        };
        let (other, ()) = tokio::join!(other, end);
        assert_eq!(other.unwrap().unwrap().read_message, Some(job.message));
    };
    let (done, ()) = tokio::join!(w.run(job), change);
    assert_eq!(done, Triaged::Read);
    let read = w.reading().await;
    assert_eq!(read.priority_source, PrioritySource::Manual);
    assert_eq!(read.topic.as_deref(), Some("Bags"));
    assert_eq!(read.topic_source, Some(TopicSource::Manual));
    assert_eq!(read.summary.as_deref(), Some("Wants boots"));
    assert!(at(&w.fake.priorities).is_empty());
    assert_eq!(w.asked(), 1);

    // The conversation is closed: the topic that the model read before does not count.
    let mut conn = w.conn().await;
    restart_topic(&mut conn, w.scope, w.subject, Utc::now())
        .await
        .unwrap();
    release_priority(&mut conn, w.scope, w.subject)
        .await
        .unwrap();
    drop(conn);
    let job = w.writes("Hi");
    w.answer(full(90));
    let change = async {
        begun.notified().await;
        let mut conn = w.conn().await;
        restart_topic(&mut conn, w.scope, w.subject, Utc::now())
            .await
            .unwrap();
        go.notify_one();
    };
    tokio::join!(w.run(job), change);
    let read = w.reading().await;
    assert_eq!((read.topic, read.topic_source), (None, None));
    assert_eq!(*at(&w.fake.priorities), [Priority::High]);

    // It is deleted: nothing is left of it.
    let job = w.writes("Hi");
    w.answer(full(90));
    let change = async {
        begun.notified().await;
        let mut conn = w.conn().await;
        let gone = forget(&mut conn, w.scope, &[w.subject]).await;
        assert_eq!(gone.unwrap(), 1);
        *at(&w.fake.view) = None;
        go.notify_one();
    };
    tokio::join!(w.run(job), change);
    let mut conn = w.conn().await;
    let left = get(&mut conn, w.scope, w.subject).await.unwrap();
    assert_eq!(left, None);
    drop(conn);
    // The company was read only when the reading counted.
    assert_eq!(w.companies().await.len(), 2);
    w.test.cleanup().await;
}

#[tokio::test]
async fn a_topic_starts_over() {
    let w = World::new().await;
    at(&w.fake.settings).reads = false;
    w.topics(&[("Shoes", &["boot"]), ("Bags", &["bag"])]);
    let at_time: DateTime<Utc> = Utc::now();
    w.run(w.writes("Boots?")).await;
    assert_eq!(w.reading().await.topic.as_deref(), Some("Shoes"));
    // The first one stays.
    w.run(w.writes("Or a bag")).await;
    assert_eq!(w.reading().await.topic.as_deref(), Some("Shoes"));
    w.look(|view| {
        for message in &mut view.messages {
            message.at = at_time;
        }
    });
    let mut conn = w.conn().await;
    restart_topic(&mut conn, w.scope, w.subject, Utc::now())
        .await
        .unwrap();
    let job = w.writes("Thanks");
    w.run(job).await;
    assert_eq!(w.reading().await.topic, None);
    w.look(|view| view.closed = true);
    w.run(w.writes("One more bag")).await;
    assert_eq!(w.reading().await.topic, None, "a closed one gets none");
    w.look(|view| view.closed = false);
    w.run(w.writes("Well?")).await;
    assert_eq!(w.reading().await.topic.as_deref(), Some("Bags"));

    // Somebody says that there is none.
    set_topic(&mut conn, w.scope, w.subject, None)
        .await
        .unwrap();
    w.run(w.writes("bag bag bag")).await;
    let read = w.reading().await;
    assert_eq!(
        (read.topic, read.topic_source),
        (None, Some(TopicSource::Manual))
    );
    let long = "x".repeat(41);
    for bad in [" ", "a\0", &long] {
        let refused = set_topic(&mut conn, w.scope, w.subject, Some(bad)).await;
        assert!(matches!(refused, Err(TriageError::InvalidField("topic"))));
    }
    drop(conn);
    w.test.cleanup().await;
}

#[tokio::test]
async fn a_field_never_costs_the_reading() {
    let w = World::new().await;
    for (note, company, stored) in [
        ("known", json!("Acme"), 0),
        ("broken", json!("Acme"), 0),
        ("new", json!(5), 0),
        ("new", json!("fails"), 0),
        ("new", json!("Acme"), 1),
    ] {
        let job = w.writes("Hi");
        w.look(|view| view.notes = vec![note.to_owned()]);
        let mut value = full(50);
        value["company"] = company;
        w.answer(value);
        assert_eq!(w.run(job).await, Triaged::Read);
        assert_eq!(w.companies().await.len(), stored, "{note}");
        let asked = w.tool().contains(&"company".to_owned());
        assert_eq!(asked, note == "new");
    }

    struct Named(&'static str);
    #[async_trait]
    impl TriageField for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        async fn schema(
            &self,
            _: &mut PgConnection,
            _: ScopeId,
            _: Uuid,
            _: &TriageView,
        ) -> Result<Option<Value>, PortError> {
            Ok(None)
        }
        fn check(&self, _: Value) -> Option<Value> {
            None
        }
        async fn store(
            &self,
            _: &mut PgConnection,
            _: FieldContext,
            _: Value,
        ) -> Result<(), PortError> {
            Ok(())
        }
    }
    for names in [&["score"][..], &["a", "a"], &[""], &["a b"]] {
        let fields = names
            .iter()
            .map(|name| Arc::new(Named(name)) as Arc<dyn TriageField>);
        let refused = w.triage.clone().fields(fields.collect()).unwrap_err();
        assert_eq!(refused.0, *names.last().unwrap());
    }
    w.test.cleanup().await;
}

#[tokio::test]
async fn a_job_waits_for_the_burst_and_for_its_turn() {
    let w = World::new().await;
    let job = w.writes("Hi");
    let mut conn = w.conn().await;
    let first = kit_jobs::enqueue(&mut *conn, Triage::job(job)).await;
    let id = first.unwrap().expect("new");
    let again = kit_jobs::enqueue(&mut *conn, Triage::job(job)).await;
    assert_eq!(again.unwrap(), None);
    w.work().await;
    assert_eq!(w.asked(), 0, "not yet");
    let due = || async {
        let sql = "UPDATE kit_jobs.jobs SET run_at = now() WHERE id = $1";
        sqlx::query(sql).bind(id).execute(w.pool()).await.unwrap();
    };
    let state = || async {
        let sql = "SELECT status, attempts - put_offs FROM kit_jobs.jobs WHERE id = $1";
        let row = sqlx::query_as::<_, (String, i32)>(sql).bind(id);
        row.fetch_one(w.pool()).await.unwrap()
    };

    // Being read by another process: it costs no attempt.
    let locks: Arc<dyn KeyValue> = w.locks.clone();
    let key = format!("triage:{}", w.subject);
    let held = locks.lock(&key, Duration::from_secs(60)).await.unwrap();
    due().await;
    w.work().await;
    assert_eq!(w.asked(), 0);
    assert_eq!(state().await.1, 0);
    held.unwrap().release().await.unwrap();

    // The model does not answer: once more, and then it is over, whatever comes.
    w.answers(Err(ChatError::Timeout));
    due().await;
    w.work().await;
    assert_eq!(state().await, ("failed".to_owned(), 1));
    w.answers(Err(ChatError::Timeout));
    due().await;
    w.work().await;
    assert_eq!(state().await, ("done".to_owned(), 2));

    // One that would fail again is not asked again.
    let job = w.writes("Hello?");
    let next = kit_jobs::enqueue(&mut *conn, Triage::job(job).delay(Duration::ZERO)).await;
    let id = next.unwrap().expect("new");
    w.answers(Err(ChatError::KeyMissing("acme".to_owned())));
    w.work().await;
    let sql = "SELECT status FROM kit_jobs.jobs WHERE id = $1";
    let status = sqlx::query_scalar::<_, String>(sql).bind(id);
    assert_eq!(status.fetch_one(w.pool()).await.unwrap(), "done");
    drop(conn);
    w.test.cleanup().await;
}

/// The model was paid for.
#[tokio::test]
async fn what_the_model_said_is_stored_again_without_asking_it() {
    let w = World::new().await;
    let job = w.writes("Hi");
    w.answer(json!({"summary": "Says hello.", "score": 9}));
    *at(&w.fake.refuses) = 1;
    assert_eq!(w.run(job).await, Triaged::Read);
    assert_eq!((w.asked(), at(&w.fake.refuses).to_owned()), (1, 0));
    assert_eq!(w.reading().await.read_message, Some(job.message));
    w.test.cleanup().await;
}

/// The hold ends while the job that found it is still running.
#[tokio::test]
async fn a_message_is_not_missed_when_its_hold_ends() {
    let w = World::new().await;
    let job = w.writes("Hi");
    w.look(|view| view.hold = true);
    let (seen, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *at(&w.fake.looks) = Some((Arc::clone(&seen), Arc::clone(&go)));
    let soon = || Triage::job(job).delay(Duration::ZERO);
    let mut conn = w.conn().await;
    kit_jobs::enqueue(&mut *conn, soon()).await.unwrap();
    w.answer(full(20));
    let end = async {
        seen.notified().await;
        w.look(|view| view.hold = false);
        *at(&w.fake.looks) = None;
        kit_jobs::enqueue(&mut *conn, soon()).await.unwrap();
        go.notify_one();
    };
    tokio::join!(w.work(), end);
    assert_eq!(w.asked(), 1);
    assert_eq!(*at(&w.fake.priorities), [Priority::Low]);
    drop(conn);
    w.test.cleanup().await;
}

#[tokio::test]
async fn rules_are_kept_in_order() {
    let w = World::new().await;
    let words = |word: &str| json!({"keywords": [word]});
    let a = w.rule("A", Priority::High, words("x")).await;
    let b = w.rule(" B ", Priority::Low, words(" x ")).await;
    assert_eq!((&*b.draft.name, &b.draft.conditions), ("B", &words("x")));
    let mut conn = w.conn().await;
    let (rules, scope) = (&w.rules, w.scope);
    let names = |all: Vec<PriorityRule>| -> Vec<_> {
        all.into_iter().map(|rule| rule.draft.name).collect()
    };
    rules
        .reorder(&mut conn, scope, &[b.id, a.id])
        .await
        .unwrap();
    let all = rules.list(&mut conn, scope).await.unwrap();
    assert_eq!(names(all), ["B", "A"]);
    for wrong in [&[a.id][..], &[a.id, a.id], &[a.id, new_id()], &[]] {
        let refused = rules.reorder(&mut conn, scope, wrong).await;
        assert!(matches!(refused, Err(TriageError::OrderMismatch)));
    }
    let long = "x".repeat(81);
    for (name, conditions, field) in [
        (" ", words("x"), "name"),
        ("a\0", words("x"), "name"),
        (&*long, words("x"), "name"),
        ("a", json!({}), "conditions"),
        ("a", json!({"keywords": []}), "conditions"),
        ("a", json!({"other": ["x"]}), "conditions"),
        ("a", words("x\0y"), "conditions"),
    ] {
        let new = draft(name, Priority::Low, conditions);
        let refused = rules.create(&mut conn, scope, new).await.unwrap_err();
        assert!(matches!(refused, TriageError::InvalidField(bad) if bad == field));
        assert_eq!(refused.code(), (422, "field_invalid"));
    }
    // Another workspace.
    let other = ScopeId::from_uuid(new_id());
    assert!(rules.list(&mut conn, other).await.unwrap().is_empty());
    let update = rules.update(&mut conn, other, a.id, a.draft.clone()).await;
    assert!(matches!(update, Err(TriageError::RuleNotFound)));
    let delete = rules.delete(&mut conn, other, a.id).await;
    assert_eq!(delete.unwrap_err().code(), (404, "priority_rule_not_found"));
    rules.delete(&mut conn, scope, a.id).await.unwrap();
    // One that was written for another schema is left out.
    let sql = r#"INSERT INTO triage.priority_rules (id, scope_id, name, priority, conditions, position)
                 SELECT gen_random_uuid(), $1, 'old', 'high', '{"other": ["x"]}', 0 - n FROM generate_series(1, $2) n"#;
    let fill = sqlx::query(sql).bind(scope.as_uuid());
    let fill = fill.bind(i32::try_from(MAX_PRIORITY_RULES).unwrap() - 1);
    fill.execute(&mut *conn).await.unwrap();
    let full = rules.create(&mut conn, scope, a.draft).await;
    assert_eq!(full.unwrap_err().code(), (409, "priority_rules_limit"));
    at(&w.fake.settings).reads = false;
    w.run(w.writes("x")).await;
    assert_eq!(*at(&w.fake.priorities), [Priority::Low]);
    drop(conn);
    w.test.cleanup().await;
}

/// A rule tells when it was added and when its content last changed.
#[tokio::test]
async fn a_rule_tells_its_times() {
    let w = World::new().await;
    let rule = w
        .rule("A", Priority::High, json!({"keywords": ["x"]}))
        .await;
    assert_eq!(rule.created_at, rule.updated_at);
    let mut conn = w.conn().await;
    let (rules, scope) = (&w.rules, w.scope);
    let added = "2026-01-02T03:04:05.678Z";
    let sql = "UPDATE triage.priority_rules SET created_at = $1::timestamptz, updated_at = $1::timestamptz";
    let back = sqlx::query(sql).bind(added);
    back.execute(&mut *conn).await.unwrap();
    rules.reorder(&mut conn, scope, &[rule.id]).await.unwrap();
    let all = rules.list(&mut conn, scope).await.unwrap();
    let told = serde_json::to_value(&all[0]).unwrap();
    assert_eq!(
        (&told["created_at"], &told["updated_at"]),
        (&json!(added), &json!(added))
    );
    let changed = rules.update(&mut conn, scope, rule.id, rule.draft).await;
    let changed = changed.unwrap();
    assert_eq!(changed.created_at, all[0].created_at);
    assert!(changed.updated_at >= rule.updated_at);
    drop(conn);
    w.test.cleanup().await;
}

#[tokio::test]
async fn readings_are_found_by_workspace() {
    let w = World::new().await;
    w.answer(full(50));
    w.run(w.writes("Hi")).await;
    let mut conn = w.conn().await;
    let other = ScopeId::from_uuid(new_id());
    let all = [w.subject, new_id()];
    let found = list(&mut conn, w.scope, &all).await.unwrap();
    assert_eq!(found, [w.reading().await]);
    assert!(list(&mut conn, other, &all).await.unwrap().is_empty());
    assert_eq!(get(&mut conn, other, w.subject).await.unwrap(), None);
    assert_eq!(forget(&mut conn, other, &all).await.unwrap(), 0);
    let many = vec![w.subject; MAX_LIST + 1];
    let refused = list(&mut conn, w.scope, &many).await;
    assert!(matches!(
        refused,
        Err(TriageError::InvalidField("subjects"))
    ));
    drop(conn);
    w.test.cleanup().await;
}
