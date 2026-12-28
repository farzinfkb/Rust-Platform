//! Looks for contacts that may be one person: when one changes, when somebody writes a number or an address, and now
//! and then for everyone.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use kit_db::Uuid;
use kit_jobs::{Job, JobError, Worker, enqueue_many};
use kit_tenant::ScopeId;
use ports::contacts::ContactMessage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use crate::contact::Contact;
use crate::core::{
    Mentions, Reason, Strength, email_key, mentions_in, name_key, name_key_is_specific,
    phone_digits,
};
use crate::suggestions::{Suggested, add_reasons};
use crate::{ContactError, Contacts};

/// The kind of the job that looks for contacts that may be the same person.
pub const MATCH_JOB: &str = "contacts.match";
/// How long a run waits for more changes.
const DELAY: Duration = Duration::from_secs(3);
/// For how long every message of somebody new leads to a run.
const NEW_FOR: TimeDelta = TimeDelta::minutes(15);
/// Most contacts that one signal finds.
const MAX_FOUND: i64 = 10;
/// Most suggestions of one run.
const MAX_PAIRS: usize = 20;
/// Most numbers of its own for which others are looked for.
const MAX_NUMBERS: usize = 10;
/// How many contacts can share a name that still says something.
const MAX_SAME_NAME: usize = 5;
/// Contacts of one step of the sweep.
const SWEEP: i64 = 200;

#[derive(Serialize, Deserialize)]
struct Run {
    scope: Uuid,
    contact: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<Uuid>,
}

pub(crate) fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

/// While a run waits, another change joins it. A change during a run leads to one more.
fn job(scope: ScopeId, contact: Uuid, message: Option<Uuid>) -> Job {
    let key = message.map_or_else(
        || format!("{MATCH_JOB}:c:{contact}"),
        |message| format!("{MATCH_JOB}:m:{message}"),
    );
    let mut payload = json!({"scope": scope.as_uuid(), "contact": contact});
    if let Some(message) = message {
        payload["message"] = json!(message);
    }
    Job::new(MATCH_JOB, payload)
        .coalesce(key)
        .delay(DELAY)
        .max_attempts(3)
}

/// Reasons by the other contact.
#[derive(Default)]
struct Findings(BTreeMap<Uuid, Vec<(Reason, Strength)>>);

impl Findings {
    fn add(&mut self, others: Vec<Uuid>, reason: &Reason, strength: Strength) {
        for other in others {
            let reasons = self.0.entry(other).or_default();
            reasons.push((reason.clone(), strength));
        }
    }

    /// The strongest first, at most as many as one run suggests.
    fn strongest(self) -> Vec<(Uuid, Vec<(Reason, Strength)>)> {
        let mut found: Vec<_> = self.0.into_iter().collect();
        found.sort_by_key(|(_, reasons)| {
            std::cmp::Reverse(reasons.iter().map(|(_, strength)| *strength).max())
        });
        found.truncate(MAX_PAIRS);
        found
    }
}

