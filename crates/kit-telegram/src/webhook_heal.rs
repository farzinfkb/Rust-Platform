//! Sets a webhook again that Telegram has lost or keeps with an old list of updates.
//!
//! A webhook keeps the list it was set with, so a bot from before a new kind of update never gets that kind.
//! Telegram does not tell the secret of a webhook, so setting one again needs a new secret, and the host must
//! know it before Telegram uses it.

use crate::client::{BotClient, TelegramError};
use kit_egress::Secret;
use std::time::Duration;

/// How long one call may take. Three of them, the most there are, end well within the five minutes of
/// [`WebhookSecretStore::replace`].
const CALL_TIME: Duration = Duration::from_secs(15);

/// Where a host keeps the secret of one bot's webhook, for [`heal_webhook`].
///
/// Whatever checks the deliveries must use the stored secret from then on: read it from here for each one
/// ([`Webhook::handle_verified`](crate::Webhook::handle_verified)), or hand it to
/// [`Webhook::set_secret`](crate::Webhook::set_secret) in both methods when there is one process.
pub trait WebhookSecretStore: Send + Sync {
    /// Why the store failed.
    type Error: Send;

    /// Stores `secret` as the one deliveries must carry from now on, committed when this returns. Deliveries
    /// with the old one are refused meanwhile, and Telegram repeats them.
    ///
    /// `false` stores nothing and leaves the bot to the next round: somebody else is changing it, it was changed
    /// since the host read its token, or so recently that a `setWebhook` of that change may still be on
    /// its way (five minutes are enough). Without this check two secrets can cross, and the bot stays deaf.
    /// Whatever else in the host sets this webhook keeps to the same rule.
    fn replace(&self, secret: &Secret) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Puts the secret from before [`replace`](Self::replace) back, because Telegram did not take `refused`. Only
    /// if `refused` is still the stored one, in one step: another may have been set meanwhile, which stays.
    fn restore(&self, refused: &Secret) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// How a round of [`heal_webhook`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HealOutcome {
    /// It was as it should be.
    Fine,
    /// It is set again, with a new secret.
    Healed,
    /// It leads to another address. Left alone: another program holds the token, such as a copy of the host, and
    /// the two would take it from each other in every round.
    Elsewhere,
    /// The store did not allow a change now.
    Busy,
}

/// Why a webhook could not be healed. The next round starts over.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum HealError<E> {
    /// Telegram refused or did not answer. `Unauthorized` means that the token is no longer valid.
    #[error("telegram: {0}")]
    Telegram(TelegramError),
    /// The store failed.
    #[error("the webhook secret could not be stored")]
    Store(E),
}

/// Without the error of the store, which may quote what is stored.
impl<E> std::fmt::Debug for HealError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Telegram(e) => f.debug_tuple("Telegram").field(e).finish(),
            Self::Store(_) => f.write_str("Store(..)"),
        }
    }
}

/// 32 random bytes as hex, which is in the alphabet Telegram allows.
fn new_secret() -> Option<Secret> {
    use std::fmt::Write;
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let mut text = String::with_capacity(64);
    for b in bytes {
        let _ = write!(text, "{b:02x}");
    }
    Some(Secret::new(text))
}

/// Compares the webhook of the bot with `url` and `updates`, and sets it again if it is missing or asks for other
/// updates. Run it now and then, such as every hour; nearly always it is one call that finds nothing to do.
///
/// A name in `updates` that Telegram does not know is left out by it, so that every round would set the webhook
/// again. A call takes at most 15 seconds, and a 429 is not waited out, whatever `client` is set to.
///
/// Run this to its end: dropped half-way it may leave a secret that Telegram does not know, which the
/// next round repairs.
///
/// # Errors
///
/// [`HealError::Telegram`] after a refusal, with the old secret put back, or after two tries without an answer. Then
/// the new secret stays, because Telegram may have taken it; if it has not, the next round finds the webhook
/// as it was.
pub async fn heal_webhook<S: WebhookSecretStore>(
    client: &BotClient,
    url: &str,
    updates: &[&str],
    store: &S,
) -> Result<HealOutcome, HealError<S::Error>> {
    let client = &client
        .clone()
        .with_timeout(CALL_TIME)
        .with_max_retry_wait(Duration::ZERO);
    let info = client
        .get_webhook_info()
        .await
        .map_err(HealError::Telegram)?;
    if !info.url.is_empty() && info.url != url {
        return Ok(HealOutcome::Elsewhere);
    }
    if info.url == url && info.asks_for(updates) {
        return Ok(HealOutcome::Fine);
    }
    // Without randomness nothing was sent and nothing changed.
    let secret = new_secret().ok_or(HealError::Telegram(TelegramError::NotSent))?;
    if !store.replace(&secret).await.map_err(HealError::Store)? {
        return Ok(HealOutcome::Busy);
    }
    let Err(first) = client.set_webhook(url, &secret, updates).await else {
        return Ok(HealOutcome::Healed);
    };
    let mut may_be_set = first.may_have_arrived();
    let mut error = first;
    // Setting the same webhook twice is harmless.
    if may_be_set || error == TelegramError::NotSent {
        match client.set_webhook(url, &secret, updates).await {
            Ok(()) => return Ok(HealOutcome::Healed),
            Err(second) => {
                may_be_set |= second.may_have_arrived();
                error = second;
            }
        }
    }
    if !may_be_set {
        store.restore(&secret).await.map_err(HealError::Store)?;
    }
    Err(HealError::Telegram(error))
}
