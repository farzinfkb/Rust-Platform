//! From a message that came in to the answer: a look, the model, and another look before anything goes out.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use kit_ai_agent::{
    ActionRecord, AgentError, AgentRun, AgentSpec, AgentTool, Cause, RegistryError, ToolRegistry,
    run, run_on,
};
use kit_jobs::{Job, JobCtx, JobError, Worker};
use ports::PortError;
use ports::llm_chat::{ChatError, ChatStop, LlmChatPort};
use serde_json::json;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::act::{Act, Done, today};
use crate::core::{
    Mode, PLAYBOOK_REPEAT, ReplyPlaybook, ReplySettings, ReplyView, Situation, Verdict, decide,
    is_worth_a_job, keys, playbook_for, reason, stale,
};
use crate::state::{self, ReplyState};
use crate::tools::{ApplyPlaybook, Choice, HandOff, Turn};
use crate::{
    AgentEnd, Answer, Outcome, ReplyApp, ReplyError, ReplyEvent, ReplyJob, ReplyRun, ReplyTurn,
};

/// The kind of the job that answers a message.
pub const REPLY_JOB: &str = "ai_reply.run";
/// The tool in the [note](ReplyRun::notes) of a model that did not take the files.
pub const FILES_NOTE: &str = "files";

/// For a database or an application that fails before there is a [turn](ReplyApp::turn), and for a process that dies. They
/// end after about a minute with the backoff of `kit-jobs`, and a database that restarts is back by then.
const ATTEMPTS: i32 = 5;
/// Waits before the answer of a model is tried to be stored again. It was paid for, so it is not asked for again. Those
/// after the first [`STORE_SOON`] are for a database that restarts.
const STORE_AGAIN: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(40),
];
/// How many of them are for a failure of the application, too.
const STORE_SOON: usize = 2;
/// The longest reason of a failure, in characters.
const MAX_REASON: usize = 300;

/// Answers the customers of all workspaces. Cheap to clone.
pub struct Replies<A: ReplyApp> {
    app: Arc<A>,
    llm: Arc<dyn LlmChatPort>,
    tools: Arc<ToolRegistry<Turn<A::Context>>>,
}

impl<A: ReplyApp> Clone for Replies<A> {
    fn clone(&self) -> Self {
        Self {
            app: Arc::clone(&self.app),
            llm: Arc::clone(&self.llm),
            tools: Arc::clone(&self.tools),
        }
    }
}

impl<A: ReplyApp> fmt::Debug for Replies<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replies").finish_non_exhaustive()
    }
}

/// A conversation at one moment. The application holds its lock for as long as the transaction lasts.
struct Now {
    settings: ReplySettings,
    view: ReplyView,
    state: ReplyState,
    mode: Mode,
}

impl Now {
    fn situation<'a>(
        &'a self,
        job: ReplyJob,
        playbook: Option<&'a ReplyPlaybook>,
    ) -> Situation<'a> {
        let paused = self.state.paused_until;
        Situation {
            message: job.message,
            view: &self.view,
            settings: &self.settings,
            mode: self.mode,
            paused: paused.is_some_and(|until| until > Utc::now()),
            answered: self.state.answered == Some(job.message),
            playbook,
        }
    }
}

/// What the log says about the model.
#[derive(Default)]
struct Asked {
    model: Option<String>,
    fallbacks: Vec<String>,
    rule: Option<kit_db::Uuid>,
    passed_over: Vec<(String, String)>,
    agent: Option<AgentEnd>,
    notes: Vec<ActionRecord>,
    context_ids: Vec<kit_db::Uuid>,
}

/// What a first look comes to.
enum First {
    Over(Outcome),
    Ask(Box<Now>),
}

