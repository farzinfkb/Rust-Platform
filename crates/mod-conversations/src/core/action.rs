use std::time::Duration;

use super::{Action, Direction, MessageStatus};

/// For how long a channel lets us change what we sent. `None` where it does not at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActionRules {
    /// Its text.
    pub edit: Option<Duration>,
    /// Taking it back.
    pub delete: Option<Duration>,
}

/// What counts of a message when somebody wants to change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    /// From whom it is.
    pub direction: Direction,
    /// How far it came.
    pub status: MessageStatus,
    /// The platform gave it an id.
    pub linked: bool,
    /// It was taken back.
    pub deleted: bool,
    /// It is a template.
    pub template: bool,
    /// A change of it is under way.
    pub busy: bool,
    /// How long ago it was sent.
    pub age: Duration,
}

/// Why a message cannot be changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionRefusal {
    /// The channel has no such thing.
    NotSupported,
    /// It is from the contact.
    NotYours,
    /// It was taken back already.
    Deleted,
    /// It never arrived, or the platform gave it no id.
    NotSent,
    /// Templates stay as they are.
    Template,
    /// Another change is under way.
    Busy,
    /// The time for it is over.
    TooOld,
}

impl ActionRefusal {
    /// A stable name for clients.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotSupported => "not_supported",
            Self::NotYours => "not_yours",
            Self::Deleted => "deleted",
            Self::NotSent => "not_sent",
            Self::Template => "template",
            Self::Busy => "busy",
            Self::TooOld => "too_old",
        }
    }
}

/// Why `action` cannot be done to a message; `None` when it can.
#[must_use]
pub fn action_refusal(action: Action, rules: ActionRules, message: Sent) -> Option<ActionRefusal> {
    let time = match action {
        Action::Edit => rules.edit,
        Action::Delete => rules.delete,
    };
    let Some(time) = time else {
        return Some(ActionRefusal::NotSupported);
    };
    let unsent = matches!(
        message.status,
        MessageStatus::Pending | MessageStatus::Failed
    );
    [
        (message.direction != Direction::Out, ActionRefusal::NotYours),
        (message.deleted, ActionRefusal::Deleted),
        (unsent || !message.linked, ActionRefusal::NotSent),
        (
            message.template && action == Action::Edit,
            ActionRefusal::Template,
        ),
        (message.busy, ActionRefusal::Busy),
        (message.age > time, ActionRefusal::TooOld),
    ]
    .into_iter()
    .find_map(|(applies, why)| applies.then_some(why))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_may_change_what() {
        use Action::{Delete, Edit};
        let hour = Duration::from_secs(3600);
        let rules = ActionRules {
            edit: Some(hour),
            delete: Some(hour * 2),
        };
        let sent = Sent {
            direction: Direction::Out,
            status: MessageStatus::Read,
            linked: true,
            deleted: false,
            template: false,
            busy: false,
            age: hour,
        };
        let ask = |action, message| action_refusal(action, rules, message);
        assert_eq!(ask(Edit, sent), None);
        assert_eq!(
            action_refusal(Edit, ActionRules::default(), sent),
            Some(ActionRefusal::NotSupported)
        );
        let status = |status| Sent { status, ..sent };
        let direction = Direction::In;
        let age = hour + Duration::from_secs(1);
        for (message, edit, delete) in [
            (Sent { direction, ..sent }, "not_yours", "not_yours"),
            (status(MessageStatus::Pending), "not_sent", "not_sent"),
            (status(MessageStatus::Failed), "not_sent", "not_sent"),
            (
                Sent {
                    linked: false,
                    ..sent
                },
                "not_sent",
                "not_sent",
            ),
            (
                Sent {
                    deleted: true,
                    ..sent
                },
                "deleted",
                "deleted",
            ),
            (
                Sent {
                    template: true,
                    ..sent
                },
                "template",
                "",
            ),
            (Sent { busy: true, ..sent }, "busy", "busy"),
            (Sent { age, ..sent }, "too_old", ""),
        ] {
            let name = |action| ask(action, message).map_or("", ActionRefusal::as_str);
            assert_eq!((name(Edit), name(Delete)), (edit, delete), "{message:?}");
        }
    }
}
