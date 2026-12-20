-- Staff-authored broadcasts (NOT-04). One row per broadcast, no per-user fan-out: the customer
-- list merges visible broadcasts at read time and only reads are stored per user.
-- Title and body are plain text exactly as the author wrote them (not localized).

CREATE TABLE broadcasts (
    id          uuid PRIMARY KEY,
    audience    text NOT NULL CHECK (audience IN ('all', 'customers', 'resellers')),
    title       text NOT NULL CHECK (char_length(title) BETWEEN 1 AND 150),
    body        text NOT NULL CHECK (char_length(body) BETWEEN 1 AND 2000),
    -- Panel-relative path only (same rule as notifications.link).
    link        text CHECK (link IS NULL OR (link LIKE '/panel/%' AND char_length(link) <= 500)),
    active      boolean NOT NULL DEFAULT true,
    starts_at   timestamptz NOT NULL DEFAULT now(),
    ends_at     timestamptz,
    created_by  uuid NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    CHECK (ends_at IS NULL OR ends_at > starts_at)
);

CREATE INDEX broadcasts_visible_idx ON broadcasts (starts_at DESC) WHERE active;

CREATE TABLE broadcast_reads (
    broadcast_id uuid NOT NULL REFERENCES broadcasts (id) ON DELETE CASCADE,
    user_id      uuid NOT NULL,
    read_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (broadcast_id, user_id)
);

CREATE INDEX broadcast_reads_user_idx ON broadcast_reads (user_id);

-- Every staff action (create, update), never deleted.
CREATE TABLE broadcast_audit (
    id           uuid PRIMARY KEY,
    broadcast_id uuid NOT NULL REFERENCES broadcasts (id),
    actor_id     uuid NOT NULL,
    action       text NOT NULL,
    meta         jsonb NOT NULL DEFAULT '{}',
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX broadcast_audit_broadcast_idx ON broadcast_audit (broadcast_id, created_at);
