//! What is done about a message once it is decided, in one transaction.

use std::fmt::Display;

use kit_ai_agent::ActionRecord;
use serde_json::json;
use sqlx::{Connection as _, PgConnection};

use crate::core::{ContactPolicy, Instead, Mode, PlaybookAction, ReplyPlaybook, ReplySettings};
use crate::core::{ReplyView, Verdict, keys, reason};
use crate::state::ReplyState;
use crate::{FileSent, News, Outcome, ReplyApp, ReplyError, ReplyJob};

/// The tool in the [note](crate::ReplyRun::notes) of a playbook that was applied. Its input is `{"name": …}`.
pub const PLAYBOOK_NOTE: &str = "playbook";

/// What came of it, for the log and for those who want to know.
pub(crate) struct Done {
    pub(crate) outcome: Outcome,
    pub(crate) reason: Option<String>,
    pub(crate) note: Option<ActionRecord>,
    pub(crate) news: Vec<News>,
}

impl Done {
    fn new(outcome: Outcome) -> Self {
        Self {
            outcome,
            reason: None,
            note: None,
            news: Vec::new(),
        }
    }

    pub(crate) fn skipped(reason: &str) -> Self {
        Self::new(Outcome::Skipped).because(reason)
    }

    pub(crate) fn failed(reason: &str) -> Self {
        let mut done = Self::new(Outcome::Failed).because(reason);
        done.tell_of_failure(reason);
        done
    }

    fn handed_off(reason: &str) -> Self {
        let mut done = Self::new(Outcome::HandedOff).because(reason);
        let reason = reason.to_owned();
        done.news.push(News::HandedOff { reason });
        done
    }

    fn because(mut self, reason: &str) -> Self {
        self.reason = Some(reason.to_owned());
        self
    }

    fn tell_of_failure(&mut self, reason: &str) {
        let reason = reason.to_owned();
        self.news.push(News::Failed { reason });
    }
}

/// One transaction that acts.
pub(crate) struct Act<'a, A> {
    pub(crate) app: &'a A,
    pub(crate) conn: &'a mut PgConnection,
    pub(crate) job: ReplyJob,
    pub(crate) view: &'a ReplyView,
    pub(crate) settings: &'a ReplySettings,
    /// What the model may do.
    pub(crate) allowed: Mode,
    /// Changed here, stored by the caller.
    pub(crate) state: &'a mut ReplyState,
}

