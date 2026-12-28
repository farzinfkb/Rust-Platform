-- Webhooks that a workspace set up, what they are told, and how that went. Workspaces and people belong to other
-- modules, so their ids have no foreign key.

CREATE TABLE endpoints (
    id              uuid PRIMARY KEY,
    scope_id        uuid        NOT NULL,
    url             text        NOT NULL CHECK (octet_length(url) <= 2048),
    description     text        NOT NULL DEFAULT '',
    kinds           text[]      NOT NULL CHECK (cardinality(kinds) > 0),
    scheme          text        NOT NULL CHECK (scheme IN ('standard', 'timestamped')),
    -- Sealed by the application's vault for this endpoint.
    secret          bytea       NOT NULL,
    previous_secret bytea,
    previous_until  timestamptz,
    -- Why nothing is sent there: somebody of the team, too many failures, or the receiver is gone.
    off_reason      text        CHECK (off_reason IN ('person', 'failing', 'gone')),
    -- Since when no delivery worked.
    failing_since   timestamptz,
    -- Failed attempts since then that tell about the whole receiver, and until when nothing is sent because of them.
    failures        integer     NOT NULL DEFAULT 0,
    paused_until    timestamptz,
    -- Whether the last answer took long.
    slow            boolean     NOT NULL DEFAULT false,
    -- Moves on when the endpoint is switched off: what waits from before is not sent any more.
    generation      integer     NOT NULL DEFAULT 0,
    -- Since when it is on: it hears nothing of what was before.
    on_since        timestamptz NOT NULL DEFAULT clock_timestamp(),
    created_by      uuid,
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CHECK ((previous_secret IS NULL) = (previous_until IS NULL))
);
CREATE INDEX endpoints_scope ON endpoints (scope_id, id);
CREATE INDEX endpoints_previous ON endpoints (previous_until) WHERE previous_until IS NOT NULL;
CREATE INDEX endpoints_created_by ON endpoints (created_by) WHERE created_by IS NOT NULL;

-- One event, once for all endpoints that hear of it. The id is that of the event.
CREATE TABLE messages (
    id         uuid PRIMARY KEY,
    scope_id   uuid        NOT NULL,
    kind       text        NOT NULL,
    subject_id uuid,
    -- The very bytes that are signed and sent, so that every attempt sends the same.
    body       text        NOT NULL,
    -- Not that of the transaction, which can be older than an endpoint that it found.
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    -- When its deliveries were made.
    fanned_out_at timestamptz
);
CREATE INDEX messages_scope ON messages (scope_id);
CREATE INDEX messages_subject ON messages (scope_id, subject_id) WHERE subject_id IS NOT NULL;
CREATE INDEX messages_created ON messages (created_at);
CREATE INDEX messages_waiting ON messages (created_at) WHERE fanned_out_at IS NULL;

CREATE TABLE deliveries (
    id          uuid PRIMARY KEY,
    -- No foreign key: the log of an endpoint can be long, so a job deletes it after the endpoint.
    endpoint_id uuid        NOT NULL,
    message_id  uuid        NOT NULL REFERENCES messages ON DELETE CASCADE,
    status      text        NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'delivered', 'dead')),
    -- That of the endpoint when somebody last wanted this to be sent.
    generation  integer     NOT NULL DEFAULT 0,
    attempts    integer     NOT NULL DEFAULT 0,
    -- The next attempt. An attempt that runs has moved it on already, so one that dies is made again.
    next_at     timestamptz NOT NULL DEFAULT now(),
    -- How the last attempt went.
    http_status integer,
    error       text,
    response    text,
    duration_ms integer,
    finished_at timestamptz,
    UNIQUE (message_id, endpoint_id)
);
CREATE INDEX deliveries_log ON deliveries (endpoint_id, id);
CREATE INDEX deliveries_status ON deliveries (endpoint_id, status, id);
CREATE INDEX deliveries_due ON deliveries (endpoint_id, generation, next_at, id) WHERE status = 'pending';

-- For `kit_db::ratelimit`.
CREATE TABLE rate_limits (
    key          text PRIMARY KEY,
    window_start timestamptz NOT NULL,
    count        integer     NOT NULL
);
CREATE INDEX rate_limits_window ON rate_limits (window_start);
