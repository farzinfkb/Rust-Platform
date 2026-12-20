-- Media library: one row per uploaded object. The object itself lives in S3-compatible storage
-- (Garage); the key is generated here and never derived from the user's file name.
-- Owners are referenced by id only.

CREATE TABLE media (
    id                uuid PRIMARY KEY,
    owner_id          uuid NOT NULL,
    purpose           text NOT NULL
        CHECK (purpose IN ('cms_image', 'catalog_image', 'ticket_attachment', 'training_video', 'avatar')),
    visibility        text NOT NULL CHECK (visibility IN ('public', 'private')),
    -- `<purpose>/<yyyy>/<mm>/<id>.<ext>`
    object_key        text NOT NULL UNIQUE,
    content_type      text NOT NULL,
    -- Display only (sanitized); never used in the object key.
    filename          text NOT NULL,
    -- Declared at upload time; confirmed against the stored object when the upload completes.
    size              bigint NOT NULL CHECK (size > 0),
    status            text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'ready', 'deleted')),
    upload_expires_at timestamptz NOT NULL,
    created_at        timestamptz NOT NULL DEFAULT now(),
    ready_at          timestamptz,
    deleted_at        timestamptz,
    -- NULL when the cleanup job removed an abandoned upload.
    deleted_by        uuid,
    -- Set once the object was removed from storage.
    purged_at         timestamptz
);

CREATE INDEX media_owner_idx ON media (owner_id, created_at DESC);
CREATE INDEX media_status_idx ON media (status, created_at);
CREATE INDEX media_purpose_idx ON media (purpose, created_at DESC);
