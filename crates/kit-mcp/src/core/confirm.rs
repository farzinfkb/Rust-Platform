use std::fmt;

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use kit_crypto::Key;
use kit_idempotency::core::canonical_json;
use serde_json::Value;
use uuid::Uuid;

/// How long a token is good for, in seconds.
pub const CONFIRM_TTL_SECS: u64 = 600;
const PREFIX: &str = "mcf1.";
const EXPIRY_DIGITS: usize = 10;

/// Why a token does not let a call run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConfirmRefusal {
    /// The call has none.
    #[error("send the confirmToken of the preview together with confirm: true")]
    Missing,
    /// It was given for another call, or is no token.
    #[error(
        "this confirmToken was given for another call: call again without confirm for a new preview"
    )]
    Mismatch,
    /// It is too old.
    #[error(
        "this confirmToken has expired: if an earlier call with it got no answer, read first whether its change was made, \
         then call again without confirm for a new preview"
    )]
    Expired,
    /// It has let a call run.
    #[error(
        "this confirmToken was already used: its change may have been made or is under way, so read the result first, and \
         call again without confirm for a new preview only if nothing changed"
    )]
    Used,
}

impl ConfirmRefusal {
    /// All of them.
    pub const ALL: [Self; 4] = [Self::Missing, Self::Mismatch, Self::Expired, Self::Used];

    /// The code for a program.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Missing => "confirm_token_missing",
            Self::Mismatch => "confirm_mismatch",
            Self::Expired => "confirm_expired",
            Self::Used => "confirm_used",
        }
    }

    /// The status that belongs to it.
    pub const fn status(self) -> u16 {
        match self {
            Self::Missing => 400,
            Self::Mismatch | Self::Expired | Self::Used => 409,
        }
    }
}

/// For whom a token is good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmCaller {
    /// The key.
    pub key: Uuid,
    /// The workspace: one key may work in several.
    pub workspace: Uuid,
}

/// A token that was given with a preview.
#[derive(Clone, PartialEq, Eq)]
pub struct ConfirmToken {
    /// What the client sends back.
    pub token: String,
    /// When it stops to be good, in seconds since 1970.
    pub expires_at: u64,
}

/// Without the token.
impl fmt::Debug for ConfirmToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfirmToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Makes and checks tokens. One is worth something only for the caller, the tool and the arguments that it was made for:
/// what runs is what the preview showed. It is no proof that a person said yes, because the agent itself gets it.
#[derive(Clone)]
pub struct ConfirmTokens(Key);

impl fmt::Debug for ConfirmTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConfirmTokens(..)")
    }
}

impl ConfirmTokens {
    /// With a key that is derived from `key` for this purpose alone.
    pub fn new(key: &Key) -> Self {
        Self(key.derive("mcp-confirm-v1"))
    }

    /// A token for a call, made at `now` (seconds since 1970). `args` are without `confirm` and `confirmToken`.
    /// Two for the same call in the same second are one token, which lets it run once.
    pub fn issue(&self, caller: ConfirmCaller, tool: &str, args: &Value, now: u64) -> ConfirmToken {
        let expires_at = now.saturating_add(CONFIRM_TTL_SECS);
        ConfirmToken {
            token: self.token(caller, tool, args, expires_at),
            expires_at,
        }
    }

