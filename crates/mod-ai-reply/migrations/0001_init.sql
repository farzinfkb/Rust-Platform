-- How the model takes part in each conversation, and what it proposes to say. Workspaces, conversations, messages and
-- accounts belong to other modules, so their ids have no foreign key.

CREATE TABLE conversations (
    scope_id            uuid        NOT NULL,
    subject_id          uuid        NOT NULL,
    mode                text        NOT NULL DEFAULT 'inherit' CHECK (mode IN ('inherit', 'off', 'suggest', 'auto')),
    paused_until        timestamptz,
    draft               text,
    -- The last message that got an answer, a draft or a hand-over. It gets no second one.
    answered_message_id uuid,
    updated_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, subject_id)
);

-- What a conversation with "inherit" does. Without a row the model takes no part.
CREATE TABLE accounts (
    scope_id   uuid        NOT NULL,
    account_id uuid        NOT NULL,
    mode       text        NOT NULL CHECK (mode IN ('off', 'suggest', 'auto')),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, account_id)
);
