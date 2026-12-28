-- What AI did in a workspace, one row for each run. Workspaces, conversations and rules belong to other modules, so their
-- ids have no foreign key: the log stays when they go. Money is in millionths of a US dollar.

CREATE TABLE runs (
    id              uuid PRIMARY KEY,
    scope_id        uuid        NOT NULL,
    -- What it was about, and what in it caused the run: a conversation and one of its messages, for example.
    subject_kind    text,
    subject_id      uuid,
    trigger_id      uuid,
    -- The name at that time, so that the log can be read after the contact is deleted.
    contact_label   text,
    task            text        NOT NULL,
    outcome         text        NOT NULL,
    -- The model that answered, or the one asked for when none did.
    model           text        NOT NULL,
    requested_model text        NOT NULL,
    rule_id         uuid,
    -- Whether a model was asked at all: most runs that are skipped end before that.
    asked_model     boolean     NOT NULL,
    -- NULL: no provider said it.
    input_tokens    bigint      CHECK (input_tokens >= 0),
    output_tokens   bigint      CHECK (output_tokens >= 0),
    cost_micro_usd  bigint      CHECK (cost_micro_usd >= 0),
    duration_ms     bigint      CHECK (duration_ms >= 0),
    reason          text,
    actions         jsonb       NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(actions) = 'array'),
    -- Other subjects that the prompt had something from.
    context_ids     uuid[]      NOT NULL DEFAULT '{}',
    created_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK ((subject_kind IS NULL) = (subject_id IS NULL))
);
CREATE INDEX runs_recent ON runs (scope_id, created_at, id) INCLUDE (cost_micro_usd);
CREATE INDEX runs_subject ON runs (scope_id, subject_id, created_at, id) WHERE subject_id IS NOT NULL;
-- To find what an erased subject left in the runs of others.
CREATE INDEX runs_context ON runs USING gin (context_ids);
CREATE INDEX runs_created ON runs (created_at);
