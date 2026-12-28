//! Messages answered by a model that does as it is told, in an application that keeps what it sends in a table.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_ai_agent::{AbortSignal, AgentRun, AgentSpec, AgentTool, ToolFailure, ToolOutcome};
use kit_db::sqlx::pool::PoolConnection;
use kit_db::sqlx::{self, PgConnection, PgPool, Postgres};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_jobs::Worker;
use kit_tenant::ScopeId;
use mod_ai_reply::core::{
    ContactPolicy, Instead, Mode, PlaybookAction, ReplyPlaybook, ReplySettings, ReplyView, reason,
};
use mod_ai_reply::{
    AgentEnd, Answer, FILES_NOTE, FileSent, HANDOFF_TOOL, MAX_LIST, MIGRATIONS, News, Outcome,
    PLAYBOOK_NOTE, PLAYBOOK_TOOL, Replies, ReplyApp, ReplyError, ReplyEvent, ReplyJob, ReplyRun,
    ReplyState, ReplyTurn, Turn, account_mode, clear_draft, forget, forget_account, get, list,
    pause_until, set_account_mode, set_mode, take_draft,
};
use ports::PortError;
use ports::llm_chat::{
    CallMeta, ChatError, ChatMessage, ChatRequest, ChatResponse, ChatStop, ContentPart,
    LlmChatPort, ModelSelector, Refusal, ToolCall, ToolSpec,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// The application and the model in one.
#[derive(Default)]
struct Fake {
    view: Mutex<Option<ReplyView>>,
    settings: Mutex<ReplySettings>,
    answers: Mutex<VecDeque<Result<ChatResponse, ChatError>>>,
    requests: Mutex<Vec<ChatRequest>>,
    runs: Mutex<Vec<ReplyRun>>,
    events: Mutex<Vec<ReplyEvent>>,
    applied: Mutex<Vec<String>>,
    /// What the channel says to these keys instead of taking them.
    refuses: Mutex<Vec<(String, String)>>,
    /// Files that the channel does not take.
    not_taken: Mutex<Vec<Uuid>>,
    with_files: Mutex<bool>,
    no_turn: Mutex<bool>,
    /// The most that may be done with what the model wrote. `None`: all.
    most: Mutex<Option<Mode>>,
    /// How often the log cannot be written.
    log_fails: Mutex<usize>,
    log_is_full: Mutex<bool>,
    /// A call has begun, and may end.
    slow: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

fn at<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap()
}

#[async_trait]
impl ReplyApp for Fake {
    type Context = String;

    async fn settings(&self, _: &mut PgConnection, _: ScopeId) -> Result<ReplySettings, PortError> {
        Ok(at(&self.settings).clone())
    }

    async fn view(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        _: &ReplySettings,
    ) -> Result<Option<ReplyView>, PortError> {
        let lock = sqlx::query("SELECT 1 FROM public.threads WHERE id = $1 FOR UPDATE");
        lock.bind(job.subject).execute(conn).await?;
        Ok(at(&self.view).clone())
    }

    async fn has_applied(
        &self,
        _: &mut PgConnection,
        _: ReplyJob,
        playbook: &str,
        since: DateTime<Utc>,
    ) -> Result<bool, PortError> {
        assert!(since < Utc::now() - Duration::from_hours(11));
        Ok(at(&self.applied).iter().any(|name| name == playbook))
    }

    async fn turn(&self, job: ReplyJob, _: &ReplyView) -> Result<ReplyTurn<String>, PortError> {
        if *at(&self.no_turn) {
            return Err(PortError("no model is chosen".to_owned()));
        }
        let spec = |text: &str| {
            let model = ModelSelector {
                route: "acme/large".to_owned(),
                fallbacks: vec!["acme/small".to_owned()],
            };
            let meta = CallMeta::of(job.scope, "reply");
            AgentSpec::new(model, meta, vec![ChatMessage::user(text)], 1_000)
        };
        let mut turn = ReplyTurn::new(spec("hello"), "Anna".to_owned());
        if *at(&self.with_files) {
            turn.without_files = Some(spec("hello, without files"));
        }
        turn.passed_over = vec![("Night".to_owned(), "gone".to_owned())];
        turn.context_ids = vec![job.subject];
        Ok(turn)
    }

    fn answer(&self, context: &String, run: &AgentRun) -> Answer {
        assert_eq!(context, "Anna");
        let most = at(&self.most).unwrap_or(Mode::Auto);
        Answer {
            text: run.text.clone(),
            most,
        }
    }

    async fn send_text(
        &self,
        conn: &mut PgConnection,
        _: ReplyJob,
        key: &str,
        text: &str,
    ) -> Result<(), PortError> {
        let insert = sqlx::query("INSERT INTO public.sent VALUES ($1, $2) ON CONFLICT DO NOTHING");
        insert.bind(key).bind(text).execute(conn).await?;
        let refuses = at(&self.refuses);
        let refused = refuses.iter().find(|(start, _)| key.starts_with(start));
        refused.map_or(Ok(()), |(_, why)| Err(PortError(why.clone())))
    }

    async fn send_file(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        key: &str,
        file: Uuid,
    ) -> Result<FileSent, PortError> {
        if at(&self.not_taken).contains(&file) {
            return Ok(FileSent::NotTaken("list.pdf".to_owned()));
        }
        self.send_text(conn, job, key, &file.to_string()).await?;
        Ok(FileSent::Yes)
    }

    async fn record(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        run: &ReplyRun,
    ) -> Result<(), PortError> {
        if *at(&self.log_is_full) {
            return Err(PortError("the log is full".to_owned()));
        }
        {
            let mut fails = at(&self.log_fails);
            if *fails > 0 {
                *fails -= 1;
                return Err(PortError("the log is away".to_owned()));
            }
        }
        at(&self.runs).push(run.clone());
        Ok(())
    }

    async fn told(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        event: &ReplyEvent,
    ) -> Result<(), PortError> {
        at(&self.events).push(event.clone());
        Ok(())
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

/// A tool of the application.
struct Note;

#[async_trait]
impl AgentTool<Turn<String>> for Note {
    fn name(&self) -> &'static str {
        "note"
    }

    fn spec(&self, _: &Turn<String>) -> Option<ToolSpec> {
        Some(ToolSpec::new(
            "note",
            "Notes it.",
            json!({"type": "object"}),
        ))
    }

    async fn call(
        &self,
        turn: &Turn<String>,
        call: &ToolCall,
        _: &AbortSignal,
    ) -> Result<ToolOutcome, ToolFailure> {
        let message = format!("Noted for {}", turn.context);
        Ok(ToolOutcome::action(call, true, message))
    }
}

struct World {
    test: TestDb,
    fake: Arc<Fake>,
    replies: Replies<Fake>,
    job: ReplyJob,
    account: Uuid,
}

impl World {
    /// A customer has written, and the model answers by itself.
    async fn new() -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        let pool = test.db().pool();
        kit_jobs::migrate(pool).await.unwrap();
        for sql in [
            "CREATE TABLE public.threads (id uuid)",
            "CREATE TABLE public.sent (key text PRIMARY KEY, body text)",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
        let job = ReplyJob {
            scope: ScopeId::from_uuid(new_id()),
            subject: new_id(),
            message: new_id(),
        };
        let thread = sqlx::query("INSERT INTO public.threads VALUES ($1)");
        thread.bind(job.subject).execute(pool).await.unwrap();
        let account = new_id();
        let fake = Arc::new(Fake::default());
        let mut view = ReplyView::open(job.message, account, "Hello, how much is it?");
        view.contact = Some(new_id());
        view.contact_label = Some("Anna".to_owned());
        *at(&fake.view) = Some(view);
        {
            let mut settings = at(&fake.settings);
            settings.enabled = true;
            settings.max_auto_replies = 10;
            settings.handoff_message = "Somebody will answer.".to_owned();
        }
        let llm: Arc<dyn LlmChatPort> = fake.clone();
        let replies = Replies::new(Arc::clone(&fake), llm, vec![Arc::new(Note)]).unwrap();
        let world = Self {
            test,
            fake,
            replies,
            job,
            account,
        };
        world.mode(Mode::Auto).await;
        world
    }

    fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    async fn conn(&self) -> PoolConnection<Postgres> {
        self.pool().acquire().await.unwrap()
    }

    async fn mode(&self, mode: Mode) {
        let mut conn = self.conn().await;
        let set = set_account_mode(&mut conn, self.job.scope, self.account, mode);
        set.await.unwrap();
    }

    fn look(&self, change: impl FnOnce(&mut ReplyView)) {
        change(at(&self.fake.view).as_mut().unwrap());
    }

    fn playbook(&self, action: PlaybookAction, text: &str, keywords: &[&str]) {
        let mut playbook = ReplyPlaybook::new("Prices", "Somebody asks for prices", action);
        playbook.text = text.to_owned();
        playbook.keywords = keywords.iter().map(|word| (*word).to_owned()).collect();
        at(&self.fake.settings).playbooks.push(playbook);
    }

    /// What the model writes.
    fn writes(&self, text: &str) {
        self.ends(text, ChatStop::EndTurn);
    }

    fn ends(&self, text: &str, stop: ChatStop) {
        let parts = vec![ContentPart::Text(text.to_owned())];
        self.answers(Ok(ChatResponse::new("acme/large", parts, stop)));
    }

    /// The model calls a tool.
    fn calls(&self, text: &str, calls: &[(&str, Value)]) {
        let calls = calls.iter().enumerate().map(|(i, (name, input))| {
            ContentPart::ToolCall(ToolCall {
                id: format!("call-{i}"),
                name: (*name).to_owned(),
                input: input.clone(),
            })
        });
        let parts = [ContentPart::Text(text.to_owned())];
        let parts = parts.into_iter().chain(calls).collect();
        let answer = ChatResponse::new("acme/large", parts, ChatStop::ToolUse);
        self.answers(Ok(answer));
    }

    fn answers(&self, answer: Result<ChatResponse, ChatError>) {
        at(&self.fake.answers).push_back(answer);
    }

    async fn run(&self) -> Outcome {
        self.replies.run(self.pool(), self.job).await.unwrap()
    }

    async fn sent(&self) -> Vec<(String, String)> {
        let sql = "SELECT replace(key, $1, '…'), body FROM public.sent ORDER BY key";
        let sent = sqlx::query_as(sql).bind(self.job.message.to_string());
        sent.fetch_all(self.pool()).await.unwrap()
    }

    async fn state(&self) -> ReplyState {
        let mut conn = self.conn().await;
        get(&mut conn, self.job.scope, self.job.subject)
            .await
            .unwrap()
    }

    /// The only run so far: what came of it and why.
    fn logged(&self) -> (Outcome, Option<String>) {
        let runs = at(&self.fake.runs);
        assert_eq!(runs.len(), 1, "{runs:?}");
        (runs[0].outcome, runs[0].reason.clone())
    }

    fn notes(&self) -> Vec<(String, bool, String)> {
        let runs = at(&self.fake.runs);
        let notes = runs.last().unwrap().notes.iter();
        notes
            .map(|note| (note.tool.clone(), note.ok, note.message.clone()))
            .collect()
    }

    fn told(&self) -> Vec<&'static str> {
        at(&self.fake.events).iter().map(ReplyEvent::name).collect()
    }

    fn asked(&self) -> usize {
        at(&self.fake.requests).len()
    }

    /// Runs the reply, and changes something while the model is writing.
    async fn meanwhile(&self, change: impl AsyncFnOnce()) -> Outcome {
        let (begun, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *at(&self.fake.slow) = Some((Arc::clone(&begun), Arc::clone(&go)));
        let both = async {
            begun.notified().await;
            change().await;
            go.notify_one();
        };
        let (outcome, ()) = tokio::join!(self.run(), both);
        outcome
    }
}

fn pair(key: &str, body: &str) -> (String, String) {
    (key.to_owned(), body.to_owned())
}

fn why(reason: &str) -> Option<String> {
    Some(reason.to_owned())
}

#[tokio::test]
async fn a_message_is_answered_once() {
    let world = World::new().await;
    world.writes(" Ten\0 euros. ");
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(world.sent().await, [pair("ai-…", "Ten euros.")]);
    assert_eq!(world.logged(), (Outcome::Replied, None));
    assert_eq!(world.told(), [""; 0]);
    {
        let runs = at(&world.fake.runs);
        let run = &runs[0];
        assert_eq!(run.model.as_deref(), Some("acme/large"));
        assert_eq!(run.fallbacks, ["acme/small"]);
        assert_eq!(run.contact_label.as_deref(), Some("Anna"));
        assert_eq!(run.passed_over.len(), 1);
        assert_eq!(run.context_ids, [world.job.subject]);
        assert!(matches!(run.agent, Some(AgentEnd::Answered(_))));
        assert!(!format!("{run:?}").contains("Anna"));
    }
    assert_eq!(world.run().await, Outcome::Ignored);
    assert_eq!(world.asked(), 1);
    assert_eq!(at(&world.fake.runs).len(), 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_draft_never_goes_out_by_itself() {
    let world = World::new().await;
    world.mode(Mode::Suggest).await;
    world.writes("Ten euros.");
    assert_eq!(world.run().await, Outcome::Suggested);
    let state = world.state().await;
    assert_eq!(state.draft.as_deref(), Some("Ten euros."));
    assert_eq!(state.answered, Some(world.job.message));
    assert!(!format!("{state:?}").contains("Ten"));
    let news = at(&world.fake.events)[0].clone();
    assert!(!format!("{news:?}").contains("Ten"));
    let text = "Ten euros.".to_owned();
    let files = Vec::new();
    assert!(news.news == News::Suggested { text, files });
    assert_eq!(world.sent().await, []);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_application_can_keep_an_answer_for_a_person() {
    let world = World::new().await;
    *at(&world.fake.most) = Some(Mode::Suggest);
    world.writes("Ten euros.");
    assert_eq!(world.run().await, Outcome::Suggested);
    assert_eq!(world.sent().await, []);
    world.test.cleanup().await;

    // The same with a playbook that the model chose.
    let world = World::new().await;
    *at(&world.fake.most) = Some(Mode::Suggest);
    world.playbook(PlaybookAction::Send(vec![new_id()]), "Ten euros.", &[]);
    world.calls("", &[(PLAYBOOK_TOOL, json!({"name": "Prices"}))]);
    assert_eq!(world.run().await, Outcome::Suggested);
    assert_eq!(world.sent().await, []);
    world.test.cleanup().await;

    let world = World::new().await;
    *at(&world.fake.most) = Some(Mode::Off);
    world.writes("Ten euros.");
    assert_eq!(world.run().await, Outcome::Skipped);
    assert_eq!(world.logged(), (Outcome::Skipped, why(reason::MODE_OFF)));
    let state = world.state().await;
    assert_eq!((state.draft, state.answered), (None, None));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_conversation_has_a_mode_of_its_own() {
    let world = World::new().await;
    let ReplyJob { scope, subject, .. } = world.job;
    let mut conn = world.conn().await;
    set_mode(&mut conn, scope, subject, Some(Mode::Off))
        .await
        .unwrap();
    assert_eq!(world.run().await, Outcome::Skipped);
    assert_eq!(world.logged(), (Outcome::Skipped, why(reason::MODE_OFF)));
    // A skip is no answer: once it is on again, the same message can have one.
    set_mode(&mut conn, scope, subject, None).await.unwrap();
    let later = Utc::now() + Duration::from_mins(5);
    let pause = pause_until(&mut conn, scope, subject, Some(later));
    pause.await.unwrap();
    assert_eq!(world.run().await, Outcome::Skipped);
    let reason = at(&world.fake.runs)[1].reason.clone();
    assert_eq!(reason, why(reason::TAKEN_OVER));
    let pause = pause_until(&mut conn, scope, subject, Some(Utc::now()));
    pause.await.unwrap();
    world.writes("Ten euros.");
    assert_eq!(world.run().await, Outcome::Replied);
    // Nobody has chosen anything for another account.
    world.look(|view| {
        view.account = new_id();
        view.latest = Some(world.job.message);
    });
    let other = ReplyJob {
        subject: new_id(),
        ..world.job
    };
    let outcome = world.replies.run(world.pool(), other).await.unwrap();
    assert_eq!(outcome, Outcome::Skipped);
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_keyword_hands_over_without_a_model() {
    let world = World::new().await;
    at(&world.fake.settings).handoff_keywords = vec!["how much".to_owned()];
    assert_eq!(world.run().await, Outcome::HandedOff);
    let reason = why("keyword: how much");
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    let told = [pair("handoff-…", "Somebody will answer.")];
    assert_eq!(world.sent().await, told);
    assert_eq!(world.told(), ["ai_reply.handed_off"]);
    let state = world.state().await;
    assert_eq!(state.mode, Some(Mode::Off));
    assert_eq!(state.answered, Some(world.job.message));
    assert_eq!(world.asked(), 0);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_team_hears_of_it_though_the_customer_cannot_be_told() {
    let world = World::new().await;
    at(&world.fake.settings).handoff_keywords = vec!["how much".to_owned()];
    let refused = ("handoff-".to_owned(), "the channel is down".to_owned());
    at(&world.fake.refuses).push(refused);
    assert_eq!(world.run().await, Outcome::HandedOff);
    // What the application wrote before it failed is undone.
    assert_eq!(world.sent().await, []);
    assert_eq!(world.told(), ["ai_reply.handed_off"]);
    assert_eq!(world.state().await.mode, Some(Mode::Off));
    world.test.cleanup().await;
}

#[tokio::test]
async fn customers_of_the_team_are_told_now_and_then() {
    for (policy, mode, lately, outcome, sent) in [
        (ContactPolicy::Hold, Mode::Auto, false, Outcome::Replied, 1),
        (ContactPolicy::Hold, Mode::Auto, true, Outcome::HandedOff, 0),
        (
            ContactPolicy::Hold,
            Mode::Suggest,
            false,
            Outcome::HandedOff,
            0,
        ),
        (ContactPolicy::Off, Mode::Auto, false, Outcome::HandedOff, 0),
    ] {
        let world = World::new().await;
        world.mode(mode).await;
        world.look(|view| {
            view.policy = policy;
            view.held_lately = lately;
        });
        assert_eq!(world.run().await, outcome);
        assert_eq!(world.sent().await.len(), sent);
        assert_eq!(world.told(), ["ai_reply.handed_off"]);
        // The mode stays.
        assert_eq!(world.state().await.mode, None);
        world.test.cleanup().await;
    }
}

#[tokio::test]
async fn past_the_budget_the_team_answers() {
    let world = World::new().await;
    world.look(|view| view.budget_reached = true);
    assert_eq!(world.run().await, Outcome::HandedOff);
    let reason = why("Daily AI budget reached");
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    let key = format!("handoff-budget-{}", Utc::now().format("%Y-%m-%d"));
    assert_eq!(world.sent().await, [pair(&key, "Somebody will answer.")]);
    assert_eq!(world.told(), ["ai_reply.handed_off", "ai_reply.failed"]);
    assert_eq!(world.state().await.mode, None);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_limit_of_the_workspace_is_no_mistake_of_the_model() {
    let world = World::new().await;
    world.answers(Err(ChatError::Refused(Refusal {
        code: "ai_limit_reached".to_owned(),
        message: "AI usage limit reached".to_owned(),
        meta: Value::Null,
    })));
    assert_eq!(world.run().await, Outcome::HandedOff);
    let reason = why("AI usage limit reached");
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    assert_eq!(world.asked(), 1);
    let sent = world.sent().await;
    assert!(sent[0].0.starts_with("handoff-limit-2"));
    assert_eq!(world.told(), ["ai_reply.handed_off", "ai_reply.failed"]);
    assert_eq!(world.state().await.mode, None);
    world.test.cleanup().await;

    // What it says is cut to what the log takes.
    let world = World::new().await;
    world.answers(Err(ChatError::Refused(Refusal {
        code: "ai_limit_reached".to_owned(),
        message: format!("\0{}", "x".repeat(1_000)),
        meta: Value::Null,
    })));
    assert_eq!(world.run().await, Outcome::HandedOff);
    let reason = why(&"x".repeat(300));
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_turn_in_a_log_does_not_say_what_was_written() {
    let world = World::new().await;
    *at(&world.fake.with_files) = true;
    let view = at(&world.fake.view).clone().unwrap();
    let turn = world.fake.turn(world.job, &view).await.unwrap();
    let shown = format!("{turn:?}");
    assert!(shown.contains("acme/large"), "{shown}");
    for secret in ["hello", "Anna", "Night"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_application_answers_in_the_place_of_the_model() {
    let world = World::new().await;
    world.look(|view| {
        view.instead = Some(Instead::Answer {
            text: "Please write.".to_owned(),
            reason: "voice".to_owned(),
        });
    });
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(world.sent().await, [pair("ai-…", "Please write.")]);
    assert_eq!(world.logged(), (Outcome::Replied, why("voice")));
    world.test.cleanup().await;

    let world = World::new().await;
    world.look(|view| view.instead = Some(Instead::Team("voice".to_owned())));
    assert_eq!(world.run().await, Outcome::HandedOff);
    assert_eq!(world.sent().await, []);
    assert_eq!(world.state().await.mode, None);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_playbook_sends_its_text_and_files() {
    let world = World::new().await;
    let files = [new_id(), new_id(), new_id()];
    world.playbook(
        PlaybookAction::Send(files.to_vec()),
        "Here you are.",
        &["how much"],
    );
    at(&world.fake.not_taken).push(files[1]);
    assert_eq!(world.run().await, Outcome::Replied);
    let sent = [
        pair("ai-…", "Here you are."),
        pair("ai-…-file-0", &files[0].to_string()),
        pair("ai-…-file-2", &files[2].to_string()),
    ];
    assert_eq!(world.sent().await, sent);
    let message = "Sent 2 file(s) and the text; this channel cannot take: list.pdf";
    // It was applied, so its keyword does not send the rest again.
    let note = (PLAYBOOK_NOTE.to_owned(), true, message.to_owned());
    assert_eq!(world.notes(), [note]);
    assert_eq!(world.told(), ["ai_reply.failed"]);
    assert_eq!(world.asked(), 0);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_playbook_that_was_applied_lately_is_left_to_the_model() {
    let world = World::new().await;
    let action = PlaybookAction::Send(vec![new_id()]);
    world.playbook(action, "", &["how much"]);
    at(&world.fake.applied).push("Prices".to_owned());
    world.writes("As I said.");
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(world.sent().await, [pair("ai-…", "As I said.")]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn nothing_that_can_be_sent_is_a_failure() {
    let world = World::new().await;
    let file = new_id();
    world.playbook(PlaybookAction::Send(vec![file]), "", &["how much"]);
    at(&world.fake.not_taken).push(file);
    assert_eq!(world.run().await, Outcome::Failed);
    let reason = why(r#"Playbook "Prices": this channel cannot take list.pdf"#);
    assert_eq!(world.logged(), (Outcome::Failed, reason));
    assert_eq!(world.told(), ["ai_reply.failed"]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn half_an_answer_does_not_go_out() {
    let world = World::new().await;
    let action = PlaybookAction::Send(vec![new_id(), new_id()]);
    world.playbook(action, "Here you are.", &["how much"]);
    let key = format!("ai-{}-file-1", world.job.message);
    let refused = (key, "the channel is down".to_owned());
    at(&world.fake.refuses).push(refused);
    assert_eq!(world.run().await, Outcome::Failed);
    assert_eq!(world.sent().await, []);
    let reason = why("the channel is down");
    assert_eq!(world.logged(), (Outcome::Failed, reason));
    assert_eq!(world.told(), ["ai_reply.failed"]);
    assert_eq!(world.state().await.answered, None);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_model_chooses_a_playbook() {
    let world = World::new().await;
    world.playbook(PlaybookAction::Send(vec![new_id()]), "", &[]);
    world.calls("Our prices:", &[(PLAYBOOK_TOOL, json!({"name": "Prices"}))]);
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(world.asked(), 1);
    let sent = world.sent().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], pair("ai-…", "Our prices:"));
    let requests = at(&world.fake.requests)[0].tools.clone();
    let offered = requests.iter().find(|tool| tool.name == PLAYBOOK_TOOL);
    let offered = offered.unwrap();
    assert!(
        offered
            .description
            .contains("Prices: Somebody asks for prices")
    );
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_model_can_correct_the_name_of_a_playbook() {
    let world = World::new().await;
    world.playbook(PlaybookAction::Send(Vec::new()), "Ten euros.", &[]);
    world.calls("", &[(PLAYBOOK_TOOL, json!({"name": "Price"}))]);
    world.calls("", &[(PLAYBOOK_TOOL, json!({"name": "Prices"}))]);
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(world.sent().await, [pair("ai-…", "Ten euros.")]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_playbook_is_applied_as_it_is_now() {
    for (text, outcome, sent) in [
        ("Our prices:", Outcome::Replied, "Our prices:"),
        ("", Outcome::Failed, ""),
    ] {
        let world = World::new().await;
        world.playbook(PlaybookAction::Send(Vec::new()), "Ten euros.", &[]);
        world.calls(text, &[(PLAYBOOK_TOOL, json!({"name": "Prices"}))]);
        let gone = world.meanwhile(async || at(&world.fake.settings).playbooks.clear());
        assert_eq!(gone.await, outcome);
        let bodies: Vec<_> = world
            .sent()
            .await
            .into_iter()
            .map(|(_, body)| body)
            .collect();
        assert_eq!(bodies.concat(), sent);
        world.test.cleanup().await;
    }

    let world = World::new().await;
    world.playbook(PlaybookAction::Send(Vec::new()), "Ten euros.", &[]);
    world.calls("", &[(PLAYBOOK_TOOL, json!({"name": "Prices"}))]);
    let changed = world.meanwhile(async || {
        at(&world.fake.settings).playbooks[0].text = "Nine euros.".to_owned();
    });
    assert_eq!(changed.await, Outcome::Replied);
    assert_eq!(world.sent().await, [pair("ai-…", "Nine euros.")]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_draft_of_a_playbook_leaves_the_files_to_a_person() {
    let world = World::new().await;
    world.mode(Mode::Suggest).await;
    let files = vec![new_id()];
    let action = PlaybookAction::Send(files.clone());
    world.playbook(action, "Here you are.", &["how much"]);
    assert_eq!(world.run().await, Outcome::Suggested);
    assert_eq!(world.sent().await, []);
    let state = world.state().await;
    assert_eq!(state.draft.as_deref(), Some("Here you are."));
    let text = "Here you are.".to_owned();
    assert!(at(&world.fake.events)[0].news == News::Suggested { text, files });
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_playbook_holds_the_customer_for_a_person() {
    let world = World::new().await;
    world.playbook(PlaybookAction::Hold, "", &["how much"]);
    assert_eq!(world.run().await, Outcome::HandedOff);
    // With the text of a hand-over, for it has none.
    assert_eq!(world.sent().await, [pair("ai-…", "Somebody will answer.")]);
    let reason = why("playbook: Prices");
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    assert_eq!(world.state().await.mode, Some(Mode::Off));
    world.test.cleanup().await;

    let world = World::new().await;
    world.mode(Mode::Suggest).await;
    world.playbook(PlaybookAction::Hold, "One moment.", &["how much"]);
    assert_eq!(world.run().await, Outcome::HandedOff);
    assert_eq!(world.sent().await, []);
    let state = world.state().await;
    assert_eq!(state.draft.as_deref(), Some("One moment."));
    assert_eq!(state.mode, Some(Mode::Off));
    world.test.cleanup().await;

    // The team takes over though the channel takes no text.
    let world = World::new().await;
    world.playbook(PlaybookAction::Hold, "One moment.", &["how much"]);
    let refused = ("ai-".to_owned(), "the channel is down".to_owned());
    at(&world.fake.refuses).push(refused);
    assert_eq!(world.run().await, Outcome::HandedOff);
    assert_eq!(world.sent().await, []);
    assert_eq!(world.told(), ["ai_reply.handed_off"]);
    assert_eq!(world.state().await.mode, Some(Mode::Off));
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_model_hands_over() {
    let world = World::new().await;
    world.playbook(PlaybookAction::Send(Vec::new()), "Ten euros.", &[]);
    // It wins over all else that the model does.
    world.calls(
        "One moment.",
        &[
            ("note", json!({})),
            (PLAYBOOK_TOOL, json!({"name": "Prices"})),
            (HANDOFF_TOOL, json!({"reason": "wants\na [discount]"})),
        ],
    );
    assert_eq!(world.run().await, Outcome::HandedOff);
    let reason = why("wants a discount");
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    let told = [pair("handoff-…", "Somebody will answer.")];
    assert_eq!(world.sent().await, told);
    let runs = at(&world.fake.runs).clone();
    let Some(AgentEnd::Answered(run)) = &runs[0].agent else {
        panic!("the model has answered");
    };
    assert_eq!(run.actions[0].message, "Noted for Anna");
    assert_eq!(run.actions.len(), 2);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_hand_over_counts_though_a_person_was_faster() {
    let world = World::new().await;
    world.calls("", &[(HANDOFF_TOOL, json!({}))]);
    let outcome = world
        .meanwhile(async || world.look(|view| view.person_replied = true))
        .await;
    assert_eq!(outcome, Outcome::HandedOff);
    assert_eq!(world.sent().await, []);
    assert_eq!(world.told(), ["ai_reply.handed_off"]);
    let reason = why("the model asked for a person");
    assert_eq!(world.logged(), (Outcome::HandedOff, reason));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_customer_who_wrote_again_is_told_of_the_hand_over() {
    let world = World::new().await;
    world.calls("", &[(HANDOFF_TOOL, json!({"reason": "a discount"}))]);
    let next = new_id();
    let outcome = world.meanwhile(async || world.look(|view| view.latest = Some(next)));
    assert_eq!(outcome.await, Outcome::HandedOff);
    let told = [pair("handoff-…", "Somebody will answer.")];
    assert_eq!(world.sent().await, told);
    let state = world.state().await;
    assert_eq!((state.mode, state.answered), (Some(Mode::Off), None));
    // The later message is one for the team.
    let later = ReplyJob {
        message: next,
        ..world.job
    };
    let outcome = world.replies.run(world.pool(), later).await.unwrap();
    assert_eq!(outcome, Outcome::Skipped);
    assert_eq!(world.told(), ["ai_reply.handed_off"]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_team_hears_once_of_a_hand_over() {
    let world = World::new().await;
    world.calls("", &[(HANDOFF_TOOL, json!({}))]);
    world.calls("", &[(HANDOFF_TOOL, json!({}))]);
    let (one, two) = tokio::join!(world.run(), world.run());
    let handed = [one, two]
        .iter()
        .filter(|o| **o == Outcome::HandedOff)
        .count();
    assert_eq!(handed, 1, "{one:?} {two:?}");
    assert_eq!(world.told(), ["ai_reply.handed_off"]);
    assert_eq!(world.sent().await.len(), 1);
    world.test.cleanup().await;
}

/// The model was paid for, and a hand-over must not be lost.
#[tokio::test]
async fn what_the_model_decided_is_stored_again_without_asking_it() {
    let world = World::new().await;
    world.calls("", &[(HANDOFF_TOOL, json!({"reason": "a discount"}))]);
    *at(&world.fake.log_fails) = 2;
    assert_eq!(world.run().await, Outcome::HandedOff);
    assert_eq!(world.logged(), (Outcome::HandedOff, why("a discount")));
    assert_eq!((world.asked(), world.sent().await.len()), (1, 1));
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_answer_that_comes_too_late_stays() {
    let world = World::new().await;
    world.writes("Ten euros.");
    let outcome = world
        .meanwhile(async || world.look(|view| view.person_replied = true))
        .await;
    assert_eq!(outcome, Outcome::Skipped);
    let reason = why(reason::PERSON_REPLIED);
    assert_eq!(world.logged(), (Outcome::Skipped, reason));
    assert_eq!(world.sent().await, []);
    world.test.cleanup().await;

    // The customer wrote again: that message has its own answer, and this one was paid for.
    let world = World::new().await;
    world.writes("Ten euros.");
    let outcome = world
        .meanwhile(async || world.look(|view| view.latest = Some(new_id())))
        .await;
    assert_eq!(outcome, Outcome::Ignored);
    assert_eq!(world.logged(), (Outcome::Skipped, why(reason::SUPERSEDED)));
    assert!(at(&world.fake.runs)[0].agent.is_some());
    world.test.cleanup().await;

    let world = World::new().await;
    world.writes("Ten euros.");
    let outcome = world.meanwhile(async || *at(&world.fake.view) = None).await;
    assert_eq!(outcome, Outcome::Ignored);
    assert_eq!(at(&world.fake.runs).len(), 0);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_mode_counts_when_the_answer_is_ready() {
    let world = World::new().await;
    world.writes("Ten euros.");
    let outcome = world.meanwhile(async || world.mode(Mode::Suggest).await);
    assert_eq!(outcome.await, Outcome::Suggested);
    assert_eq!(world.sent().await, []);
    world.test.cleanup().await;
}

#[tokio::test]
async fn two_runs_of_a_message_send_one_answer() {
    let world = World::new().await;
    world.writes("Ten euros.");
    world.writes("Eleven euros.");
    let (one, two) = tokio::join!(world.run(), world.run());
    let mut outcomes = [one, two];
    outcomes.sort_by_key(|outcome| *outcome == Outcome::Ignored);
    assert_eq!(outcomes, [Outcome::Replied, Outcome::Ignored]);
    assert_eq!(world.sent().await.len(), 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn what_is_no_answer_is_not_sent() {
    for (stop, text, outcome, reason) in [
        (
            ChatStop::MaxTokens,
            "Ten eu",
            Outcome::Failed,
            "the answer was cut off",
        ),
        (
            ChatStop::Refusal,
            "I cannot",
            Outcome::Failed,
            "the model declined",
        ),
        (
            ChatStop::EndTurn,
            " \0 ",
            Outcome::Failed,
            "the model wrote nothing",
        ),
    ] {
        let world = World::new().await;
        world.ends(text, stop);
        assert_eq!(world.run().await, outcome);
        assert_eq!(world.logged(), (outcome, why(reason)));
        assert_eq!(world.sent().await, []);
        assert_eq!(world.state().await.answered, None);
        world.test.cleanup().await;
    }
}

#[tokio::test]
async fn a_model_that_takes_no_files_is_asked_without_them() {
    let world = World::new().await;
    *at(&world.fake.with_files) = true;
    world.answers(Err(ChatError::Provider(413)));
    world.writes("Ten euros.");
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(world.asked(), 2);
    let messages = at(&world.fake.requests)[1].messages.clone();
    assert_eq!(messages, [ChatMessage::user("hello, without files")]);
    let notes = world.notes();
    assert_eq!((notes[0].0.as_str(), notes[0].1), (FILES_NOTE, false));
    world.test.cleanup().await;

    // One that calls a tool that is not there is asked again too, and then the one after it.
    let world = World::new().await;
    *at(&world.fake.with_files) = true;
    for _ in 0..2 {
        world.calls("", &[("nothing", json!({}))]);
    }
    world.writes("Ten euros.");
    assert_eq!(world.run().await, Outcome::Replied);
    assert_eq!(at(&world.fake.requests)[2].model.route, "acme/small");
    assert!(
        world.notes()[0]
            .2
            .starts_with("The model gave no answer to use")
    );
    world.test.cleanup().await;

    // Another failure is not about the files.
    let world = World::new().await;
    *at(&world.fake.with_files) = true;
    world.answers(Err(ChatError::NotConfigured));
    assert_eq!(world.run().await, Outcome::Failed);
    assert_eq!(world.asked(), 1);
    assert_eq!(world.told(), ["ai_reply.failed"]);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_failure_is_written_down() {
    let world = World::new().await;
    *at(&world.fake.no_turn) = true;
    assert_eq!(world.run().await, Outcome::Failed);
    let reason = why("no model is chosen");
    assert_eq!(world.logged(), (Outcome::Failed, reason));
    world.test.cleanup().await;

    let world = World::new().await;
    world.writes("Ten euros.");
    let refused = ("ai-".to_owned(), "x".repeat(1_000));
    at(&world.fake.refuses).push(refused);
    assert_eq!(world.run().await, Outcome::Failed);
    assert_eq!(world.logged().1.unwrap().len(), 300);
    assert_eq!(world.sent().await, []);
    // The model was paid for all the same.
    assert!(at(&world.fake.runs)[0].agent.is_some());
    world.test.cleanup().await;
}

#[tokio::test]
async fn nothing_goes_out_that_no_log_knows_of() {
    let world = World::new().await;
    world.writes("Ten euros.");
    *at(&world.fake.log_is_full) = true;
    let error = world.replies.run(world.pool(), world.job).await;
    let error = error.unwrap_err();
    assert_eq!(error.code(), (500, "internal"));
    assert_eq!(world.sent().await, []);
    assert_eq!(world.state().await.answered, None);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_message_has_one_job() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    for _ in 0..2 {
        let scheduled = world.replies.schedule(&mut conn, world.job).await;
        assert!(scheduled.unwrap());
    }
    let jobs = "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'ai_reply.run'";
    let jobs: i64 = sqlx::query_scalar(jobs)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(jobs, 1);

    world.writes("Ten euros.");
    let worker = Worker::new(world.pool().clone()).poll_interval(Duration::from_millis(5));
    let stop = CancellationToken::new();
    let running = tokio::spawn(world.replies.register(worker).run(stop.clone()));
    let answered = async {
        while world.sent().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let answered = tokio::time::timeout(Duration::from_secs(30), answered);
    answered.await.unwrap();
    stop.cancel();
    running.await.unwrap();

    // It is answered by now.
    let again = world.replies.schedule(&mut conn, world.job).await;
    assert!(!again.unwrap());
    *at(&world.fake.view) = None;
    let gone = world.replies.schedule(&mut conn, world.job).await;
    assert!(!gone.unwrap());
    drop(conn);
    world.test.cleanup().await;
}

/// The database fails each time before anything is decided.
#[tokio::test]
async fn the_team_hears_when_nothing_worked() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    assert!(world.replies.schedule(&mut conn, world.job).await.unwrap());
    let run = async |sql: &'static str| {
        sqlx::query(sql).execute(world.pool()).await.unwrap();
    };
    run("UPDATE kit_jobs.jobs SET max_attempts = 1").await;
    at(&world.fake.settings).handoff_keywords = vec!["how much".to_owned()];
    // The state can be locked and not changed.
    run("CREATE FUNCTION public.fails() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE 'away'; END $$").await;
    run("CREATE TRIGGER fails BEFORE UPDATE ON ai_reply.conversations FOR EACH ROW EXECUTE FUNCTION public.fails()").await;
    let error = world.replies.run(world.pool(), world.job).await;
    assert!(matches!(error, Err(ReplyError::Db(_))));
    assert_eq!(world.told(), [""; 0]);

    let worker = Worker::new(world.pool().clone()).poll_interval(Duration::from_millis(5));
    let stop = CancellationToken::new();
    let running = tokio::spawn(world.replies.register(worker).run(stop.clone()));
    let told = async {
        while world.told().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let told = tokio::time::timeout(Duration::from_secs(30), told);
    told.await.unwrap();
    stop.cancel();
    running.await.unwrap();
    assert_eq!(world.told(), ["ai_reply.failed"]);
    assert_eq!(world.logged().0, Outcome::Failed);
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_account_is_not_switched_off_under_an_answer() {
    let world = World::new().await;
    let mut tx = world.pool().begin().await.unwrap();
    // An answer that is being stored has read the mode.
    let held = world.replies.schedule(&mut tx, world.job).await;
    assert!(held.unwrap());
    let off = tokio::spawn({
        let (pool, job, account) = (world.pool().clone(), world.job, world.account);
        async move {
            let mut conn = pool.acquire().await.unwrap();
            let off = set_account_mode(&mut conn, job.scope, account, Mode::Off).await;
            off.unwrap();
        }
    });
    world.test.wait_for_locks(1).await;
    assert!(!off.is_finished());
    tx.commit().await.unwrap();
    off.await.unwrap();
    assert_eq!(world.run().await, Outcome::Skipped);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_draft_is_sent_by_one_person() {
    let world = World::new().await;
    world.mode(Mode::Suggest).await;
    world.writes("Ten euros.");
    world.run().await;
    let ReplyJob { scope, subject, .. } = world.job;
    let mut conn = world.conn().await;
    let edited = take_draft(&mut conn, scope, subject, "Ten euros.", "Nine euros.").await;
    assert!(matches!(edited, Err(ReplyError::DraftChanged)));
    let elsewhere = ScopeId::from_uuid(new_id());
    let foreign = take_draft(&mut conn, elsewhere, subject, "Ten euros.", "Ten euros.").await;
    assert_eq!(foreign.unwrap_err().code(), (409, "draft_changed"));
    let text = "Ten euros.";
    let sent = take_draft(&mut conn, scope, subject, text, " Ten euros. ").await;
    sent.unwrap();
    assert_eq!(world.state().await.draft, None);
    let twice = take_draft(&mut conn, scope, subject, text, text).await;
    assert!(matches!(twice, Err(ReplyError::DraftChanged)));
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn states_are_read_and_forgotten() {
    let world = World::new().await;
    world.mode(Mode::Suggest).await;
    world.writes("Ten euros.");
    world.run().await;
    let ReplyJob { scope, subject, .. } = world.job;
    let elsewhere = ScopeId::from_uuid(new_id());
    let mut conn = world.conn().await;
    let found = list(&mut conn, scope, &[subject, new_id()]).await.unwrap();
    assert_eq!(found, [world.state().await]);
    let foreign = list(&mut conn, elsewhere, &[subject]).await.unwrap();
    assert_eq!(foreign, []);
    let many = vec![subject; MAX_LIST + 1];
    let many = list(&mut conn, scope, &many).await;
    assert!(matches!(many, Err(ReplyError::InvalidField("subjects"))));

    // What another workspace chooses for the same id is about something of its own.
    let set = set_mode(&mut conn, elsewhere, subject, Some(Mode::Off)).await;
    set.unwrap();
    let pause = pause_until(&mut conn, elsewhere, subject, Some(Utc::now())).await;
    pause.unwrap();
    let state = world.state().await;
    assert_eq!((state.mode, state.paused_until), (None, None));
    forget(&mut conn, elsewhere, &[subject]).await.unwrap();

    clear_draft(&mut conn, elsewhere, subject).await.unwrap();
    assert!(world.state().await.draft.is_some());
    clear_draft(&mut conn, scope, subject).await.unwrap();
    assert_eq!(world.state().await.draft, None);

    let foreign = forget(&mut conn, elsewhere, &[subject]).await;
    assert_eq!(foreign.unwrap(), 0);
    assert_eq!(forget(&mut conn, scope, &[subject]).await.unwrap(), 1);
    assert_eq!(world.state().await.answered, None);
    let account = world.account;
    let mode = account_mode(&mut conn, scope, account).await.unwrap();
    assert_eq!(mode, Some(Mode::Suggest));
    forget_account(&mut conn, scope, account).await.unwrap();
    let mode = account_mode(&mut conn, scope, account).await.unwrap();
    assert_eq!(mode, None);
    drop(conn);
    world.test.cleanup().await;
}
