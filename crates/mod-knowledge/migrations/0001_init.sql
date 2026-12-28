-- What a workspace taught its AI. Workspaces, files and conversations belong to other modules, so their ids have no foreign
-- key.

CREATE TABLE faq_items (
    id           uuid PRIMARY KEY,
    scope_id     uuid        NOT NULL,
    question     text        NOT NULL,
    -- The question as `kit_rules::match_key` sees it.
    question_key text        NOT NULL,
    answer       text        NOT NULL,
    keywords     text[]      NOT NULL DEFAULT '{}',
    enabled      boolean     NOT NULL DEFAULT true,
    position     integer     NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX faq_items_order ON faq_items (scope_id, position);

CREATE TABLE playbooks (
    id          uuid PRIMARY KEY,
    scope_id    uuid        NOT NULL,
    name        text        NOT NULL,
    -- The name as `kit_rules::match_key` sees it. A model names the playbook it chose.
    name_key    text        NOT NULL,
    applies     text        NOT NULL,
    action      text        NOT NULL CHECK (action IN ('guide', 'send_files', 'hold')),
    text        text        NOT NULL,
    asset_ids   uuid[]      NOT NULL DEFAULT '{}',
    keywords    text[]      NOT NULL DEFAULT '{}',
    enabled     boolean     NOT NULL DEFAULT true,
    position    integer     NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    CHECK (action <> 'send_files' OR cardinality(asset_ids) > 0),
    CHECK (action <> 'guide' OR (text <> '' AND cardinality(keywords) = 0)),
    UNIQUE (scope_id, name_key)
);
CREATE INDEX playbooks_order ON playbooks (scope_id, position);

-- Drafts that wait for a person. One that was accepted or dismissed stays for a while, so that it is not suggested again.
CREATE TABLE suggestions (
    id           uuid PRIMARY KEY,
    scope_id     uuid        NOT NULL,
    kind         text        NOT NULL CHECK (kind IN ('faq', 'playbook')),
    name_key     text        NOT NULL,
    draft        jsonb       NOT NULL,
    -- What it was learned from, such as a conversation.
    source_id    uuid,
    -- When a person accepted or dismissed it.
    dismissed_at timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, kind, name_key)
);
CREATE INDEX suggestions_open ON suggestions (scope_id, id) WHERE dismissed_at IS NULL;
CREATE INDEX suggestions_dismissed ON suggestions (scope_id, dismissed_at) WHERE dismissed_at IS NOT NULL;
CREATE INDEX suggestions_source ON suggestions (scope_id, source_id) WHERE source_id IS NOT NULL;
