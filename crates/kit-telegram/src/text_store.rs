//! Editable texts: DB override (`tg.texts`) or the in-code default, cached for a short TTL.
//!
//! A lookup of a registered key never fails for the database: when the overrides cannot be
//! loaded, the last loaded copy (else the defaults) is served. Overrides are validated on write,
//! with the same rules as the defaults.

use std::{collections::HashMap, fmt, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use kit_db::{Db, Redacted, Uuid};
use sqlx::FromRow;

use crate::core::{
    template::render,
    texts::{Lang, TextDef, TextError, TextKey, TextRegistry},
    types::ParseMode,
};
use crate::stale_cache::StaleCache;

/// Why a text could not be read or changed.
#[derive(thiserror::Error)]
pub enum TextsError {
    /// No text with this key is registered.
    #[error("unknown text key")]
    UnknownKey,
    /// The body breaks a rule of the text.
    #[error(transparent)]
    Invalid(#[from] TextError),
    /// The database failed.
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

/// The database error as [`Redacted`] shows it.
impl fmt::Debug for TextsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey => f.write_str("UnknownKey"),
            Self::Invalid(e) => f.debug_tuple("Invalid").field(e).finish(),
            Self::Db(e) => f.debug_tuple("Db").field(&Redacted(e)).finish(),
        }
    }
}

impl TextsError {
    /// Whether the same call may succeed later: the database or a provider was unreachable.
    /// Exhaustive on purpose: a new variant must decide.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Db(_) => true,
            Self::UnknownKey | Self::Invalid(_) => false,
        }
    }
}

/// A staff override as stored; `lang` is a [`Lang::code`].
#[derive(Clone, PartialEq, FromRow)]
pub struct Override {
    /// The [`TextKey`] it replaces.
    pub key: String,
    /// `fa`, `ar` or `en`.
    pub lang: String,
    /// The text of the staff.
    pub body: String,
    /// Who saved it; `None` when no user was given.
    pub updated_by: Option<Uuid>,
    /// When it was saved last.
    pub updated_at: DateTime<Utc>,
}

crate::core::debug_only! {
    Override { key, lang, updated_by, updated_at }
}

/// Overrides by language, then by key, so that a lookup borrows the key.
type Overrides = HashMap<Lang, HashMap<String, String>>;

struct Inner {
    db: Db,
    registry: TextRegistry,
    cache: StaleCache<Overrides>,
}

/// Editable texts: the registry defaults overlaid with `tg.texts`. Clones share one cache, so an
/// edit made through this instance is visible to the bot at once; other processes see it within the
/// TTL.
#[derive(Clone)]
pub struct Texts(Arc<Inner>);

impl Texts {
    /// With a 30 second cache.
    pub fn new(db: Db, registry: TextRegistry) -> Self {
        Self::with_ttl(db, registry, Duration::from_secs(30))
    }

    /// With another cache lifetime (zero reads the database on every lookup; a lookup that
    /// runs while another one is reading gets the previous copy).
    pub fn with_ttl(db: Db, registry: TextRegistry, ttl: Duration) -> Self {
        Texts(Arc::new(Inner {
            db,
            registry,
            cache: StaleCache::new(ttl),
        }))
    }

    /// The definitions this store serves.
    pub fn registry(&self) -> &TextRegistry {
        &self.0.registry
    }

    async fn overrides(&self) -> Arc<Overrides> {
        let load = async {
            let mut map = Overrides::new();
            for r in self.load().await? {
                if let Some(lang) = Lang::parse(&r.lang) {
                    map.entry(lang).or_default().insert(r.key, r.body);
                }
            }
            Ok::<_, sqlx::Error>(map)
        };
        // Texts must never take the bot down: serve the last copy, else the defaults.
        self.0
            .cache
            .get(load, |e| {
                tracing::warn!(error = %Redacted(&e), "tg: loading text overrides failed");
            })
            .await
    }

    /// Every override of a registered text: at most one for each language of each.
    pub(crate) async fn load(&self) -> Result<Vec<Override>, sqlx::Error> {
        let keys: Vec<&str> = self.0.registry.iter().map(|def| def.key.0).collect();
        sqlx::query_as(
            "SELECT key, lang, body, updated_by, updated_at FROM tg.texts WHERE key = ANY($1)
              ORDER BY key, lang",
        )
        .bind(keys)
        .fetch_all(self.0.db.pool())
        .await
    }

