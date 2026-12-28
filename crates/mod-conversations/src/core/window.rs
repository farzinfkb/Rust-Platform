use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

/// When a channel lets us write to somebody.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyWindow {
    /// Always.
    Always,
    /// From their first message on.
    AfterInbound,
    /// For some time after each of their messages.
    Rolling {
        /// How long everything is allowed.
        open: Duration,
        /// What is allowed after that.
        then: Then,
    },
}

/// What is left when the first part of a [`ReplyWindow::Rolling`] is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Then {
    /// Nothing.
    Nothing,
    /// Answers of a person, up to this age of the last message.
    Person(Duration),
    /// Templates that the platform approved.
    Template,
}

/// What may be sent now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowState {
    /// Everything.
    Open,
    /// What a person wrote.
    PersonOnly,
    /// Templates.
    TemplateOnly,
    /// Nothing.
    Closed,
}

/// A state and when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// What may be sent now.
    pub state: WindowState,
    /// When that changes by itself.
    pub until: Option<DateTime<Utc>>,
}

impl ReplyWindow {
    /// What may be sent at `now` to somebody whose last message is from `last_inbound`.
    #[must_use]
    pub fn at(self, last_inbound: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Window {
        let lasting = |state| Window { state, until: None };
        let (open, then) = match (self, last_inbound) {
            (Self::Always, _) | (Self::AfterInbound, Some(_)) => return lasting(WindowState::Open),
            (Self::AfterInbound, None) => return lasting(WindowState::Closed),
            (Self::Rolling { open, then }, _) => (open, then),
        };
        let within = |age: Duration, state| {
            let last = last_inbound?;
            // An end that no date can name never comes.
            let until = TimeDelta::from_std(age)
                .ok()
                .and_then(|age| last.checked_add_signed(age));
            until
                .is_none_or(|end| end > now)
                .then_some(Window { state, until })
        };
        if let Some(window) = within(open, WindowState::Open) {
            return window;
        }
        match then {
            Then::Template => lasting(WindowState::TemplateOnly),
            Then::Nothing => lasting(WindowState::Closed),
            Then::Person(age) => {
                within(age, WindowState::PersonOnly).unwrap_or(lasting(WindowState::Closed))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn windows_end_on_time() {
        let last = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let day = HOUR * 24;
        let person = ReplyWindow::Rolling {
            open: day,
            then: Then::Person(day * 7),
        };
        let template = ReplyWindow::Rolling {
            open: day,
            then: Then::Template,
        };
        let plain = ReplyWindow::Rolling {
            open: day,
            then: Then::Nothing,
        };
        let second = Duration::from_secs(1);
        use WindowState::{Closed, Open, PersonOnly, TemplateOnly};
        for (window, age, state, until) in [
            (person, day - second, Open, Some(day)),
            (person, day, PersonOnly, Some(day * 7)),
            (person, day * 7 - second, PersonOnly, Some(day * 7)),
            (person, day * 7, Closed, None),
            (template, day - second, Open, Some(day)),
            (template, day, TemplateOnly, None),
            (template, day * 1000, TemplateOnly, None),
            (plain, day, Closed, None),
            (ReplyWindow::Always, day * 1000, Open, None),
            (ReplyWindow::AfterInbound, day * 1000, Open, None),
        ] {
            let got = window.at(Some(last), last + age);
            assert_eq!(got.state, state, "{window:?} {age:?}");
            assert_eq!(got.until, until.map(|age| last + age));
        }
        for (window, state) in [
            (person, Closed),
            (template, TemplateOnly),
            (ReplyWindow::Always, Open),
            (ReplyWindow::AfterInbound, Closed),
        ] {
            assert_eq!(window.at(None, last).state, state, "{window:?} never wrote");
        }
    }

    #[test]
    fn a_window_without_an_end_stays_open() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        for (open, then, state) in [
            (Duration::MAX, Then::Nothing, WindowState::Open),
            (HOUR, Then::Person(Duration::MAX), WindowState::PersonOnly),
        ] {
            let endless = ReplyWindow::Rolling { open, then };
            let window = endless.at(Some(now - HOUR * 2), now);
            assert_eq!(window, Window { state, until: None });
            assert_eq!(endless.at(None, now).state, WindowState::Closed);
        }
    }
}
