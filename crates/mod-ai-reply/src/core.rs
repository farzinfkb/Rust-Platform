//! Whether a message gets an answer, and from whom. No database.

use std::fmt::{self, Display};
use std::time::Duration;

use kit_rules::contains_key;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A message that is older when it comes in is a late copy, not a customer who waits.
pub const MAX_AGE: Duration = Duration::from_mins(15);
/// How many answers and drafts a conversation gets in an hour.
pub const ANSWERS_PER_HOUR: u32 = 20;
/// How long after a message of [`ContactPolicy::Hold`] or of a hand-over the next one is due.
pub const HOLD_REPEAT: Duration = Duration::from_hours(12);
/// How long a keyword does not apply the same playbook again in a conversation.
pub const PLAYBOOK_REPEAT: Duration = Duration::from_hours(12);

/// Why a message got no answer of the model, as it is written down. Reports count these texts.
pub mod reason {
    /// The workspace does not use it, or has no key for a model.
    pub const DISABLED: &str = "disabled";
    /// It is off in this conversation.
    pub const MODE_OFF: &str = "mode_off";
    /// The account that the message came to is not connected.
    pub const DISCONNECTED: &str = "account_disconnected";
    /// The conversation is closed.
    pub const CLOSED: &str = "closed";
    /// A person answered first.
    pub const PERSON_REPLIED: &str = "operator_replied";
    /// A person has the conversation for now.
    pub const TAKEN_OVER: &str = "human_takeover";
    /// The team answers this customer itself.
    pub const CONTACT_OFF: &str = "contact_off";
    /// The team answers this customer itself, and the customer is told so.
    pub const CONTACT_HOLD: &str = "contact_hold";
    /// The channel takes no free text any more.
    pub const WINDOW_CLOSED: &str = "window_closed";
    /// It is outside the hours in which the model answers.
    pub const OUTSIDE_HOURS: &str = "outside_hours";
    /// The model has answered in this conversation as often as it may.
    pub const LIMIT_REACHED: &str = "limit_reached";
    /// It has done so within an hour.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// There was nothing to answer, or no answer.
    pub const EMPTY: &str = "empty_reply";
    /// The customer wrote again before the answer was ready. That message has its own.
    pub const SUPERSEDED: &str = "superseded";
    /// The budget of the day is used up.
    pub const BUDGET_REACHED: &str = "Daily AI budget reached";
}

/// The keys of what is sent: the same message never goes out twice.
pub mod keys {
    use super::{Display, Uuid};

    /// The answer to a message.
    #[must_use]
    pub fn answer(message: Uuid) -> String {
        format!("ai-{message}")
    }

    /// The file with this number that goes with the answer.
    #[must_use]
    pub fn file(message: Uuid, number: usize) -> String {
        format!("ai-{message}-file-{number}")
    }

    /// The message that a person will answer, after a hand-over.
    #[must_use]
    pub fn handoff(message: Uuid) -> String {
        format!("handoff-{message}")
    }

    /// The same for a customer of [`ContactPolicy::Hold`](super::ContactPolicy::Hold).
    #[must_use]
    pub fn hold(message: Uuid) -> String {
        format!("hold-{message}")
    }

    /// The same when the budget is used up: once a day.
    #[must_use]
    pub fn budget(day: impl Display) -> String {
        format!("handoff-budget-{day}")
    }

    /// The same when a limit is: once a day.
    #[must_use]
    pub fn limit(day: impl Display) -> String {
        format!("handoff-limit-{day}")
    }
}

/// What the model may do in a conversation. A later one may do more.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Nothing.
    #[default]
    Off,
    /// It writes drafts. Nothing goes out without a person.
    Suggest,
    /// It answers.
    Auto,
}

impl Mode {
    /// The name in the database and in JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Suggest => "suggest",
            Self::Auto => "auto",
        }
    }

    /// The mode with that name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Off, Self::Suggest, Self::Auto]
            .into_iter()
            .find(|mode| mode.as_str() == name)
    }
}