    /// The overrides of one text.
    pub(crate) async fn load_key(&self, key: &str) -> Result<Vec<Override>, sqlx::Error> {
        sqlx::query_as(
            "SELECT key, lang, body, updated_by, updated_at FROM tg.texts WHERE key = $1",
        )
        .bind(key)
        .fetch_all(self.0.db.pool())
        .await
    }

    /// The override if staff set one, else the default.
    pub async fn get(&self, key: TextKey, lang: Lang) -> Result<String, TextsError> {
        let def = self.0.registry.get(key.0).ok_or(TextsError::UnknownKey)?;
        let overrides = self.overrides().await;
        Ok(overrides
            .get(&lang)
            .and_then(|texts| texts.get(key.0))
            .cloned()
            .unwrap_or_else(|| def.default_for(lang).to_owned()))
    }

    /// [`Texts::get`] then fill `{placeholders}` (escaped for `mode`).
    pub async fn render(
        &self,
        key: TextKey,
        lang: Lang,
        vars: &[(&str, &str)],
        mode: Option<ParseMode>,
    ) -> Result<String, TextsError> {
        Ok(render(&self.get(key, lang).await?, vars, mode))
    }

    /// Saves an override after checking placeholders and (for buttons) the label rule.
    pub async fn set(
        &self,
        key: &str,
        lang: Lang,
        body: &str,
        actor: Option<Uuid>,
    ) -> Result<(), TextsError> {
        let def: &TextDef = self.0.registry.get(key).ok_or(TextsError::UnknownKey)?;
        def.validate_body(body)?;
        let mut tx = self.0.db.pool().begin().await?;
        lock_text(&mut tx, key, lang).await?;
        let old: Option<String> =
            sqlx::query_scalar("SELECT body FROM tg.texts WHERE key = $1 AND lang = $2")
                .bind(key)
                .bind(lang.code())
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(old) = old.filter(|o| o != body) {
            keep_label(&mut tx, def, &old).await?;
        }
        sqlx::query(
            "INSERT INTO tg.texts (key, lang, body, updated_by) VALUES ($1, $2, $3, $4)
             ON CONFLICT (key, lang) DO UPDATE
                SET body = $3, updated_by = $4, updated_at = now()",
        )
        .bind(key)
        .bind(lang.code())
        .bind(body)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.0.cache.invalidate();
        Ok(())
    }

    /// Removes the override (back to the default); false when there was none.
    pub async fn reset(&self, key: &str, lang: Lang) -> Result<bool, TextsError> {
        let def = self.0.registry.get(key).ok_or(TextsError::UnknownKey)?;
        let mut tx = self.0.db.pool().begin().await?;
        lock_text(&mut tx, key, lang).await?;
        let old: Option<String> =
            sqlx::query_scalar("DELETE FROM tg.texts WHERE key = $1 AND lang = $2 RETURNING body")
                .bind(key)
                .bind(lang.code())
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(old) = &old {
            keep_label(&mut tx, def, old).await?;
        }
        tx.commit().await?;
        self.0.cache.invalidate();
        Ok(old.is_some())
    }

    /// The key of the button that carried this label before staff replaced it (the last one, when
    /// several did). Defaults are not stored: compare those with [`TextDef::default_for`].
    pub async fn old_label(&self, label: &str) -> Result<Option<String>, TextsError> {
        Ok(
            sqlx::query_scalar("SELECT key FROM tg.old_labels WHERE label = $1")
                .bind(label.trim())
                .fetch_optional(self.0.db.pool())
                .await?,
        )
    }
}

/// One change of a text at a time, until the commit, also when it has no row to lock: each change keeps the
/// label it replaces. Every writer takes this lock first, so none waits for another in the opposite order.
async fn lock_text(
    conn: &mut sqlx::PgConnection,
    key: &str,
    lang: Lang,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('tg.texts:' || $1 || ':' || $2, 0))",
    )
    .bind(key)
    .bind(lang.code())
    .execute(conn)
    .await?;
    Ok(())
}

/// Remembers a replaced button label; other texts are not kept.
async fn keep_label(
    conn: &mut sqlx::PgConnection,
    def: &TextDef,
    old: &str,
) -> Result<(), sqlx::Error> {
    if def.label.is_none() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO tg.old_labels (label, key) VALUES ($1, $2)
         ON CONFLICT (label) DO UPDATE SET key = $2, replaced_at = now()",
    )
    .bind(old.trim())
    .bind(def.key.0)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
