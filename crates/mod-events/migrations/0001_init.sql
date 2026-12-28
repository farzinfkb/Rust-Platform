-- What happened in the workspaces, kept for a while. Workspaces and subjects belong to other modules, so their ids have
-- no foreign key.

-- The places in the feed.
CREATE SEQUENCE events_seq;

CREATE TABLE events (
    id         uuid PRIMARY KEY,
    scope_id   uuid        NOT NULL,
    kind       text        NOT NULL CHECK (kind ~ '^[a-z][a-z_]*\.[a-z][a-z_]*$' AND octet_length(kind) <= 100),
    public     boolean     NOT NULL,
    subject_id uuid,
    data       jsonb       NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    -- The order of writing: of two changes that follow each other, the second has the larger number.
    written    bigint GENERATED ALWAYS AS IDENTITY,
    -- The place in the feed, given to committed events by whoever reads the feed next. A number from the insert would
    -- not do: of two transactions the one with the smaller number can commit last, behind the back of a reader.
    seq        bigint UNIQUE,
    CHECK (public OR seq IS NULL)
);
CREATE INDEX events_feed ON events (scope_id, seq) WHERE seq IS NOT NULL;
CREATE INDEX events_unplaced ON events (scope_id, written) WHERE seq IS NULL AND public;
-- Also for the deletion of a whole workspace.
CREATE INDEX events_subject ON events (scope_id, subject_id);
CREATE INDEX events_created ON events (created_at);

-- What the last event about something said, so that one that says the same is left out.
CREATE TABLE fingerprints (
    scope_id    uuid        NOT NULL,
    subject_id  uuid        NOT NULL,
    -- Which side of it, such as its status.
    aspect      text        NOT NULL CHECK (octet_length(aspect) BETWEEN 1 AND 100),
    -- SHA-256 of what is compared.
    fingerprint bytea       NOT NULL CHECK (octet_length(fingerprint) = 32),
    set_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, subject_id, aspect)
);
CREATE INDEX fingerprints_set ON fingerprints (set_at);
