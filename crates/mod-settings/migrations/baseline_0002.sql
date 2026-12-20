-- Baseline for new databases: migrations 0001..0002 without the app-specific parts.
-- Group keys and saved-filter lists are the app's (SettingsCatalog, SavedLists): no CHECK on
-- them and no seeded rows (a group row is created on its first save).

CREATE TABLE groups (
    key        text PRIMARY KEY,
    value      jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(value) = 'object'),
    -- Bumped on every change that alters the value; the ETag / If-Match token of the group.
    version    int NOT NULL DEFAULT 1 CHECK (version >= 1),
    updated_at timestamptz NOT NULL DEFAULT now(),
    updated_by uuid
);

-- Every change, who made it and the full before/after documents.
CREATE TABLE audit (
    id        uuid PRIMARY KEY,
    group_key text NOT NULL,
    actor_id  uuid NOT NULL,
    before    jsonb NOT NULL,
    after     jsonb NOT NULL,
    at        timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX audit_at_idx ON audit (at DESC, id DESC);
CREATE INDEX audit_group_idx ON audit (group_key, at DESC, id DESC);

-- Per-staff saved list filters. `query` is the panel's query params as a flat
-- {key: string | [string]} object (validated by the application).
CREATE TABLE saved_filters (
    id         uuid PRIMARY KEY,
    owner_id   uuid NOT NULL,
    list       text NOT NULL,
    name       text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60),
    query      jsonb NOT NULL CHECK (jsonb_typeof(query) = 'object'),
    shared     boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX saved_filters_owner_name_idx ON saved_filters (owner_id, list, lower(name));
CREATE INDEX saved_filters_shared_idx ON saved_filters (list) WHERE shared;
