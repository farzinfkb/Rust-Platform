-- What services sent, until it is handled. A row stays for a while afterwards, without its content, so that the same event
-- is not handled again.
CREATE TABLE events (
    id          uuid        PRIMARY KEY,
    scope_id    uuid        NOT NULL,
    provider    text        NOT NULL,
    -- For whom it is, by the name that is in the address: a bot, a connected account.
    subject     text        NOT NULL,
    -- The id that the service gave it.
    external_id text        NOT NULL,
    kind        text        NOT NULL,
    -- json and not jsonb, which has no NUL in its texts.
    payload     json,
    state       text        NOT NULL DEFAULT 'waiting' CHECK (state IN ('waiting', 'done', 'failed')),
    attempts    integer     NOT NULL DEFAULT 0,
    next_at     timestamptz NOT NULL DEFAULT now(),
    -- Since when its handler says that it is not ready.
    unready_since timestamptz,
    error       text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, provider, subject, external_id),
    CHECK (state = 'done' OR payload IS NOT NULL)
);
CREATE INDEX events_due ON events (next_at) WHERE state = 'waiting';
CREATE INDEX events_failed ON events (scope_id, id) WHERE state = 'failed';
CREATE INDEX events_created ON events (created_at);
