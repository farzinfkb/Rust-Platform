-- Contacts, the people behind messages, with tags, notes, their history and who may be the same person. Workspaces and
-- the people of the team belong to other modules, so their ids have no foreign key.

CREATE TABLE contacts (
    id               uuid PRIMARY KEY,
    scope_id         uuid        NOT NULL,
    display_name     text        NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 300),
    phone            text CHECK (char_length(phone) BETWEEN 1 AND 100),
    email            text CHECK (char_length(email) BETWEEN 1 AND 320),
    -- Who wrote the address; NULL when nobody knows.
    email_source     text CHECK (email_source IN ('team', 'ai')),
    avatar_url       text CHECK (octet_length(avatar_url) <= 4096),
    -- What the three compare by: `name_key`, `phone_digits` and `email_key` in the code. NULL when there is nothing to
    -- compare.
    name_key         text,
    phone_digits     text CHECK (phone_digits ~ '^[0-9]{7,}$'),
    email_key        text,
    -- Fields of the application, by name.
    extra            jsonb       NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(extra) = 'object'),
    -- Set for a contact that is never merged or split: the code of the error for whoever tries.
    protected_code   text CHECK (protected_code ~ '^[a-z][a-z0-9_]{0,59}$'),
    last_activity_at timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    -- The key of the list.
    sort_at          timestamptz GENERATED ALWAYS AS (COALESCE(last_activity_at, created_at)) STORED,
    -- For the foreign keys that keep the workspaces apart.
    UNIQUE (scope_id, id)
);
CREATE INDEX contacts_recent ON contacts (scope_id, sort_at DESC, id DESC);
CREATE INDEX contacts_phone ON contacts (scope_id, phone_digits, created_at) WHERE phone_digits IS NOT NULL;
CREATE INDEX contacts_email ON contacts (scope_id, email_key) WHERE email_key IS NOT NULL;
CREATE INDEX contacts_name ON contacts (scope_id, name_key) WHERE name_key IS NOT NULL;

-- Makes the search in long lists fast. Not every server has the extension, and only its owner may add it.
DO $$
DECLARE
    home text;
    field text;
BEGIN
    SELECT extnamespace::regnamespace::text INTO home FROM pg_extension WHERE extname = 'pg_trgm';
    IF home IS NOT NULL THEN
        FOREACH field IN ARRAY ARRAY['display_name', 'name_key', 'phone_digits', 'email_key'] LOOP
            EXECUTE format('CREATE INDEX %I ON contacts USING gin (%I %s.gin_trgm_ops)',
                           'contacts_search_' || field, field, home);
        END LOOP;
    END IF;
END
$$;

CREATE TABLE tags (
    id         uuid PRIMARY KEY,
    scope_id   uuid        NOT NULL,
    name       text        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 50),
    color      text        NOT NULL CHECK (char_length(color) BETWEEN 1 AND 40),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, id)
);
CREATE UNIQUE INDEX tags_name ON tags (scope_id, lower(name));

CREATE TABLE contact_tags (
    scope_id   uuid        NOT NULL,
    contact_id uuid        NOT NULL,
    tag_id     uuid        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (contact_id, tag_id),
    FOREIGN KEY (scope_id, contact_id) REFERENCES contacts (scope_id, id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, tag_id) REFERENCES tags (scope_id, id) ON DELETE CASCADE
);
CREATE INDEX contact_tags_tag ON contact_tags (tag_id, contact_id);

-- What the team writes about a contact, for itself.
CREATE TABLE notes (
    id         uuid PRIMARY KEY,
    scope_id   uuid        NOT NULL,
    contact_id uuid        NOT NULL,
    -- NULL when nobody of the team wrote it, or the person is gone.
    user_id    uuid,
    body       text        NOT NULL CHECK (char_length(body) BETWEEN 1 AND 10000),
    created_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (scope_id, contact_id) REFERENCES contacts (scope_id, id) ON DELETE CASCADE
);
CREATE INDEX notes_contact ON notes (scope_id, contact_id, created_at DESC, id DESC);
CREATE INDEX notes_user ON notes (user_id, id DESC) WHERE user_id IS NOT NULL;

