use serde::{Deserialize, Serialize};

/// An enum with a stored name for each value.
macro_rules! named {
    ($(#[$doc:meta])* $name:ident { $($(#[$value_doc:meta])* $value:ident = $text:literal,)+ }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$value_doc])* #[serde(rename = $text)] $value,)+
        }

        impl $name {
            /// The stored name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$value => $text,)+
                }
            }

            /// The value of a stored name.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$value),)+
                    _ => None,
                }
            }
        }

        #[cfg(feature = "db")]
        const _: () = {
            use sqlx::{Database, Postgres, encode::IsNull, error::BoxDynError, postgres::PgHasArrayType};

            impl sqlx::Type<Postgres> for $name {
                fn type_info() -> <Postgres as Database>::TypeInfo {
                    <str as sqlx::Type<Postgres>>::type_info()
                }

                fn compatible(ty: &<Postgres as Database>::TypeInfo) -> bool {
                    <str as sqlx::Type<Postgres>>::compatible(ty)
                }
            }

            impl PgHasArrayType for $name {
                fn array_type_info() -> <Postgres as Database>::TypeInfo {
                    <&str as PgHasArrayType>::array_type_info()
                }
            }

            impl sqlx::Encode<'_, Postgres> for $name {
                fn encode_by_ref(
                    &self,
                    buffer: &mut <Postgres as Database>::ArgumentBuffer,
                ) -> Result<IsNull, BoxDynError> {
                    <&str as sqlx::Encode<'_, Postgres>>::encode(self.as_str(), buffer)
                }
            }

            impl<'r> sqlx::Decode<'r, Postgres> for $name {
                fn decode(value: <Postgres as Database>::ValueRef<'r>) -> Result<Self, BoxDynError> {
                    let text = <&str as sqlx::Decode<'r, Postgres>>::decode(value)?;
                    Self::parse(text).ok_or_else(|| concat!("unknown ", stringify!($name)).into())
                }
            }
        };
    };
}

named! {
    /// Whether an account of a channel works.
    AccountStatus {
        /// It takes in what arrives and sends.
        Active = "active",
        /// The team turned it off. What arrived before that still comes in.
        Paused = "paused",
        /// The platform or the team ended the connection.
        Disconnected = "disconnected",
    }
}

named! {
    /// Whether somebody still has to look after a conversation.
    ConversationStatus {
        /// Yes.
        Open = "open",
        /// No. The next message of the contact opens it again.
        Closed = "closed",
    }
}

named! {
    /// How soon a conversation wants an answer.
    Priority {
        /// Before the others.
        High = "high",
        /// The default.
        Normal = "normal",
        /// After the others.
        Low = "low",
    }
}

named! {
    /// From whom a message is.
    Direction {
        /// From the contact.
        In = "in",
        /// From us.
        Out = "out",
    }
}

named! {
    /// What kind of author a message has.
    Author {
        /// The other side.
        Contact = "contact",
        /// Somebody of the team.
        Person = "person",
        /// A program that wrote it alone.
        Ai = "ai",
    }
}

named! {
    /// How far a message came.
    MessageStatus {
        /// Stored here, and not known to be sent.
        Pending = "pending",
        /// The platform took it. Also the state of everything the contact wrote.
        Sent = "sent",
        /// It reached a device.
        Delivered = "delivered",
        /// The contact saw it.
        Read = "read",
        /// It did not arrive.
        Failed = "failed",
    }
}

named! {
    /// A change of a message that was sent.
    Action {
        /// Another text.
        Edit = "edit",
        /// Take it back.
        Delete = "delete",
    }
}

named! {
    /// Why a message was not sent, or a change of it did not happen.
    #[non_exhaustive]
    Failure {
        /// The account is paused or disconnected.
        AccountDisconnected = "account_disconnected",
        /// The application has no provider for the account.
        ChannelNotConfigured = "channel_not_configured",
        /// Too much time passed since the contact wrote.
        WindowClosed = "window_closed",
        /// Too much time passed for anything but a template.
        TemplateRequired = "template_required",
        /// Too much time passed for a program to answer.
        PersonRequired = "person_required",
        /// The platform does not want it.
        Refused = "refused",
        /// The platform could not be reached in all attempts.
        Unreachable = "unreachable",
        /// It may have arrived and nobody can say. Somebody has to look before it is sent again.
        Unconfirmed = "unconfirmed",
        /// The platform took it and said later that it did not arrive.
        NotDelivered = "not_delivered",
    }
}

impl Priority {
    /// Its place in a list: the highest comes first. The table has the same numbers.
    #[must_use]
    pub const fn urgency(self) -> i16 {
        match self {
            Self::High => 2,
            Self::Normal => 1,
            Self::Low => 0,
        }
    }
}

impl MessageStatus {
    const fn rank(self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::Sent => 1,
            Self::Delivered => 2,
            Self::Read => 3,
            Self::Failed => 4,
        }
    }

    /// Whether news of `next` changes this status. Platforms repeat and mix up their news, so it only goes forward;
    /// a failure always counts.
    #[must_use]
    pub const fn yields_to(self, next: Self) -> bool {
        matches!(next, Self::Failed) || next.rank() > self.rank()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_only_goes_forward() {
        use MessageStatus::{Delivered, Failed, Pending, Read, Sent};
        let order = [Pending, Sent, Delivered, Read];
        for (i, now) in order.into_iter().enumerate() {
            for (j, next) in order.into_iter().enumerate() {
                assert_eq!(now.yields_to(next), j > i, "{now:?} {next:?}");
            }
            assert!(now.yields_to(Failed));
            assert!(!Failed.yields_to(now));
        }
        assert!(Failed.yields_to(Failed), "its reason can be new");
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(Author::parse("person"), Some(Author::Person));
        assert_eq!(Author::parse("Person"), None);
        assert_eq!(Failure::Unconfirmed.as_str(), "unconfirmed");
        let json = serde_json::to_string(&Failure::WindowClosed).unwrap();
        assert_eq!(json, "\"window_closed\"");
    }
}