/// What to do about a customer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactPolicy {
    /// As with everybody.
    #[default]
    Default,
    /// The team answers.
    Off,
    /// The team answers, and the customer is told that somebody will.
    Hold,
}

/// What a playbook does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybookAction {
    /// The customer gets its text and these files, in this order.
    Send(Vec<Uuid>),
    /// The customer gets its text, or else the one of a hand-over, and a person takes over.
    Hold,
}

/// What to do in a certain case. Those that only tell the model how to answer belong in its instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplyPlaybook {
    /// Its name, one of a kind.
    pub name: String,
    /// When it applies, for the model.
    pub applies: String,
    /// What it does.
    pub action: PlaybookAction,
    /// What the customer reads. Empty: what the model wrote.
    pub text: String,
    /// Words that apply it without a model.
    pub keywords: Vec<String>,
}

impl ReplyPlaybook {
    /// One without a text and without keywords.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        applies: impl Into<String>,
        action: PlaybookAction,
    ) -> Self {
        Self {
            name: name.into(),
            applies: applies.into(),
            action,
            text: String::new(),
            keywords: Vec::new(),
        }
    }
}

/// How a workspace has its customers answered. The default is not at all.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ReplySettings {
    /// Whether it uses this at all, and has a key for a model.
    pub enabled: bool,
    /// How long to wait after a message, so that a customer who writes on gets one answer.
    pub debounce: Duration,
    /// How many answers a conversation gets without a person.
    pub max_auto_replies: u32,
    /// Words with which a customer asks for a person.
    pub handoff_keywords: Vec<String>,
    /// How long the model is silent after a person has written.
    pub takeover: Duration,
    /// What the customer reads when a person has to answer. Empty: nothing.
    pub handoff_message: String,
    /// The playbooks that do something.
    pub playbooks: Vec<ReplyPlaybook>,
}

/// An answer of the application itself, instead of one of a playbook or the model.
#[derive(Clone, PartialEq, Eq)]
pub enum Instead {
    /// This text, sent or as a draft, as [`Mode`] says.
    Answer {
        /// What the customer reads.
        text: String,
        /// Why, for the log.
        reason: String,
    },
    /// None. The team is told why.
    Team(String),
}

/// Without the text.
impl fmt::Debug for Instead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Answer { reason, .. } => write!(f, "Answer({reason})"),
            Self::Team(reason) => write!(f, "Team({reason})"),
        }
    }
}

/// A conversation as it is now, and the message in question.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a fact of its own, and all can be true"
)]
pub struct ReplyView {
    /// The last message of the customer.
    pub latest: Option<Uuid>,
    /// How long ago the message was sent.
    pub age: Duration,
    /// The words of all messages of the customer that nobody has answered, those of a transcribed clip included. Not of
    /// this message alone: a customer who asks for a person and writes on gets one look, at the last message.
    pub words: String,
    /// Whether it is not to be answered now: a clip is still being transcribed, for example. Schedule it again after that.
    pub wait: bool,
    /// Whether it is from a colleague. They are not answered.
    pub colleague: bool,
    /// The account it came to.
    pub account: Uuid,
    /// Whether that is connected.
    pub connected: bool,
    /// The most that the model may do here, whatever people chose.
    pub most: Mode,
    /// Whether the conversation is closed.
    pub closed: bool,
    /// Whether the channel takes a free text now.
    pub window_open: bool,
    /// Whether it is an hour in which the model answers.
    pub in_hours: bool,
    /// Whether a person has written after the message.
    pub person_replied: bool,
    /// Whether a person has written within [`ReplySettings::takeover`]. False when that is zero.
    pub person_lately: bool,
    /// What to do about the customer.
    pub policy: ContactPolicy,
    /// How many messages of the model went out in this conversation.
    pub sent: u32,
    /// How many runs within the last hour have replied or suggested.
    pub answers_last_hour: u32,
    /// Whether a message with a key of [`keys::hold`], [`keys::handoff`], [`keys::budget`] or [`keys::limit`] went out
    /// within [`HOLD_REPEAT`].
    pub held_lately: bool,
    /// Whether there is nothing for the model to read.
    pub empty: bool,
    /// Whether the budget of the day is used up.
    pub budget_reached: bool,
    /// An answer of the application itself.
    pub instead: Option<Instead>,
    /// The customer.
    pub contact: Option<Uuid>,
    /// Their name, for the log.
    pub contact_label: Option<String>,
}