    /// Checks a token at `now`, and tells for how many seconds it is still good. Whether it was used, only a store can tell.
    ///
    /// # Errors
    ///
    /// Every [`ConfirmRefusal`] but [`ConfirmRefusal::Used`].
    pub fn check(
        &self,
        token: Option<&str>,
        caller: ConfirmCaller,
        tool: &str,
        args: &Value,
        now: u64,
    ) -> Result<u64, ConfirmRefusal> {
        let token = token.ok_or(ConfirmRefusal::Missing)?;
        let expires_at = token
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.get(..EXPIRY_DIGITS))
            .and_then(|digits| digits.parse().ok())
            .ok_or(ConfirmRefusal::Mismatch)?;
        // The whole text is compared, so a used token has no second spelling.
        let made = self.token(caller, tool, args, expires_at);
        if !kit_crypto::ct_eq(token.as_bytes(), made.as_bytes()) {
            return Err(ConfirmRefusal::Mismatch);
        }
        match expires_at.checked_sub(now) {
            None | Some(0) => Err(ConfirmRefusal::Expired),
            Some(left) => Ok(left),
        }
    }

    fn token(&self, caller: ConfirmCaller, tool: &str, args: &Value, expires_at: u64) -> String {
        let args = canonical_json(args);
        let mac = kit_crypto::mac(
            &self.0,
            format!(
                "{}|{}|{tool}|{args}|{expires_at}",
                caller.key.hyphenated(),
                caller.workspace.hyphenated()
            )
            .as_bytes(),
        );
        format!(
            "{PREFIX}{expires_at}.{}",
            BASE64_URL_SAFE_NO_PAD.encode(mac)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;
    const CALLER: ConfirmCaller = ConfirmCaller {
        key: Uuid::from_u128(7),
        workspace: Uuid::from_u128(8),
    };

    fn tokens() -> ConfirmTokens {
        ConfirmTokens::new(&Key::from_bytes([7; 32]))
    }

    #[test]
    fn a_token_is_good_for_its_call_and_time() {
        let args = json!({"id": 1, "to": {"a": 1, "b": 2}});
        let given = tokens().issue(CALLER, "remove", &args, NOW);
        assert_eq!(given.expires_at, NOW + CONFIRM_TTL_SECS);
        assert!(!format!("{given:?}").contains("mcf1"));
        let check = |caller, tool, args: &Value, now| {
            tokens().check(Some(&given.token), caller, tool, args, now)
        };
        assert_eq!(check(CALLER, "remove", &args, NOW), Ok(CONFIRM_TTL_SECS));
        let turned: Value = serde_json::from_str(r#"{"to":{"b":2,"a":1},"id":1}"#).unwrap();
        assert_eq!(check(CALLER, "remove", &turned, NOW + 599), Ok(1));
        for late in [600, 601, 60_000] {
            let refused = check(CALLER, "remove", &args, NOW + late);
            assert_eq!(refused, Err(ConfirmRefusal::Expired));
        }
        for other in [
            check(
                ConfirmCaller {
                    key: Uuid::nil(),
                    ..CALLER
                },
                "remove",
                &args,
                NOW,
            ),
            check(
                ConfirmCaller {
                    workspace: Uuid::nil(),
                    ..CALLER
                },
                "remove",
                &args,
                NOW,
            ),
            check(CALLER, "rename", &args, NOW),
            check(CALLER, "remove", &json!({"id": 2}), NOW),
        ] {
            assert_eq!(other, Err(ConfirmRefusal::Mismatch));
        }
    }

    #[test]
    fn a_token_has_one_spelling() {
        let args = json!({});
        let good = tokens().issue(CALLER, "remove", &args, NOW).token;
        // The last character of 32 bytes in base64 has two bits that say nothing.
        let mut twin = good.clone();
        let last = twin.pop().unwrap();
        twin.push(char::from_u32(u32::from(last) + 1).unwrap());
        for strange in [
            twin,
            format!("{good}="),
            format!("{good} "),
            good.replacen("mcf1.", "mcf1.0", 1),
            good.replacen("mcf1.1", "mcf1.+", 1),
            good.to_uppercase(),
            "mcf1.".into(),
            "mcf1.18000۰۰۰".into(),
            String::new(),
        ] {
            let refused = tokens().check(Some(&strange), CALLER, "remove", &args, NOW);
            assert_eq!(refused, Err(ConfirmRefusal::Mismatch), "{strange}");
        }
        assert_eq!(
            tokens().check(None, CALLER, "remove", &args, NOW),
            Err(ConfirmRefusal::Missing)
        );
        assert_eq!(format!("{:?}", tokens()), "ConfirmTokens(..)");
    }

    #[test]
    fn every_refusal_has_a_code_of_its_own() {
        let mut codes = ConfirmRefusal::ALL.map(ConfirmRefusal::code).to_vec();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ConfirmRefusal::ALL.len());
        assert_eq!(
            ConfirmRefusal::ALL.map(ConfirmRefusal::status),
            [400, 409, 409, 409]
        );
    }
}