-- What was decided about who is who. A contact that was merged away is still named here, so the ids of contacts have no
-- foreign key.
CREATE TABLE events (
    id                 uuid PRIMARY KEY,
    scope_id           uuid        NOT NULL,
    kind               text        NOT NULL CHECK (kind IN
        ('merged', 'merge_undone', 'identity_split', 'identity_moved', 'auto_linked', 'suggestion_dismissed')),
    actor_kind         text        NOT NULL CHECK (actor_kind IN ('user', 'system')),
    actor_user_id      uuid,
    contact_id         uuid        NOT NULL,
    other_contact_id   uuid,
    -- Their names at that time.
    contact_name       text        NOT NULL,
    other_contact_name text,
    -- The identities that it was about.
    identity_ids       uuid[]      NOT NULL DEFAULT '{}',
    -- The suggestion that led to it. It may be gone.
    suggestion_id      uuid,
    -- What an undo needs, or what a split moved. The first holds personal data and is deleted after a time.
    snapshot           jsonb,
    -- People of the team and contacts that the snapshot names, so that they can be taken out of it.
    snapshot_names     uuid[]      NOT NULL DEFAULT '{}',
    undone_at          timestamptz,
    undone_by_event_id uuid REFERENCES events (id) ON DELETE SET NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    CHECK (actor_kind = 'user' OR actor_user_id IS NULL),
    CHECK ((other_contact_id IS NULL) = (other_contact_name IS NULL)),
    CHECK (undone_at IS NOT NULL OR undone_by_event_id IS NULL)
);
CREATE INDEX events_contact ON events (scope_id, contact_id, created_at DESC, id DESC);
CREATE INDEX events_other ON events (scope_id, other_contact_id, created_at DESC, id DESC)
    WHERE other_contact_id IS NOT NULL;
CREATE INDEX events_actor ON events (actor_user_id, id DESC) WHERE actor_user_id IS NOT NULL;
CREATE INDEX events_undone_by ON events (undone_by_event_id) WHERE undone_by_event_id IS NOT NULL;
CREATE INDEX events_names ON events USING gin (snapshot_names) WHERE snapshot_names <> '{}';
CREATE INDEX events_prune ON events (created_at) WHERE snapshot IS NOT NULL AND kind IN ('merged', 'auto_linked');

-- Two contacts that may be one person. At most one row for two of them.
CREATE TABLE suggestions (
    id           uuid PRIMARY KEY,
    scope_id     uuid        NOT NULL,
    contact_a_id uuid        NOT NULL,
    contact_b_id uuid        NOT NULL,
    strength     text        NOT NULL CHECK (strength IN ('weak', 'medium', 'strong')),
    reasons      jsonb       NOT NULL CHECK (jsonb_typeof(reasons) = 'array'),
    status       text        NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'dismissed')),
    decided_by   uuid,
    decided_at   timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, contact_a_id, contact_b_id),
    CHECK (contact_a_id < contact_b_id),
    CHECK ((status = 'dismissed') = (decided_at IS NOT NULL)),
    CHECK (decided_by IS NULL OR decided_at IS NOT NULL),
    FOREIGN KEY (scope_id, contact_a_id) REFERENCES contacts (scope_id, id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, contact_b_id) REFERENCES contacts (scope_id, id) ON DELETE CASCADE
);
CREATE INDEX suggestions_b ON suggestions (scope_id, contact_b_id);
CREATE INDEX suggestions_open ON suggestions (scope_id, updated_at DESC, id DESC) WHERE status = 'open';
CREATE INDEX suggestions_strength ON suggestions (scope_id, strength, updated_at DESC, id DESC) WHERE status = 'open';
CREATE INDEX suggestions_decided ON suggestions (decided_by) WHERE decided_by IS NOT NULL;
-- Finds the hints of a person whose account is deleted.
CREATE INDEX suggestions_hints ON suggestions USING gin (jsonb_path_query_array(reasons, '$[*].userId'));