impl<A: ReplyApp> Replies<A> {
    /// `tools` are those of the application. Two more are always there: [`HANDOFF_TOOL`](crate::HANDOFF_TOOL) and
    /// [`PLAYBOOK_TOOL`](crate::PLAYBOOK_TOOL).
    ///
    /// A process that dies while a model writes has the message answered from the start, so a tool can be called again for
    /// the same message. One that changes something has to know by [`ReplyJob::message`] that it did so before.
    ///
    /// # Errors
    ///
    /// When two tools have the same name, or one a name that no model takes.
    pub fn new(
        app: Arc<A>,
        llm: Arc<dyn LlmChatPort>,
        mut tools: Vec<Arc<dyn AgentTool<Turn<A::Context>>>>,
    ) -> Result<Self, RegistryError> {
        tools.push(Arc::new(HandOff));
        tools.push(Arc::new(ApplyPlaybook));
        let tools = Arc::new(ToolRegistry::new(tools)?);
        Ok(Self { app, llm, tools })
    }

    /// Has a message answered that has just come in, in the transaction that stores it. Returns whether there will be a look
    /// at it: not for an old message, a colleague, or where the model takes no part. Safe to repeat.
    ///
    /// Call [`clear_draft`](crate::clear_draft) in the same transaction: the draft answered the message before.
    ///
    /// # Errors
    ///
    /// When the application or the database fails. The customer would get no answer, so store the message again.
    pub async fn schedule(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
    ) -> Result<bool, ReplyError> {
        let Some(now) = self.look(&mut *conn, job).await? else {
            return Ok(false);
        };
        if !is_worth_a_job(&now.situation(job, None)) {
            return Ok(false);
        }
        let payload = serde_json::to_value(job).map_err(|e| sqlx::Error::Encode(e.into()))?;
        let work = Job::new(REPLY_JOB, payload)
            .delay(now.settings.debounce)
            .max_attempts(ATTEMPTS)
            .dedupe_while_active(keys::answer(job.message));
        kit_jobs::enqueue(conn, work).await?;
        Ok(true)
    }

    /// Handles [`REPLY_JOB`].
    #[must_use]
    pub fn register(&self, worker: Worker) -> Worker {
        let this = self.clone();
        worker.register(REPLY_JOB, move |ctx: JobCtx, payload| {
            let this = this.clone();
            async move {
                let job = serde_json::from_value(payload)
                    .map_err(|_| JobError::fatal("the payload names no message"))?;
                let Err(error) = this.run(&ctx.pool, job).await else {
                    return Ok(());
                };
                if ctx.attempt < ctx.max_attempts {
                    return Err(error.into());
                }
                tracing::error!(message = %job.message, %error, "a message got no answer");
                Ok(this.give_up(&ctx.pool, job, error).await?)
            }
        })
    }

    /// Answers a message, or says in the log why not. The same message is never answered twice.
    ///
    /// # Errors
    ///
    /// When the application or the database fails before anything was decided, or when not even the failure could be written
    /// down for about a minute. Nothing was done then, so it can be tried again, and the model is then asked again.
    pub async fn run(&self, pool: &PgPool, job: ReplyJob) -> Result<Outcome, ReplyError> {
        match self.first(pool, job).await? {
            First::Over(outcome) => Ok(outcome),
            First::Ask(now) => self.ask(pool, job, *now).await,
        }
    }

    /// Reads the conversation and locks it.
    async fn look(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
    ) -> Result<Option<Now>, ReplyError> {
        let settings = self.app.settings(conn, job.scope).await;
        let settings = settings.map_err(ReplyError::App)?;
        let view = self.app.view(conn, job, &settings).await;
        let Some(view) = view.map_err(ReplyError::App)? else {
            return Ok(None);
        };
        let state = state::lock(conn, job.scope, job.subject).await?;
        let mode = match state.mode {
            Some(mode) => mode,
            None => state::held_account_mode(conn, job.scope, view.account)
                .await?
                .unwrap_or_default(),
        };
        Ok(Some(Now {
            settings,
            view,
            state,
            mode,
        }))
    }