/// Without words and names.
impl fmt::Debug for ReplyView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyView")
            .field("latest", &self.latest)
            .field("account", &self.account)
            .field("contact", &self.contact)
            .finish_non_exhaustive()
    }
}

impl ReplyView {
    /// A connected conversation in which nothing keeps the model from an answer to this message.
    #[must_use]
    pub fn open(message: Uuid, account: Uuid, words: impl Into<String>) -> Self {
        Self {
            latest: Some(message),
            age: Duration::ZERO,
            words: words.into(),
            wait: false,
            colleague: false,
            account,
            connected: true,
            most: Mode::Auto,
            closed: false,
            window_open: true,
            in_hours: true,
            person_replied: false,
            person_lately: false,
            policy: ContactPolicy::Default,
            sent: 0,
            answers_last_hour: 0,
            held_lately: false,
            empty: false,
            budget_reached: false,
            instead: None,
            contact: None,
            contact_label: None,
        }
    }
}

/// All that a decision needs.
#[derive(Debug, Clone, Copy)]
pub struct Situation<'a> {
    /// The message.
    pub message: Uuid,
    /// The conversation.
    pub view: &'a ReplyView,
    /// The settings of the workspace.
    pub settings: &'a ReplySettings,
    /// What people chose for the conversation or its account.
    pub mode: Mode,
    /// Whether they stopped it for now.
    pub paused: bool,
    /// Whether the message has got its answer.
    pub answered: bool,
    /// A playbook whose keyword is in the message, by [`playbook_for`], and that was not applied within
    /// [`PLAYBOOK_REPEAT`].
    pub playbook: Option<&'a ReplyPlaybook>,
}

/// What happens with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict<'a> {
    /// Nothing, and nothing is written down.
    Ignore,
    /// Nothing, for this [`reason`].
    Skip(&'static str),
    /// The team answers, as the [`ContactPolicy`] says.
    Team(ContactPolicy),
    /// The customer asked for a person with this keyword.
    HandOff(&'a str),
    /// The application answers.
    Instead(&'a Instead),
    /// The playbook is applied.
    Playbook(&'a ReplyPlaybook),
    /// The budget is used up: the team answers.
    Budget,
    /// The model answers.
    Model,
}

impl Situation<'_> {
    /// What the model may do.
    #[must_use]
    pub fn allowed(&self) -> Mode {
        self.mode.min(self.view.most)
    }
}

/// What happens with a message. The first thing that applies counts.
#[must_use]
pub fn decide<'a>(now: &Situation<'a>) -> Verdict<'a> {
    let Situation { view, settings, .. } = *now;
    if view.latest != Some(now.message) || view.colleague || view.wait || now.answered {
        return Verdict::Ignore;
    }
    let taken_over = now.paused || view.person_lately;
    for (applies, why) in [
        (!settings.enabled, reason::DISABLED),
        (now.allowed() == Mode::Off, reason::MODE_OFF),
        (!view.connected, reason::DISCONNECTED),
        (view.closed, reason::CLOSED),
        (view.person_replied, reason::PERSON_REPLIED),
        (taken_over, reason::TAKEN_OVER),
    ] {
        if applies {
            return Verdict::Skip(why);
        }
    }
    if view.policy != ContactPolicy::Default {
        return Verdict::Team(view.policy);
    }
    if !view.window_open {
        return Verdict::Skip(reason::WINDOW_CLOSED);
    }
    if !view.in_hours {
        return Verdict::Skip(reason::OUTSIDE_HOURS);
    }
    if let Some(word) = keyword(&settings.handoff_keywords, &view.words) {
        return Verdict::HandOff(word);
    }
    if is_at_limit(now) {
        return Verdict::Skip(reason::LIMIT_REACHED);
    }
    if view.answers_last_hour >= ANSWERS_PER_HOUR {
        return Verdict::Skip(reason::RATE_LIMITED);
    }
    if let Some(instead) = &view.instead {
        return Verdict::Instead(instead);
    }
    if let Some(playbook) = now.playbook {
        return Verdict::Playbook(playbook);
    }
    if view.empty {
        return Verdict::Skip(reason::EMPTY);
    }
    if view.budget_reached {
        return Verdict::Budget;
    }
    Verdict::Model
}

