//! What a send does next. The rules live here so that they can be tested as a table.

use std::time::Duration;

use super::{Failure, WindowState};

/// What can be done when nobody knows whether a message arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterUnclear {
    /// The platform can be asked for the messages it has.
    LookUp,
    /// The platform drops a second copy by its key, so sending again is safe.
    SendAgain,
    /// Neither. The message fails as unconfirmed, because a second copy would be worse.
    GiveUp,
}

/// What is known before an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Situation {
    /// What the platform allows now.
    pub window: WindowState,
    /// A person wrote it.
    pub by_person: bool,
    /// It is a template.
    pub template: bool,
    /// An earlier attempt may have reached the platform.
    pub unclear: bool,
    /// What the provider can do about that.
    pub after_unclear: AfterUnclear,
    /// Attempts so far.
    pub attempts: u32,
    /// Most attempts.
    pub max_attempts: u32,
}

/// What an attempt does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Send it.
    Send,
    /// Look for it first, and send it when it is not there.
    LookUp,
    /// Nothing more is tried.
    Fail(Failure),
}

/// What to do with a message whose time has come.
#[must_use]
pub fn plan(now: Situation) -> Plan {
    if now.unclear && now.after_unclear == AfterUnclear::GiveUp {
        return Plan::Fail(Failure::Unconfirmed);
    }
    // An attempt whose process died was counted, but had nobody to say that it was the last.
    if now.attempts >= now.max_attempts {
        return Plan::Fail(if now.unclear {
            Failure::Unconfirmed
        } else {
            Failure::Unreachable
        });
    }
    // Whether it arrived can still be asked when nothing may be sent any more.
    if now.unclear && now.after_unclear == AfterUnclear::LookUp {
        return Plan::LookUp;
    }
    match refusal(now.window, now.by_person, now.template) {
        Some(why) => Plan::Fail(why),
        None => Plan::Send,
    }
}

/// Why the window of the platform keeps a message back.
#[must_use]
pub fn refusal(window: WindowState, by_person: bool, template: bool) -> Option<Failure> {
    match window {
        _ if template => None,
        WindowState::Open => None,
        WindowState::PersonOnly => (!by_person).then_some(Failure::PersonRequired),
        WindowState::TemplateOnly => Some(Failure::TemplateRequired),
        WindowState::Closed => Some(Failure::WindowClosed),
    }
}

/// How an attempt that did not succeed ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The platform does not want it.
    Refused,
    /// It did not reach the platform. With a time when the platform asked to wait.
    Later(Option<Duration>),
    /// It may have reached the platform.
    Unclear,
}

/// An attempt that did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    /// Its number, from 1.
    pub number: u32,
    /// Whether this or an earlier one may have reached the platform.
    pub unclear: bool,
    /// Whether a wait that the platform asks for is free. Not for ever, or a platform that always asks for one keeps a
    /// message pending without an end.
    pub patient: bool,
    /// How it ended.
    pub result: Outcome,
}

/// How long and how often something is tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Most attempts.
    pub attempts: u32,
    /// The wait after the first; it doubles each time.
    pub backoff: Duration,
}

/// What follows an attempt that did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Nothing more is tried.
    Fail(Failure),
    /// Another attempt.
    Again {
        /// After this time.
        after: Duration,
        /// Whether this one counts.
        spent: bool,
        /// Whether it may have reached the platform.
        unclear: bool,
    },
}

/// The longest wait that a platform can ask for.
const MAX_WAIT: Duration = Duration::from_secs(3600);
/// A message that just arrived is not in every list of the platform at once.
const LOOK_AFTER: Duration = Duration::from_secs(20);