impl<A: ReplyApp> Act<'_, A> {
    /// `None`: the model is to be asked, or nothing is to be done.
    pub(crate) async fn on(&mut self, verdict: Verdict<'_>) -> Result<Option<Done>, ReplyError> {
        Ok(Some(match verdict {
            Verdict::Ignore | Verdict::Model => return Ok(None),
            Verdict::Skip(reason) => Done::skipped(reason),
            Verdict::Team(policy) => self.team(policy).await?,
            Verdict::HandOff(word) => self.hand_off(&format!("keyword: {word}"), true).await?,
            Verdict::Instead(Instead::Team(reason)) => Done::handed_off(reason),
            Verdict::Instead(Instead::Answer { text, reason }) => {
                self.answer(text).await?.because(reason)
            }
            Verdict::Playbook(playbook) => self.playbook(playbook, "").await?,
            Verdict::Budget => {
                let key = keys::budget(today());
                self.over(reason::BUDGET_REACHED, &key).await?
            }
        }))
    }

    /// The text of the model or the application: sent, or as a draft.
    pub(crate) async fn answer(&mut self, text: &str) -> Result<Done, ReplyError> {
        if self.allowed == Mode::Auto {
            self.send(text).await?;
            self.state.draft = None;
            return Ok(Done::new(Outcome::Replied));
        }
        self.state.draft = Some(text.to_owned());
        let mut done = Done::new(Outcome::Suggested);
        done.news.push(News::Suggested {
            text: text.to_owned(),
            files: Vec::new(),
        });
        Ok(done)
    }

    /// A person takes over. The model is off from now on.
    ///
    /// `timely`: the customer still waits for an answer to this message, so they are told.
    pub(crate) async fn hand_off(
        &mut self,
        reason: &str,
        timely: bool,
    ) -> Result<Done, ReplyError> {
        self.state.mode = Some(Mode::Off);
        if timely {
            self.say_who_answers(&keys::handoff(self.job.message))
                .await?;
        }
        Ok(Done::handed_off(reason))
    }

    /// No model may be asked: the team hears of it, and the customer once a day. The mode stays, for it is over tomorrow
    /// or when somebody raises a limit.
    pub(crate) async fn over(&mut self, reason: &str, key: &str) -> Result<Done, ReplyError> {
        self.say_who_answers(key).await?;
        let mut done = Done::handed_off(reason);
        done.tell_of_failure(reason);
        Ok(done)
    }

    /// The customer is one of the team. The mode stays.
    async fn team(&mut self, policy: ContactPolicy) -> Result<Done, ReplyError> {
        let told = policy == ContactPolicy::Hold
            && !self.view.held_lately
            && self.say_who_answers(&keys::hold(self.job.message)).await?;
        let mut done = Done::handed_off(match policy {
            ContactPolicy::Hold => reason::CONTACT_HOLD,
            ContactPolicy::Default | ContactPolicy::Off => reason::CONTACT_OFF,
        });
        if told {
            done.outcome = Outcome::Replied;
        }
        Ok(done)
    }

    /// Applies a playbook. `written` is what the model wrote, for one without a text.
    pub(crate) async fn playbook(
        &mut self,
        playbook: &ReplyPlaybook,
        written: &str,
    ) -> Result<Done, ReplyError> {
        let own = playbook.text.trim();
        match &playbook.action {
            PlaybookAction::Hold => {
                let text = if own.is_empty() {
                    self.settings.handoff_message.trim()
                } else {
                    own
                };
                self.hold(playbook, text).await
            }
            PlaybookAction::Send(files) => {
                let text = if own.is_empty() { written } else { own };
                self.send_all(playbook, text, files).await
            }
        }
    }

    async fn hold(&mut self, playbook: &ReplyPlaybook, text: &str) -> Result<Done, ReplyError> {
        let mut message = "Handed to the team";
        if !text.is_empty() {
            if self.allowed == Mode::Auto {
                // The team takes over all the same when the channel does not take it.
                message = if self.tell(&keys::answer(self.job.message), text).await? {
                    "Holding reply sent, handed to the team"
                } else {
                    "Handed to the team; the holding reply could not be sent"
                };
            } else {
                self.state.draft = Some(text.to_owned());
            }
        }
        self.state.mode = Some(Mode::Off);
        let mut done = Done::handed_off(&format!("playbook: {}", playbook.name));
        done.note = Some(note(playbook, message));
        Ok(done)
    }

    async fn send_all(
        &mut self,
        playbook: &ReplyPlaybook,
        text: &str,
        files: &[kit_db::Uuid],
    ) -> Result<Done, ReplyError> {
        if text.is_empty() && files.is_empty() {
            let why = format!("Playbook \"{}\" has nothing to send", playbook.name);
            return Ok(Done::failed(&why));
        }
        if self.allowed != Mode::Auto {
            self.state.draft = (!text.is_empty()).then(|| text.to_owned());
            let mut done = Done::new(Outcome::Suggested);
            let message = format!("{} file(s) for a person to send", files.len());
            done.note = Some(note(playbook, message));
            done.news.push(News::Suggested {
                text: text.to_owned(),
                files: files.to_vec(),
            });
            return Ok(done);
        }
        if !text.is_empty() {
            self.send(text).await?;
        }
        let mut refused = Vec::new();
        for (number, file) in files.iter().enumerate() {
            let key = keys::file(self.job.message, number);
            let sent = self.app.send_file(self.conn, self.job, &key, *file).await;
            if let FileSent::NotTaken(name) = sent.map_err(ReplyError::App)? {
                refused.push(name);
            }
        }
        let sent = files.len() - refused.len();
        let refused = refused.join(", ");
        let why = format!(
            "Playbook \"{}\": this channel cannot take {refused}",
            playbook.name
        );
        if text.is_empty() && sent == 0 {
            return Ok(Done::failed(&why));
        }
        self.state.draft = None;
        let mut done = Done::new(Outcome::Replied);
        let and_text = if text.is_empty() { "" } else { " and the text" };
        let mut message = format!("Sent {sent} file(s){and_text}");
        if !refused.is_empty() {
            message.push_str("; this channel cannot take: ");
            message.push_str(&refused);
            done.tell_of_failure(&why);
        }
        done.note = Some(note(playbook, message));
        Ok(done)
    }

    async fn send(&mut self, text: &str) -> Result<(), ReplyError> {
        let key = keys::answer(self.job.message);
        let sent = self.app.send_text(self.conn, self.job, &key, text).await;
        sent.map_err(ReplyError::App)
    }

    /// Tells the customer that a person will answer, if the workspace has such a message and it can go out by itself. When
    /// it cannot be sent, the team is told all the same.
    async fn say_who_answers(&mut self, key: &str) -> Result<bool, ReplyError> {
        let text = self.settings.handoff_message.trim();
        if text.is_empty() || !self.view.window_open || self.allowed != Mode::Auto {
            return Ok(false);
        }
        self.tell(key, text).await
    }

    /// Sends it if the channel takes it.
    async fn tell(&mut self, key: &str, text: &str) -> Result<bool, ReplyError> {
        let mut part = self.conn.begin().await?;
        match self.app.send_text(&mut part, self.job, key, text).await {
            Ok(()) => {
                part.commit().await?;
                Ok(true)
            }
            Err(error) => {
                part.rollback().await?;
                tracing::warn!(subject = %self.job.subject, %error, "a customer was not told that a person will answer");
                Ok(false)
            }
        }
    }
}

/// That it was applied. A playbook counts as applied when anything of it went out.
fn note(playbook: &ReplyPlaybook, message: impl Into<String>) -> ActionRecord {
    ActionRecord::new(PLAYBOOK_NOTE, json!({"name": playbook.name}), true, message)
}

/// The day of the budgets, which is that of UTC.
pub(crate) fn today() -> impl Display {
    chrono::Utc::now().date_naive()
}
