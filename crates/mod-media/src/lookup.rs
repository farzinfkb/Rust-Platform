//! [`ports::media::MediaLookupPort`]: lets other modules attach their caller's finished uploads.

use std::collections::HashMap;
use std::marker::PhantomData;

use async_trait::async_trait;
use ports::media::{MediaLookupPort, PublicMedia, PublicMediaVariant};
use ports::{PgConnection, PortError, Uuid};

use crate::MediaPurpose;
use crate::config::MediaConfig;

/// Reads `media.media` and, for the renditions, `media.variants`; only `retire_owned` writes (it
/// deletes the row and queues the purge). Works whether or not a store is configured (without one
/// no file ever becomes `ready`, so nothing is attachable). [`MediaLookup::with_config`] adds the
/// public base URL; without it the methods that answer public URLs return empty maps.
pub struct MediaLookup<P> {
    config: Option<MediaConfig>,
    purposes: PhantomData<fn() -> P>,
}

impl<P> std::fmt::Debug for MediaLookup<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaLookup")
            .field("config", &self.config)
            .finish()
    }
}

impl<P> Clone for MediaLookup<P> {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            purposes: PhantomData,
        }
    }
}

impl<P> Default for MediaLookup<P> {
    fn default() -> Self {
        Self {
            config: None,
            purposes: PhantomData,
        }
    }
}

impl<P> MediaLookup<P> {
    /// A lookup without storage configuration: the methods that answer public URLs return empty
    /// maps.
    pub fn new() -> Self {
        Self::default()
    }

    /// Lets the methods that answer public URLs build them from the storage configuration.
    #[must_use]
    pub fn with_config(mut self, config: MediaConfig) -> Self {
        self.config = Some(config);
        self
    }
}

#[async_trait]
impl<P: MediaPurpose> MediaLookupPort for MediaLookup<P> {
    async fn attachable(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        purpose: &str,
        ids: &[Uuid],
    ) -> Result<Vec<Uuid>, PortError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_scalar(
            // Locked, so that `Media::delete_unused` waits for the record that is about to be written.
            "SELECT id FROM media.media
             WHERE id = ANY($1) AND owner_id = $2 AND purpose = $3 AND status = 'ready'
             ORDER BY id FOR SHARE",
        )
        .bind(ids)
        .bind(owner)
        .bind(purpose)
        .fetch_all(&mut *conn)
        .await
        .map_err(PortError::from)
    }

    async fn ready_of_purpose(
        &self,
        conn: &mut PgConnection,
        purpose: &str,
        id: Uuid,
    ) -> Result<bool, PortError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media.media
             WHERE id = $1 AND purpose = $2 AND status = 'ready')",
        )
        .bind(id)
        .bind(purpose)
        .fetch_one(&mut *conn)
        .await
        .map_err(PortError::from)
    }

    async fn retire_owned(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        purpose: &str,
        id: Uuid,
    ) -> Result<bool, PortError> {
        let mine: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media.media
             WHERE id = $1 AND owner_id = $2 AND purpose = $3 AND status <> 'deleted'
             FOR UPDATE",
        )
        .bind(id)
        .bind(owner)
        .bind(purpose)
        .fetch_optional(&mut *conn)
        .await
        .map_err(PortError::from)?;
        if mine.is_none() {
            return Ok(false);
        }
        crate::core::retire(conn, id, None)
            .await
            .map_err(PortError::from)
    }

    async fn public_urls(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, PortError> {
        let Some(config) = &self.config else {
            return Ok(HashMap::new());
        };
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, object_key FROM media.media
             WHERE id = ANY($1) AND status = 'ready' AND visibility = 'public'",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(PortError::from)?;
        Ok(rows
            .into_iter()
            .map(|(id, key)| (id, config.public_url(&key)))
            .collect())
    }

    async fn public_media(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, PublicMedia>, PortError> {
        let Some(config) = &self.config else {
            return Ok(HashMap::new());
        };
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(Uuid, String, String, Option<i32>, Option<i32>)> = sqlx::query_as(
            "SELECT id, object_key, content_type, width, height FROM media.media
             WHERE id = ANY($1) AND status = 'ready' AND visibility = 'public'",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(PortError::from)?;
        // The pixel size is known once the variant job decoded the image.
        Ok(rows
            .into_iter()
            .map(|(id, key, ct, w, h)| {
                (
                    id,
                    PublicMedia {
                        url: config.public_url(&key),
                        content_type: Some(ct),
                        width: w.and_then(|w| u32::try_from(w).ok()),
                        height: h.and_then(|h| u32::try_from(h).ok()),
                        variants: Vec::new(),
                    },
                )
            })
            .collect())
    }

    async fn public_media_by_urls(
        &self,
        conn: &mut PgConnection,
        urls: &[String],
    ) -> Result<HashMap<String, (Uuid, PublicMedia)>, PortError> {
        let Some(config) = &self.config else {
            return Ok(HashMap::new());
        };
        // `<public base>/<object key>` exactly; anything else (external, legacy, with a query or
        // fragment) is not ours.
        let prefix = config.public_url("");
        let mut by_key: HashMap<&str, Vec<&String>> = HashMap::new();
        for url in urls {
            if let Some(key) = url.strip_prefix(&prefix)
                && !key.is_empty()
                && !key.contains(['?', '#'])
            {
                by_key.entry(key).or_default().push(url);
            }
        }
        if by_key.is_empty() {
            return Ok(HashMap::new());
        }
        let keys: Vec<&str> = by_key.keys().copied().collect();
        // Site content only, like `GET /public/media/{id}`: an avatar URL pasted into a product
        // gets no size or id here.
        let site: Vec<&str> = P::all()
            .iter()
            .filter(|p| p.is_site_asset())
            .map(|p| p.as_str())
            .collect();
        let rows: Vec<(Uuid, String, String, Option<i32>, Option<i32>)> = sqlx::query_as(
            "SELECT id, object_key, content_type, width, height FROM media.media
             WHERE object_key = ANY($1) AND status = 'ready' AND visibility = 'public'
               AND purpose = ANY($2)",
        )
        .bind(&keys)
        .bind(&site)
        .fetch_all(&mut *conn)
        .await
        .map_err(PortError::from)?;
        let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
        let mut variants = crate::variants::load(conn, config, &ids)
            .await
            .map_err(PortError::from)?;
        let mut out = HashMap::new();
        for (id, key, ct, w, h) in rows {
            let variants: Vec<PublicMediaVariant> = variants
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .map(|v| PublicMediaVariant {
                    format: v.format.as_str().to_owned(),
                    content_type: v.content_type,
                    width: v.width,
                    height: v.height,
                    size: v.size,
                    url: v.url,
                })
                .collect();
            let media = PublicMedia {
                url: config.public_url(&key),
                content_type: Some(ct),
                width: w.and_then(|w| u32::try_from(w).ok()),
                height: h.and_then(|h| u32::try_from(h).ok()),
                variants,
            };
            for url in by_key.get(key.as_str()).into_iter().flatten() {
                out.insert((*url).clone(), (id, media.clone()));
            }
        }
        Ok(out)
    }
}
