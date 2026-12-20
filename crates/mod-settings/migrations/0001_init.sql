-- Typed site settings. One row per group; the value is the group's JSON document (validated and
-- normalised by the application). Nothing secret is ever stored here.

CREATE TABLE groups (
    key        text PRIMARY KEY CHECK (key IN ('brand', 'contact', 'commerce')),
    value      jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(value) = 'object'),
    -- Bumped on every change that alters the value; the ETag / If-Match token of the group.
    version    int NOT NULL DEFAULT 1 CHECK (version >= 1),
    updated_at timestamptz NOT NULL DEFAULT now(),
    updated_by uuid
);
-- An empty object means "all defaults" (the code supplies them), so defaults can improve later.
INSERT INTO groups (key) VALUES ('brand'), ('contact'), ('commerce');

-- Every change, who made it and the full before/after documents.
CREATE TABLE audit (
    id        uuid PRIMARY KEY,
    group_key text NOT NULL CHECK (group_key IN ('brand', 'contact', 'commerce')),
    actor_id  uuid NOT NULL,
    before    jsonb NOT NULL,
    after     jsonb NOT NULL,
    at        timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX audit_at_idx ON audit (at DESC, id DESC);
CREATE INDEX audit_group_idx ON audit (group_key, at DESC, id DESC);