/// What follows `attempt`.
#[must_use]
pub fn after(attempt: Attempt, limits: Limits, can: AfterUnclear) -> Next {
    let unclear = attempt.unclear || attempt.result == Outcome::Unclear;
    let doublings = attempt.number.saturating_sub(1).min(20);
    let mut wait = limits.backoff.saturating_mul(1 << doublings).min(MAX_WAIT);
    match attempt.result {
        // It refuses this copy. An earlier one may be there, unless somebody just looked.
        Outcome::Refused if attempt.unclear && can != AfterUnclear::LookUp => {
            return Next::Fail(Failure::Unconfirmed);
        }
        Outcome::Refused => return Next::Fail(Failure::Refused),
        Outcome::Unclear if can == AfterUnclear::GiveUp => return Next::Fail(Failure::Unconfirmed),
        Outcome::Later(Some(asked)) => {
            wait = asked.clamp(Duration::from_secs(1), MAX_WAIT);
            if attempt.patient {
                return Next::Again {
                    after: wait,
                    spent: false,
                    unclear,
                };
            }
        }
        Outcome::Unclear if can == AfterUnclear::LookUp => wait = wait.max(LOOK_AFTER),
        Outcome::Later(None) | Outcome::Unclear => {}
    }
    if attempt.number >= limits.attempts {
        return Next::Fail(if unclear {
            Failure::Unconfirmed
        } else {
            Failure::Unreachable
        });
    }
    Next::Again {
        after: wait,
        spent: true,
        unclear,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AfterUnclear::{GiveUp, LookUp, SendAgain};

    const FRESH: Situation = Situation {
        window: WindowState::Open,
        by_person: true,
        template: false,
        unclear: false,
        after_unclear: GiveUp,
        attempts: 0,
        max_attempts: 6,
    };

    #[test]
    fn plans() {
        use Failure::{PersonRequired, TemplateRequired, Unconfirmed, Unreachable, WindowClosed};
        let closed = Situation {
            window: WindowState::Closed,
            ..FRESH
        };
        let unclear = |after_unclear, s: Situation| Situation {
            unclear: true,
            after_unclear,
            ..s
        };
        let last = Situation {
            attempts: 6,
            ..FRESH
        };
        let person_only = Situation {
            window: WindowState::PersonOnly,
            ..FRESH
        };
        let template_only = Situation {
            window: WindowState::TemplateOnly,
            ..FRESH
        };
        for (now, want) in [
            (FRESH, Plan::Send),
            (closed, Plan::Fail(WindowClosed)),
            (person_only, Plan::Send),
            (
                Situation {
                    by_person: false,
                    ..person_only
                },
                Plan::Fail(PersonRequired),
            ),
            (template_only, Plan::Fail(TemplateRequired)),
            (
                Situation {
                    template: true,
                    ..template_only
                },
                Plan::Send,
            ),
            (last, Plan::Fail(Unreachable)),
            (unclear(LookUp, last), Plan::Fail(Unconfirmed)),
            (unclear(GiveUp, FRESH), Plan::Fail(Unconfirmed)),
            (unclear(SendAgain, FRESH), Plan::Send),
            (unclear(LookUp, FRESH), Plan::LookUp),
            (unclear(LookUp, closed), Plan::LookUp),
            (unclear(SendAgain, closed), Plan::Fail(WindowClosed)),
        ] {
            assert_eq!(plan(now), want, "{now:?}");
        }
    }

    #[test]
    fn what_follows_an_attempt() {
        let limits = Limits {
            attempts: 3,
            backoff: Duration::from_secs(5),
        };
        let next = |number, unclear, result, can| {
            let attempt = Attempt {
                number,
                unclear,
                patient: true,
                result,
            };
            after(attempt, limits, can)
        };
        let impatient = |number| {
            let attempt = Attempt {
                number,
                unclear: false,
                patient: false,
                result: Outcome::Later(Some(Duration::from_secs(30))),
            };
            after(attempt, limits, GiveUp)
        };
        let again = |seconds, spent, unclear| Next::Again {
            after: Duration::from_secs(seconds),
            spent,
            unclear,
        };
        let wait = |seconds| Outcome::Later(Some(Duration::from_secs(seconds)));
        for (got, want) in [
            (
                next(1, false, Outcome::Refused, LookUp),
                Next::Fail(Failure::Refused),
            ),
            (
                next(1, false, Outcome::Later(None), GiveUp),
                again(5, true, false),
            ),
            (
                next(2, false, Outcome::Later(None), GiveUp),
                again(10, true, false),
            ),
            (
                next(3, false, Outcome::Later(None), GiveUp),
                Next::Fail(Failure::Unreachable),
            ),
            (
                next(3, true, Outcome::Later(None), LookUp),
                Next::Fail(Failure::Unconfirmed),
            ),
            (next(3, false, wait(30), GiveUp), again(30, false, false)),
            (next(1, true, wait(0), LookUp), again(1, false, true)),
            (impatient(1), again(30, true, false)),
            (impatient(3), Next::Fail(Failure::Unreachable)),
            (
                next(1, false, wait(1_000_000), GiveUp),
                again(3600, false, false),
            ),
            (
                next(1, true, Outcome::Refused, LookUp),
                Next::Fail(Failure::Refused),
            ),
            (
                next(1, true, Outcome::Refused, SendAgain),
                Next::Fail(Failure::Unconfirmed),
            ),
            (
                next(1, false, Outcome::Unclear, LookUp),
                again(20, true, true),
            ),
            (
                next(1, false, Outcome::Unclear, SendAgain),
                again(5, true, true),
            ),
            (
                next(1, false, Outcome::Unclear, GiveUp),
                Next::Fail(Failure::Unconfirmed),
            ),
            (
                next(3, false, Outcome::Unclear, SendAgain),
                Next::Fail(Failure::Unconfirmed),
            ),
        ] {
            assert_eq!(got, want);
        }
    }
}