fn is_at_limit(now: &Situation<'_>) -> bool {
    now.allowed() == Mode::Auto && now.view.sent >= now.settings.max_auto_replies
}

/// Why an answer that is ready must not be used any more: things change while a model writes. Only
/// [`reason::SUPERSEDED`] means that nobody has to do anything.
#[must_use]
pub fn stale(now: &Situation<'_>) -> Option<&'static str> {
    let Situation { view, settings, .. } = *now;
    let policy = match view.policy {
        ContactPolicy::Default => None,
        ContactPolicy::Off => Some(reason::CONTACT_OFF),
        ContactPolicy::Hold => Some(reason::CONTACT_HOLD),
    };
    let later = view.latest != Some(now.message);
    let of_no_use = [
        (!settings.enabled, reason::DISABLED),
        (now.allowed() == Mode::Off, reason::MODE_OFF),
        (view.closed, reason::CLOSED),
        (now.paused, reason::TAKEN_OVER),
        (view.colleague || now.answered, reason::SUPERSEDED),
        (policy.is_some(), policy.unwrap_or_default()),
        (view.person_replied, reason::PERSON_REPLIED),
        (later, reason::SUPERSEDED),
        (!view.connected, reason::DISCONNECTED),
        (!view.window_open, reason::WINDOW_CLOSED),
        (is_at_limit(now), reason::LIMIT_REACHED),
    ];
    of_no_use
        .into_iter()
        .find_map(|(applies, why)| applies.then_some(why))
}

/// Whether a message that has just come in is worth a look later.
#[must_use]
pub fn is_worth_a_job(now: &Situation<'_>) -> bool {
    let view = now.view;
    view.latest == Some(now.message)
        && view.age <= MAX_AGE
        && !(view.colleague || view.wait || now.answered)
        && view.connected
        && now.settings.enabled
        && now.allowed() != Mode::Off
}

/// The first of these words that is in a text. Spaces, vowel signs and the forms of a letter do not matter.
#[must_use]
pub fn keyword<'a>(words: &'a [String], text: &str) -> Option<&'a str> {
    let found = words.iter().find(|word| contains_key(text, word));
    found.map(String::as_str)
}

/// The first playbook with a keyword that is in a text.
#[must_use]
pub fn playbook_for<'a>(playbooks: &'a [ReplyPlaybook], text: &str) -> Option<&'a ReplyPlaybook> {
    playbooks
        .iter()
        .find(|playbook| keyword(&playbook.keywords, text).is_some())
}