    /// What needs no model is done at once.
    async fn first(&self, pool: &PgPool, job: ReplyJob) -> Result<First, ReplyError> {
        let mut tx = pool.begin().await?;
        let Some(mut now) = self.look(&mut tx, job).await? else {
            return Ok(First::Over(Outcome::Ignored));
        };
        let playbook = self.playbook_by_word(&mut tx, job, &now).await?;
        let situation = now.situation(job, playbook);
        let (verdict, allowed) = (decide(&situation), situation.allowed());
        if verdict == Verdict::Ignore {
            return Ok(First::Over(Outcome::Ignored));
        }
        let mut state = now.state.clone();
        let mut act = Act {
            app: &*self.app,
            conn: &mut tx,
            job,
            view: &now.view,
            settings: &now.settings,
            allowed,
            state: &mut state,
        };
        let acted = act.on(verdict).await;
        let ended = match acted {
            Ok(None) => {
                tx.rollback().await?;
                return Ok(First::Ask(Box::new(now)));
            }
            Ok(Some(done)) => {
                now.state = state;
                self.finish(tx, job, now.state, &now.view, done, &Asked::default())
                    .await
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        };
        let outcome = match ended {
            Ok(outcome) => outcome,
            // Nothing was done or paid for, and it may work a little later.
            Err(error @ ReplyError::Db(_)) => return Err(error),
            Err(error) => {
                let asked = Asked::default();
                self.failed(pool, job, &now.view, &asked, error).await?
            }
        };
        Ok(First::Over(outcome))
    }

    async fn playbook_by_word<'n>(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        now: &'n Now,
    ) -> Result<Option<&'n ReplyPlaybook>, ReplyError> {
        let Some(found) = playbook_for(&now.settings.playbooks, &now.view.words) else {
            return Ok(None);
        };
        // One that the customer got lately is left to the model, which sees it in the conversation.
        let since = Utc::now() - PLAYBOOK_REPEAT;
        let applied = self.app.has_applied(conn, job, &found.name, since).await;
        Ok((!applied.map_err(ReplyError::App)?).then_some(found))
    }

    /// Asks the model. No connection is held meanwhile.
    async fn ask(&self, pool: &PgPool, job: ReplyJob, now: Now) -> Result<Outcome, ReplyError> {
        let turn = match self.app.turn(job, &now.view).await {
            Ok(turn) => turn,
            Err(error) => {
                let (asked, error) = (Asked::default(), ReplyError::App(error));
                return self.failed(pool, job, &now.view, &asked, error).await;
            }
        };
        let ReplyTurn {
            spec,
            without_files,
            context,
            rule,
            passed_over,
            notes,
            context_ids,
        } = turn;
        let mut asked = Asked {
            model: Some(spec.model.route.clone()),
            fallbacks: spec.model.fallbacks.clone(),
            rule,
            passed_over,
            agent: None,
            notes,
            context_ids,
        };
        let turn = Turn::new(job, now.settings.playbooks, context);
        let ended = self.call(&turn, spec, without_files, &mut asked).await;
        asked.agent = Some(match ended {
            Ok(run) => AgentEnd::Answered(run),
            Err(error) => AgentEnd::Failed(error),
        });
        let mut stored = self.second(pool, job, &turn, &asked).await;
        for (tries, wait) in STORE_AGAIN.into_iter().enumerate() {
            match &stored {
                Ok(_) => break,
                Err(ReplyError::Db(_)) => {}
                Err(_) if tries < STORE_SOON => {}
                Err(_) => break,
            }
            tokio::time::sleep(wait).await;
            stored = self.second(pool, job, &turn, &asked).await;
        }
        match stored {
            Ok(outcome) => Ok(outcome),
            Err(error) => self.failed(pool, job, &now.view, &asked, error).await,
        }
    }

    async fn call(
        &self,
        turn: &Turn<A::Context>,
        spec: AgentSpec,
        without_files: Option<AgentSpec>,
        asked: &mut Asked,
    ) -> Result<AgentRun, Box<AgentError>> {
        let llm = &*self.llm;
        let Some(plain) = without_files else {
            return run_on(llm, &self.tools, turn, spec).await;
        };
        let first = match run(llm, &self.tools, turn, spec).await {
            Err(error) if may_be_the_files(&error) => error,
            ended => return ended,
        };
        let why = if is_about_the_input(&first) {
            "The model did not take the files and was asked without them"
        } else {
            "The model gave no answer to use and was asked again, without the files"
        };
        let note = ActionRecord::new(FILES_NOTE, json!({}), false, why);
        asked.notes.push(note);
        first.then(run_on(llm, &self.tools, turn, plain).await)
    }

    /// Looks again, for a model takes its time, and acts.
    async fn second(
        &self,
        pool: &PgPool,
        job: ReplyJob,
        turn: &Turn<A::Context>,
        asked: &Asked,
    ) -> Result<Outcome, ReplyError> {
        let mut tx = pool.begin().await?;
        let Some(now) = self.look(&mut tx, job).await? else {
            return Ok(Outcome::Ignored);
        };
        let situation = now.situation(job, None);
        let late = stale(&situation);
        let mut state = now.state.clone();
        let mut act = Act {
            app: &*self.app,
            conn: &mut tx,
            job,
            view: &now.view,
            settings: &now.settings,
            allowed: situation.allowed(),
            state: &mut state,
        };
        let Choice { handoff, playbook } = turn.choice().clone();
        let done = match (handoff, late, &asked.agent) {
            // The team has it by now: from another run, or because somebody took it.
            (Some(_), late, _) if now.state.mode == Some(Mode::Off) => {
                Done::skipped(late.unwrap_or(reason::MODE_OFF))
            }
            // The model said so before anything else went wrong, and the team has to know in any case. A customer who only
            // wrote again still waits, and the later message gets no answer of the model any more.
            (Some(why), late, _) => {
                let waits = late.is_none() || wrote_again(&situation, late);
                act.hand_off(&why, waits).await?
            }
            // What went wrong is of no matter then, and the log has it with the model.
            (None, Some(why), _) => Done::skipped(why),
            (None, None, Some(AgentEnd::Answered(run))) => match run.stop {
                ChatStop::Refusal => Done::failed("the model declined"),
                ChatStop::MaxTokens => Done::failed("the answer was cut off"),
                _ => {
                    let answer = self.app.answer(&turn.context, run);
                    act.allowed = act.allowed.min(answer.most);
                    answered(&mut act, playbook, &answer).await?
                }
            },
            (None, None, Some(AgentEnd::Failed(error))) => match error.refused() {
                Some(refusal) => {
                    let key = keys::limit(today());
                    act.over(&cut(&refusal.message), &key).await?
                }
                None => Done::failed(&cut(&error.to_string())),
            },
            (None, None, None) => Done::failed("the model was not asked"),
        };
        self.finish(tx, job, state, &now.view, done, asked).await
    }

    /// Stores, writes down and tells what was done.
    async fn finish(
        &self,
        mut tx: Transaction<'_, Postgres>,
        job: ReplyJob,
        mut state: ReplyState,
        view: &ReplyView,
        done: Done,
        asked: &Asked,
    ) -> Result<Outcome, ReplyError> {
        let superseded = done.reason.as_deref() == Some(reason::SUPERSEDED);
        let outcome = done.outcome;
        if matches!(
            outcome,
            Outcome::Replied | Outcome::Suggested | Outcome::HandedOff
        ) {
            // A later message may have its answer by now, and must not get another one.
            if view.latest == Some(job.message) {
                state.answered = Some(job.message);
            }
            state::store(&mut tx, job.scope, &state).await?;
        }
        self.write_down(&mut tx, job, view, done, asked).await?;
        tx.commit().await?;
        // The later message has a job of its own.
        Ok(if superseded {
            Outcome::Ignored
        } else {
            outcome
        })
    }

    /// Nothing worked, and it is not tried again. The customer still waits, so the team has to know.
    async fn give_up(
        &self,
        pool: &PgPool,
        job: ReplyJob,
        error: ReplyError,
    ) -> Result<(), ReplyError> {
        let mut tx = pool.begin().await?;
        let now = self.look(&mut tx, job).await?;
        tx.rollback().await?;
        if let Some(now) = now.filter(|now| decide(&now.situation(job, None)) != Verdict::Ignore) {
            self.failed(pool, job, &now.view, &Asked::default(), error)
                .await?;
        }
        Ok(())
    }

    /// Says that it went wrong. What was done is undone by now.
    async fn failed(
        &self,
        pool: &PgPool,
        job: ReplyJob,
        view: &ReplyView,
        asked: &Asked,
        error: ReplyError,
    ) -> Result<Outcome, ReplyError> {
        let why = match error {
            ReplyError::App(PortError(why)) => why,
            other => other.to_string(),
        };
        let mut tx = pool.begin().await?;
        let done = Done::failed(&cut(&why));
        self.write_down(&mut tx, job, view, done, asked).await?;
        tx.commit().await?;
        Ok(Outcome::Failed)
    }

    async fn write_down(
        &self,
        conn: &mut PgConnection,
        job: ReplyJob,
        view: &ReplyView,
        done: Done,
        asked: &Asked,
    ) -> Result<(), ReplyError> {
        let mut notes = asked.notes.clone();
        notes.extend(done.note);
        let run = ReplyRun {
            subject: job.subject,
            message: job.message,
            contact_label: view.contact_label.clone(),
            outcome: done.outcome,
            reason: done.reason,
            model: asked.model.clone(),
            fallbacks: asked.fallbacks.clone(),
            rule: asked.rule,
            passed_over: asked.passed_over.clone(),
            agent: asked.agent.clone(),
            notes,
            context_ids: asked.context_ids.clone(),
        };
        let recorded = self.app.record(conn, job.scope, &run).await;
        recorded.map_err(ReplyError::App)?;
        for news in done.news {
            let event = ReplyEvent {
                subject: job.subject,
                message: job.message,
                contact: view.contact,
                news,
            };
            let told = self.app.told(conn, job.scope, &event).await;
            told.map_err(ReplyError::App)?;
        }
        Ok(())
    }
}

