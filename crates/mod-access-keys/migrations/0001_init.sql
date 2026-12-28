-- Keys with which programs work in a workspace, and what they did. Workspaces and people belong to other modules, so
-- their ids have no foreign key.
CREATE TABLE keys (
    id           uuid PRIMARY KEY,
    workspace_id uuid        NOT NULL,
    -- Whose rights the key borrows. It works while they may do what it does.
    created_by   uuid        NOT NULL,
    name         text        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60),
    -- The two parts of the token that people may see, to tell their keys apart.
    prefix       text        NOT NULL CHECK (prefix ~ '^[0-9a-f]{8}$'),
    last4        text        NOT NULL CHECK (char_length(last4) = 4),
    -- SHA-256 of the token. The token itself is stored nowhere.
    token_hash   bytea       NOT NULL UNIQUE CHECK (octet_length(token_hash) = 32),
    permissions  text[]      NOT NULL CHECK (cardinality(permissions) > 0),
    surfaces     text[]      NOT NULL CHECK (cardinality(surfaces) > 0 AND surfaces <@ ARRAY['api', 'mcp']),
    expires_at   timestamptz NOT NULL,
    revoked_at   timestamptz,
    -- NULL when it ended because its creator left.
    revoked_by   uuid,
    -- Their account was deleted: from then on no address is kept of who tries the key.
    creator_gone boolean     NOT NULL DEFAULT false,
    last_used_at timestamptz,
    last_used_ip text CHECK (char_length(last_used_ip) <= 64),
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX keys_workspace ON keys (workspace_id, id DESC);
CREATE INDEX keys_creator ON keys (created_by, id DESC);
-- When a key stopped working for good: housekeeping looks for the old ones.
CREATE INDEX keys_ended ON keys (LEAST(revoked_at, expires_at));

-- One line per call with a key. Deleted after some months, unlike an audit trail.
CREATE TABLE calls (
    id           uuid PRIMARY KEY,
    workspace_id uuid        NOT NULL,
    key_id       uuid        NOT NULL REFERENCES keys (id),
    actor_id     uuid        NOT NULL,
    surface      text        NOT NULL CHECK (surface IN ('api', 'mcp')),
    action       text        NOT NULL CHECK (char_length(action) BETWEEN 1 AND 200),
    outcome      text        NOT NULL
        CHECK (outcome IN ('ok', 'preview', 'error', 'denied', 'rate_limited', 'auth_failed')),
    error_code   text CHECK (char_length(error_code) <= 100),
    status       smallint,
    args         jsonb,
    before       jsonb,
    target_id    text CHECK (char_length(target_id) <= 200),
    duration_ms  integer     NOT NULL,
    ip           text CHECK (char_length(ip) <= 64),
    at           timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX calls_key ON calls (key_id, id DESC);
CREATE INDEX calls_target ON calls (workspace_id, target_id) WHERE target_id IS NOT NULL;
CREATE INDEX calls_at ON calls (at DESC, id DESC);
CREATE INDEX calls_actor ON calls (actor_id, at DESC, id DESC);
