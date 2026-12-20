-- Image variants (SEO-14, decisions §83): AVIF and WebP renditions of public images, made by a
-- job after the upload completes. The original is never touched.
ALTER TABLE media
    ADD COLUMN width          integer CHECK (width > 0),
    ADD COLUMN height         integer CHECK (height > 0),
    -- NULL: not looked at yet. done: renditions stored (maybe none worth keeping). skipped: not a
    -- type or purpose that gets renditions. failed: the bytes are not a decodable image, or too big.
    ADD COLUMN variants_state text CHECK (variants_state IN ('done', 'skipped', 'failed'));

CREATE TABLE variants (
    media_id   uuid        NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    format     text        NOT NULL CHECK (format IN ('avif', 'webp')),
    width      integer     NOT NULL CHECK (width > 0),
    height     integer     NOT NULL CHECK (height > 0),
    -- `<original key without extension>_<width>w.<format>`, in the same (public) bucket.
    object_key text        NOT NULL UNIQUE,
    size       bigint      NOT NULL CHECK (size > 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (media_id, format, width)
);

CREATE INDEX media_variants_todo_idx ON media (ready_at)
    WHERE status = 'ready' AND visibility = 'public' AND variants_state IS NULL;