/// Whether a person sends the draft that they saw, unchanged, and it is still the draft. Spaces at the ends do not matter.
#[must_use]
pub fn is_current_draft(current: Option<&str>, seen: &str, text: &str) -> bool {
    let seen = seen.trim();
    !seen.is_empty() && current.map(str::trim) == Some(seen) && text.trim() == seen
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: Uuid = Uuid::from_u128(1);

    struct World {
        view: ReplyView,
        settings: ReplySettings,
        mode: Mode,
        paused: bool,
        answered: bool,
        applied_lately: bool,
    }

    impl World {
        fn new() -> Self {
            Self {
                view: ReplyView::open(MESSAGE, Uuid::from_u128(2), "I want a refund, please"),
                settings: ReplySettings {
                    enabled: true,
                    max_auto_replies: 10,
                    ..ReplySettings::default()
                },
                mode: Mode::Auto,
                paused: false,
                answered: false,
                applied_lately: false,
            }
        }

        fn now(&self) -> Situation<'_> {
            let playbook = playbook_for(&self.settings.playbooks, &self.view.words);
            Situation {
                message: MESSAGE,
                view: &self.view,
                settings: &self.settings,
                mode: self.mode,
                paused: self.paused,
                answered: self.answered,
                playbook: playbook.filter(|_| !self.applied_lately),
            }
        }
    }

    type Change = fn(&mut World);

    fn refund() -> ReplyPlaybook {
        let mut refund = ReplyPlaybook::new("Refund", "Money back", PlaybookAction::Hold);
        refund.keywords = vec!["REFUND".to_owned()];
        refund
    }

    /// Every gate, in its order.
    const GATES: &[(&str, Change)] = &[
        ("Ignore", |w| w.view.latest = Some(Uuid::nil())),
        ("Ignore", |w| w.view.colleague = true),
        ("Ignore", |w| w.view.wait = true),
        ("Ignore", |w| w.answered = true),
        (r#"Skip("disabled")"#, |w| w.settings.enabled = false),
        (r#"Skip("mode_off")"#, |w| w.mode = Mode::Off),
        (r#"Skip("account_disconnected")"#, |w| {
            w.view.connected = false;
        }),
        (r#"Skip("closed")"#, |w| w.view.closed = true),
        (r#"Skip("operator_replied")"#, |w| {
            w.view.person_replied = true;
        }),
        (r#"Skip("human_takeover")"#, |w| w.paused = true),
        ("Team(Hold)", |w| w.view.policy = ContactPolicy::Hold),
        (r#"Skip("window_closed")"#, |w| w.view.window_open = false),
        (r#"Skip("outside_hours")"#, |w| w.view.in_hours = false),
        (r#"HandOff("re fund")"#, |w| {
            w.settings.handoff_keywords = vec!["human".to_owned(), "re fund".to_owned()];
        }),
        (r#"Skip("limit_reached")"#, |w| w.view.sent = 10),
        (r#"Skip("rate_limited")"#, |w| {
            w.view.answers_last_hour = ANSWERS_PER_HOUR;
        }),
        ("Instead(Team(voice_off))", |w| {
            w.view.instead = Some(Instead::Team("voice_off".to_owned()));
        }),
        ("Playbook(", |w| w.settings.playbooks = vec![refund()]),
        (r#"Skip("empty_reply")"#, |w| w.view.empty = true),
        ("Budget", |w| w.view.budget_reached = true),
    ];

    #[test]
    fn the_first_gate_that_applies_counts() {
        assert_eq!(decide(&World::new().now()), Verdict::Model);
        // From the last to the first: each one wins over all that come after it.
        let mut all = World::new();
        for (verdict, change) in GATES.iter().rev() {
            let mut alone = World::new();
            change(&mut alone);
            change(&mut all);
            for world in [&alone, &all] {
                let got = format!("{:?}", decide(&world.now()));
                assert!(got.starts_with(verdict), "{got} for {verdict}");
            }
        }
    }

    #[test]
    fn some_gates_have_a_second_way_in() {
        let skips = |change: Change| {
            let mut world = World::new();
            change(&mut world);
            format!("{:?}", decide(&world.now()))
        };
        assert_eq!(
            skips(|w| w.view.person_lately = true),
            r#"Skip("human_takeover")"#
        );
        assert_eq!(skips(|w| w.view.most = Mode::Off), r#"Skip("mode_off")"#);
        // Drafts do not count as answers.
        for change in [(|w| w.mode = Mode::Suggest) as Change, |w| {
            w.view.most = Mode::Suggest
        }] {
            let mut world = World::new();
            world.view.sent = 10;
            change(&mut world);
            assert_eq!(decide(&world.now()), Verdict::Model);
        }
        let mut world = World::new();
        world.settings.playbooks = vec![refund()];
        world.applied_lately = true;
        assert_eq!(decide(&world.now()), Verdict::Model);
    }

    #[test]
    fn an_answer_can_come_too_late() {
        assert_eq!(stale(&World::new().now()), None);
        let gates: &[(&str, Change)] = &[
            ("disabled", |w| w.settings.enabled = false),
            ("mode_off", |w| w.mode = Mode::Off),
            ("closed", |w| w.view.closed = true),
            ("human_takeover", |w| w.paused = true),
            ("superseded", |w| w.view.colleague = true),
            ("contact_off", |w| w.view.policy = ContactPolicy::Off),
            ("operator_replied", |w| w.view.person_replied = true),
            ("superseded", |w| w.view.latest = None),
            ("account_disconnected", |w| w.view.connected = false),
            ("window_closed", |w| w.view.window_open = false),
            ("limit_reached", |w| w.view.sent = 10),
        ];
        let mut all = World::new();
        for (why, change) in gates.iter().rev() {
            let mut alone = World::new();
            change(&mut alone);
            change(&mut all);
            assert_eq!(stale(&alone.now()), Some(*why));
            assert_eq!(stale(&all.now()), Some(*why));
        }
        // What was no reason to begin with is none now.
        let mut world = World::new();
        world.view.in_hours = false;
        world.view.budget_reached = true;
        world.view.person_lately = true;
        assert_eq!(stale(&world.now()), None);
        world.answered = true;
        assert_eq!(stale(&world.now()), Some(reason::SUPERSEDED));
    }

    #[test]
    fn a_late_copy_gets_no_job() {
        let mut world = World::new();
        world.view.age = MAX_AGE;
        assert!(is_worth_a_job(&world.now()));
        world.view.age += Duration::from_secs(1);
        assert!(!is_worth_a_job(&world.now()));
        for change in [
            (|w| w.mode = Mode::Off) as Change,
            |w| w.view.wait = true,
            |w| w.view.connected = false,
            |w| w.settings.enabled = false,
            |w| w.view.latest = None,
        ] {
            let mut world = World::new();
            change(&mut world);
            assert!(!is_worth_a_job(&world.now()));
        }
    }

    #[test]
    fn a_draft_is_sent_only_as_it_was_seen() {
        assert!(is_current_draft(Some("Hi "), "Hi", " Hi"));
        assert!(!is_current_draft(Some("Hi"), "Hi", "Hi!"));
        assert!(!is_current_draft(Some("Hello"), "Hi", "Hi"));
        assert!(!is_current_draft(None, "Hi", "Hi"));
        assert!(!is_current_draft(Some(""), "", ""));
    }

    #[test]
    fn keys_and_names_stay() {
        let id = "00000000-0000-0000-0000-000000000001";
        assert_eq!(keys::answer(MESSAGE), format!("ai-{id}"));
        assert_eq!(keys::file(MESSAGE, 2), format!("ai-{id}-file-2"));
        assert_eq!(keys::handoff(MESSAGE), format!("handoff-{id}"));
        assert_eq!(keys::hold(MESSAGE), format!("hold-{id}"));
        assert_eq!(keys::budget("2026-01-02"), "handoff-budget-2026-01-02");
        assert_eq!(keys::limit("2026-01-02"), "handoff-limit-2026-01-02");
        for mode in [Mode::Off, Mode::Suggest, Mode::Auto] {
            assert_eq!(Mode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(Mode::parse("inherit"), None);
    }

    #[test]
    fn debug_has_no_words() {
        let mut world = World::new();
        world.view.contact_label = Some("Anna".to_owned());
        world.view.instead = Some(Instead::Answer {
            text: "secret".to_owned(),
            reason: "voice".to_owned(),
        });
        let text = format!("{:?} {:?}", world.now(), world.view.instead);
        assert!(!text.contains("refund") && !text.contains("Anna") && !text.contains("secret"));
    }
}
