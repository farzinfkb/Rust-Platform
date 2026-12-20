-- Message template overrides. The code owns the defaults (texts per event, channel and locale);
-- a row here replaces the default at render time while `enabled`. Deleting the row restores the
-- default. Templates contain placeholders only (`{{name}}` from a per-event allow-list), never
-- secrets.

CREATE TABLE templates (
    event      text NOT NULL CHECK (char_length(event) BETWEEN 1 AND 64),
    channel    text NOT NULL CHECK (channel IN ('email', 'telegram')),
    locale     text NOT NULL CHECK (locale IN ('fa', 'en', 'ar')),
    -- E-mail only; one line.
    subject    text CHECK (subject IS NULL OR char_length(subject) <= 200),
    body       text NOT NULL CHECK (char_length(body) BETWEEN 1 AND 5000),
    enabled    boolean NOT NULL DEFAULT true,
    -- Strictly increasing per key even across delete and re-create (see `audit.version`).
    version    int NOT NULL CHECK (version >= 1),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    updated_by uuid NOT NULL,
    PRIMARY KEY (event, channel, locale)
);

-- Every create, update and delete with the full before/after documents.
CREATE TABLE audit (
    id        uuid PRIMARY KEY,
    event     text NOT NULL,
    channel   text NOT NULL,
    locale    text NOT NULL,
    action    text NOT NULL CHECK (action IN ('create', 'update', 'delete')),
    actor_id  uuid NOT NULL,
    -- {subject, body, enabled}; NULL before a create and after a delete.
    before    jsonb,
    after     jsonb,
    -- Version of the template after the change (of the removed row for a delete).
    version   int NOT NULL,
    at        timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX audit_at_idx ON audit (at DESC, id DESC);
CREATE INDEX audit_key_idx ON audit (event, channel, locale, at DESC, id DESC);
