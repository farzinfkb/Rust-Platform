-- What was read out of each conversation, and the rules of its priority. Workspaces, conversations and messages belong to
-- other modules, so their ids have no foreign key. The priority itself is kept with the conversation.

CREATE TABLE readings (
    scope_id        uuid        NOT NULL,
    subject_id      uuid        NOT NULL,
    summary         text,
    overview        text,
    mood            text,
    intent          text,
    category        text,
    score           smallint    CHECK (score BETWEEN 0 AND 100),
    topic           text,
    -- Without a topic: a person said that it has none.
    topic_source    text        CHECK (topic_source IN ('keyword', 'ai', 'manual')),
    -- Only what was written later counts for the topic.
    topic_since     timestamptz,
    -- The last message that the model has read.
    read_message_id uuid,
    read_at         timestamptz,
    priority_source text        NOT NULL DEFAULT 'auto' CHECK (priority_source IN ('auto', 'rule', 'manual')),
    priority_reason text,
    updated_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, subject_id),
    CHECK (topic IS NULL OR topic_source IS NOT NULL)
);

CREATE TABLE priority_rules (
    id         uuid PRIMARY KEY,
    scope_id   uuid        NOT NULL,
    name       text        NOT NULL,
    priority   text        NOT NULL CHECK (priority IN ('high', 'normal', 'low')),
    conditions jsonb       NOT NULL,
    enabled    boolean     NOT NULL DEFAULT true,
    position   integer     NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX priority_rules_order ON priority_rules (scope_id, position);