impl Contacts {
    /// Asks for a run about each of these contacts. A method that changes something that [`run_match`](Self::run_match)
    /// compares does this itself; it is for changes that the application makes on its own.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn match_later(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contacts: &[Uuid],
    ) -> Result<(), ContactError> {
        let jobs: Vec<Job> = contacts.iter().map(|id| job(scope, *id, None)).collect();
        enqueue_many(conn, &jobs).await?;
        Ok(())
    }

    /// Asks for a run after a contact wrote a message, if it can lead to something: it has a number, an address or their
    /// own contact card, or they are new. Call it in the transaction that stores the message.
    ///
    /// # Errors
    ///
    /// Errors of the channels and of the database.
    pub async fn after_message(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<(), ContactError> {
        let Some(found) = self.message(conn, scope, message).await? else {
            return Ok(());
        };
        let speaks = !found.own_phones.is_empty() || !mentions_of(&found).is_empty();
        let is_new = |since: DateTime<Utc>| now() - since < NEW_FOR;
        if speaks {
            let job = job(scope, found.contact, Some(message));
            enqueue_many(conn, &[job]).await?;
        } else if found.identity_since.is_some_and(is_new) {
            self.match_later(conn, scope, &[found.contact]).await?;
        }
        Ok(())
    }

    async fn message(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<Option<ContactMessage>, ContactError> {
        match &self.channels {
            Some(channels) => Ok(channels.message(conn, scope, message).await?),
            None => Ok(None),
        }
    }

    /// Asks for runs about the next contacts of all workspaces, 200 at most, in the order of their ids. Returns the last
    /// one, for the next step, or `None` when there are no more. It finds what no change led to, such as contacts that
    /// were imported.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn match_sweep(
        &self,
        conn: &mut PgConnection,
        after: Option<Uuid>,
    ) -> Result<Option<Uuid>, ContactError> {
        let next: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id, scope_id FROM contacts.contacts WHERE id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after.unwrap_or(Uuid::nil()))
        .bind(SWEEP)
        .fetch_all(&mut *conn)
        .await?;
        let jobs: Vec<Job> = next
            .iter()
            .map(|(id, scope)| job(ScopeId::from_uuid(*scope), *id, None))
            .collect();
        enqueue_many(conn, &jobs).await?;
        Ok(next.last().map(|(id, _)| *id))
    }

    /// Does the job [`MATCH_JOB`] on this worker, for an application that has nothing to say about new suggestions. One
    /// that has registers a handler of its own, which calls [`run_match`](Self::run_match).
    #[must_use]
    pub fn register(&self, worker: Worker) -> Worker {
        let contacts = self.clone();
        worker.register(MATCH_JOB, move |ctx, payload| {
            let contacts = contacts.clone();
            async move {
                contacts.run_match(&ctx.pool, payload).await?;
                Ok(())
            }
        })
    }

    /// Looks for contacts that may be the same person as one, and stores suggestions. Returns those that are new or have
    /// changed. A contact that is gone or protected leads to nothing.
    ///
    /// | Reason | Strength | |
    /// |---|---|---|
    /// | `same_phone` | strong | their number is that of the other, or its id on a channel with numbers |
    /// | `same_email` | strong | their address is that of the other |
    /// | `shared_contact` | strong | they sent their own contact card, and the other has its number |
    /// | `mentioned` | medium | they wrote the number or the address of the other |
    /// | `same_name` | weak | two words or more, and at most five contacts have the name |
    ///
    /// # Errors
    ///
    /// A payload that is not of this job, errors of the channels and of the database.
    pub async fn run_match(
        &self,
        pool: &PgPool,
        payload: Value,
    ) -> Result<Vec<Suggested>, JobError> {
        let run: Run = serde_json::from_value(payload)
            .map_err(|_| JobError::fatal("not a payload of contacts.match"))?;
        let scope = ScopeId::from_uuid(run.scope);
        let found = {
            let mut conn = pool.acquire().await?;
            self.find(&mut conn, scope, &run).await?
        };
        let mut changed = Vec::new();
        // A transaction for each, so none holds the locks of all these contacts.
        for (other, reasons) in found {
            let mut tx = pool.begin().await?;
            match add_reasons(&mut tx, scope, (run.contact, other), &reasons).await {
                Ok(suggested) => {
                    tx.commit().await?;
                    if suggested.outcome.is_some() {
                        changed.push(suggested);
                    }
                }
                // One of them was merged away meanwhile.
                Err(ContactError::ContactNotFound) => tx.rollback().await?,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(changed)
    }

    async fn find(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        run: &Run,
    ) -> Result<Vec<(Uuid, Vec<(Reason, Strength)>)>, ContactError> {
        let contact = self.get_many(conn, scope, &[run.contact]).await?.pop();
        let Some(contact) = contact.filter(|contact| contact.protected_code.is_none()) else {
            return Ok(Vec::new());
        };
        let at = now();
        let mut found = Findings::default();
        let mut own: BTreeSet<String> = self
            .identities(conn, scope, contact.id)
            .await?
            .iter()
            .filter_map(|identity| phone_digits(identity.phone.as_deref()?))
            .take(MAX_NUMBERS)
            .collect();
        own.extend(contact.phone.as_deref().and_then(phone_digits));
        for digits in &own {
            let others = self.with_number(conn, scope, digits, contact.id).await?;
            let reason = Reason::new("same_phone", at).value(digits);
            found.add(others, &reason, Strength::Strong);
        }
        let own_email = contact.email.as_deref().and_then(email_key);
        if let Some(key) = &own_email {
            let others = with_email(conn, scope, key, contact.id).await?;
            let reason = Reason::new("same_email", at).value(key);
            found.add(others, &reason, Strength::Strong);
        }
        if let Some(key) = name_key(&contact.display_name).filter(|key| name_key_is_specific(key)) {
            let others = with_name(conn, scope, &key, &contact).await?;
            let reason = Reason::new("same_name", at).value(key);
            found.add(others, &reason, Strength::Weak);
        }
        if let Some(message) = run.message {
            let message = self.message(conn, scope, message).await?;
            // Its conversation may belong to somebody else by now.
            if let Some(message) = message.filter(|message| message.contact == contact.id) {
                self.find_in(
                    conn,
                    scope,
                    &message,
                    (&own, own_email.as_deref()),
                    &mut found,
                )
                .await?;
            }
        }
        let others: Vec<Uuid> = found.0.keys().copied().collect();
        let open: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM contacts.contacts WHERE id = ANY ($1) AND scope_id = $2 AND protected_code IS NULL",
        )
        .bind(others)
        .bind(scope.as_uuid())
        .fetch_all(conn)
        .await?;
        found.0.retain(|other, _| open.contains(other));
        Ok(found.strongest())
    }

    /// What a message says about who wrote it. Their own number and address say nothing.
    async fn find_in(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: &ContactMessage,
        (own, own_email): (&BTreeSet<String>, Option<&str>),
        found: &mut Findings,
    ) -> Result<(), ContactError> {
        let reason = |kind: &str, value: &str| {
            let mut reason = Reason::new(kind, now()).value(value);
            reason.message_id = Some(message.id);
            reason.conversation_id = Some(message.conversation);
            reason
        };
        let cards = message.own_phones.iter().take(MAX_NUMBERS);
        let cards: BTreeSet<String> = cards.filter_map(|phone| phone_digits(phone)).collect();
        for digits in cards.difference(own) {
            let others = self
                .with_number(conn, scope, digits, message.contact)
                .await?;
            found.add(others, &reason("shared_contact", digits), Strength::Strong);
        }
        let Mentions { phones, emails } = mentions_of(message);
        for digits in phones.difference(own) {
            let others = self
                .with_number(conn, scope, digits, message.contact)
                .await?;
            found.add(others, &reason("mentioned", digits), Strength::Medium);
        }
        for key in emails.iter().filter(|key| Some(key.as_str()) != own_email) {
            let others = with_email(conn, scope, key, message.contact).await?;
            found.add(others, &reason("mentioned", key), Strength::Medium);
        }
        Ok(())
    }

    /// Other contacts with this number, as their phone or as an identity.
    async fn with_number(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        digits: &str,
        except: Uuid,
    ) -> Result<Vec<Uuid>, ContactError> {
        let mut found: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM contacts.contacts WHERE scope_id = $1 AND phone_digits = $2 AND id <> $3
              ORDER BY created_at LIMIT $4",
        )
        .bind(scope.as_uuid())
        .bind(digits)
        .bind(except)
        .bind(MAX_FOUND)
        .fetch_all(&mut *conn)
        .await?;
        if let Some(channels) = &self.channels {
            let by_identity = channels.with_number(conn, scope, digits, except, MAX_FOUND);
            let by_identity = by_identity.await?;
            found.extend(by_identity);
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }
}

fn mentions_of(message: &ContactMessage) -> Mentions {
    message.text.as_deref().map(mentions_in).unwrap_or_default()
}

async fn with_email(
    conn: &mut PgConnection,
    scope: ScopeId,
    key: &str,
    except: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM contacts.contacts WHERE scope_id = $1 AND email_key = $2 AND id <> $3 LIMIT $4",
    )
    .bind(scope.as_uuid())
    .bind(key)
    .bind(except)
    .bind(MAX_FOUND)
    .fetch_all(conn)
    .await
}

/// Others with this name, unless so many have it that it says nothing.
async fn with_name(
    conn: &mut PgConnection,
    scope: ScopeId,
    key: &str,
    contact: &Contact,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut named: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM contacts.contacts WHERE scope_id = $1 AND name_key = $2 LIMIT $3",
    )
    .bind(scope.as_uuid())
    .bind(key)
    .bind(i64::try_from(MAX_SAME_NAME + 1).unwrap_or(i64::MAX))
    .fetch_all(conn)
    .await?;
    if named.len() > MAX_SAME_NAME {
        return Ok(Vec::new());
    }
    named.retain(|id| *id != contact.id);
    Ok(named)
}