/// What the model wrote, or the playbook with this name that it chose.
async fn answered<A: ReplyApp>(
    act: &mut Act<'_, A>,
    playbook: Option<String>,
    answer: &Answer,
) -> Result<Done, ReplyError> {
    if act.allowed == Mode::Off {
        return Ok(Done::skipped(reason::MODE_OFF));
    }
    let text = answer.text.replace('\0', "");
    let text = text.trim();
    if let Some(name) = playbook {
        // As it is now, for the team may have changed it while the model wrote.
        let settings = act.settings;
        if let Some(playbook) = settings.playbooks.iter().find(|one| one.name == name) {
            return act.playbook(playbook, text).await;
        }
        if text.is_empty() {
            let why = format!("Playbook \"{name}\" is gone");
            return Ok(Done::failed(&cut(&why)));
        }
    }
    if text.is_empty() {
        return Ok(Done::failed("the model wrote nothing"));
    }
    act.answer(text).await
}

/// Whether a later message is all that makes an answer late.
fn wrote_again(now: &Situation<'_>, late: Option<&str>) -> bool {
    late == Some(reason::SUPERSEDED) && !now.view.colleague && !now.answered
}

/// Whether the same call can work without files: the model did not take it, and nothing was changed.
fn may_be_the_files(error: &AgentError) -> bool {
    error.may_try_another() || (is_about_the_input(error) && error.changed_nothing())
}

fn is_about_the_input(error: &AgentError) -> bool {
    matches!(error.status(), Some(400 | 404 | 413 | 415 | 422))
        || matches!(error.cause, Cause::Chat(ChatError::Unsupported(_)))
}

fn cut(text: &str) -> String {
    text.chars()
        .filter(|c| *c != '\0')
        .take(MAX_REASON)
        .collect()
}
