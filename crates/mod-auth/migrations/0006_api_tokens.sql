-- Staff API tokens / personal access tokens (decisions §41, AUTH-27).
-- Only the SHA-256 of the token is stored (same as sessions.token_hash); the plain token is
-- shown once at creation. `prefix` is the first 8 characters (`pat_` + 4) for display only.
-- `scopes` are permission names; the effective permissions of a request are scopes intersected
-- with the owner's current permissions, so the column never grants anything by itself.
CREATE TABLE api_tokens (
    id            uuid PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users(id),
    name          text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80),
    token_hash    bytea NOT NULL UNIQUE,
    prefix        text NOT NULL CHECK (char_length(prefix) = 8),
    scopes        text[] NOT NULL CHECK (cardinality(scopes) > 0),
    created_at    timestamptz NOT NULL DEFAULT now(),
    last_used_at  timestamptz,
    -- Required, and at most 365 days after creation: a token cannot be made immortal.
    expires_at    timestamptz NOT NULL,
    revoked_at    timestamptz,
    CHECK (expires_at > created_at AND expires_at <= created_at + interval '365 days')
);
CREATE INDEX api_tokens_user ON api_tokens (user_id, created_at DESC);
