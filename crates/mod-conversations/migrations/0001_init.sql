-- Conversations with one person at a time and comments under posts, on any channel. Workspaces, contacts and people
-- who answer belong to other modules, so their ids have no foreign key.

-- An account of the workspace on a channel: a bot, a page, a phone number.
CREATE TABLE channel_accounts (
    id           uuid PRIMARY KEY,
    scope_id     uuid        NOT NULL,
    -- What it is for people (telegram) and who delivers for it (an own bot, an aggregator).
    channel      text        NOT NULL CHECK (char_length(channel) BETWEEN 1 AND 40),
    provider     text        NOT NULL CHECK (char_length(provider) BETWEEN 1 AND 40),
    external_id  text        NOT NULL CHECK (char_length(external_id) BETWEEN 1 AND 500),
    display_name text,
    username     text,
    avatar_url   text,
    status       text        NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'disconnected')),
    -- What arrived before this moment is still taken in.
    paused_at    timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, provider, external_id),
    CHECK ((status = 'paused') = (paused_at IS NOT NULL))
);
-- Two workspaces cannot both receive the messages of one account.
CREATE UNIQUE INDEX channel_accounts_live ON channel_accounts (provider, external_id) WHERE status = 'active';

-- A person as one account sees them. The contact behind them can be reached on several.
CREATE TABLE identities (
    id           uuid PRIMARY KEY,
    scope_id     uuid        NOT NULL,
    account_id   uuid        NOT NULL REFERENCES channel_accounts (id) ON DELETE CASCADE,
    external_id  text        NOT NULL CHECK (char_length(external_id) BETWEEN 1 AND 500),
    contact_id   uuid        NOT NULL,
    display_name text,
    username     text,
    avatar_url   text,
    created_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, external_id)
);
CREATE INDEX identities_contact ON identities (scope_id, contact_id, id);

CREATE TABLE conversations (
    id                     uuid PRIMARY KEY,
    scope_id               uuid        NOT NULL,
    account_id             uuid        NOT NULL REFERENCES channel_accounts (id) ON DELETE CASCADE,
    external_id            text        NOT NULL CHECK (char_length(external_id) BETWEEN 1 AND 500),
    contact_id             uuid        NOT NULL,
    identity_id            uuid REFERENCES identities (id) ON DELETE SET NULL,
    status                 text        NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
    assigned_to            uuid,
    priority               text        NOT NULL DEFAULT 'normal' CHECK (priority IN ('high', 'normal', 'low')),
    unread_count           integer     NOT NULL DEFAULT 0 CHECK (unread_count >= 0),
    last_message_at        timestamptz,
    last_message_preview   text,
    last_message_direction text CHECK (last_message_direction IN ('in', 'out')),
    -- Decides whether the platform lets us answer.
    last_inbound_at        timestamptz,
    -- The keys of the lists. Without a message a conversation is new and comes first.
    urgency                smallint GENERATED ALWAYS AS
        (CASE priority WHEN 'high' THEN 2 WHEN 'normal' THEN 1 ELSE 0 END) STORED,
    sort_at                timestamptz GENERATED ALWAYS AS
        (COALESCE(last_message_at, 'infinity'::timestamptz)) STORED,
    created_at             timestamptz NOT NULL DEFAULT now(),
    updated_at             timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, external_id)
);
CREATE INDEX conversations_recent ON conversations (scope_id, sort_at DESC, id DESC);
CREATE INDEX conversations_status ON conversations (scope_id, status, sort_at DESC, id DESC);
CREATE INDEX conversations_unread ON conversations (scope_id, sort_at DESC, id DESC) WHERE unread_count > 0;
CREATE INDEX conversations_urgent ON conversations (scope_id, urgency DESC, sort_at DESC, id DESC);
CREATE INDEX conversations_contact ON conversations (scope_id, contact_id, sort_at DESC, id DESC);
CREATE INDEX conversations_identity ON conversations (identity_id);
CREATE INDEX conversations_assigned ON conversations (assigned_to, id DESC) WHERE assigned_to IS NOT NULL;

-- Makes the search in long lists fast. Not every server has the extension, and only its owner may add it.
DO $$
DECLARE
    home text;
BEGIN
    SELECT extnamespace::regnamespace::text INTO home FROM pg_extension WHERE extname = 'pg_trgm';
    IF home IS NOT NULL THEN
        EXECUTE format(
            'CREATE INDEX conversations_preview ON conversations USING gin (last_message_preview %s.gin_trgm_ops)',
            home);
    END IF;
END
$$;

CREATE TABLE messages (
    id                   uuid PRIMARY KEY,
    scope_id             uuid        NOT NULL,
    conversation_id      uuid        NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    direction            text        NOT NULL CHECK (direction IN ('in', 'out')),
    author               text        NOT NULL CHECK (author IN ('contact', 'person', 'ai')),
    -- Who wrote it here. NULL for what was written in an app of the platform.
    author_id            uuid,
    text                 text,
    attachments          jsonb       NOT NULL DEFAULT '[]',
    template             jsonb,
    buttons              jsonb       NOT NULL DEFAULT '[]',
    external_id          text CHECK (char_length(external_id) BETWEEN 1 AND 500),
    -- What it was called there before it came back and was sent anew. News of those copies count no more.
    former_ids           text[]      NOT NULL DEFAULT '{}',
    reply_to_external_id text CHECK (char_length(reply_to_external_id) BETWEEN 1 AND 500),
    status               text        NOT NULL CHECK (status IN ('pending', 'sent', 'delivered', 'read', 'failed')),
    -- Why it failed, or why the last change of it did not happen: a code and the words of the platform.
    failure              text,
    failure_text         text CHECK (char_length(failure_text) <= 500),
    sent_at              timestamptz NOT NULL,
    edited_at            timestamptz,
    deleted_at           timestamptz,
    -- What the application wants to know about its origin, such as a key or an automation.
    origin               jsonb,
    -- Set for what was written here. The hash tells a repeated request from another one with the same key.
    idempotency_key      text CHECK (char_length(idempotency_key) BETWEEN 1 AND 200),
    request_hash         bytea CHECK (octet_length(request_hash) = 32),
    created_at           timestamptz NOT NULL DEFAULT now(),

    -- The delivery. This row is what counts, and a job only a reminder of it.
    -- The key that the platform gets to drop a second copy.
    send_key             uuid,
    -- A change of a sent message that the platform does not know yet.
    action               text CHECK (action IN ('edit', 'delete')),
    action_text          text,
    -- When something is to be done; NULL when there is nothing.
    due_at               timestamptz,
    -- When the sweep looks after it, in case its job was lost.
    remind_at            timestamptz,
    -- Since when that is so.
    waiting_since        timestamptz,
    -- Since when a copy at the platform can be this one.
    queued_at            timestamptz,
    attempts             integer     NOT NULL DEFAULT 0,
    -- When the last attempt began, and when the first of those that may have reached the platform.
    tried_at             timestamptz,
    tried_since          timestamptz,
    -- An attempt began and its end was not written down yet, or never will be.
    claim                uuid,
    -- An earlier attempt may have reached the platform.
    unclear              boolean     NOT NULL DEFAULT false,

    UNIQUE (conversation_id, external_id),
    UNIQUE (conversation_id, idempotency_key),
    CHECK ((idempotency_key IS NULL) = (request_hash IS NULL)),
    CHECK ((idempotency_key IS NULL) = (send_key IS NULL)),
    CHECK ((idempotency_key IS NULL) = (queued_at IS NULL)),
    CHECK ((status = 'pending' OR action IS NOT NULL) = (due_at IS NOT NULL)),
    CHECK ((due_at IS NULL) = (remind_at IS NULL)),
    CHECK ((due_at IS NULL) = (waiting_since IS NULL)),
    CHECK (due_at IS NOT NULL OR claim IS NULL),
    CHECK ((action IS NOT DISTINCT FROM 'edit') = (action_text IS NOT NULL))
);
CREATE INDEX messages_page ON messages (conversation_id, sent_at DESC, id DESC);
-- Messages of one conversation go out one after the other.
CREATE INDEX messages_queue ON messages (conversation_id, queued_at, id) WHERE status = 'pending';
CREATE INDEX messages_remind ON messages (remind_at) WHERE remind_at IS NOT NULL;
CREATE INDEX messages_former ON messages (conversation_id) WHERE former_ids <> '{}';
CREATE INDEX messages_author ON messages (author_id, id DESC) WHERE author_id IS NOT NULL;

-- Comments under posts and our answers to them.
CREATE TABLE comments (
    id                 uuid PRIMARY KEY,
    scope_id           uuid        NOT NULL,
    account_id         uuid        NOT NULL REFERENCES channel_accounts (id) ON DELETE CASCADE,
    external_id        text        NOT NULL CHECK (char_length(external_id) BETWEEN 1 AND 500),
    -- The first comment of its thread, and the one it answers. NULL for a comment on the post itself.
    thread_id          uuid REFERENCES comments (id) ON DELETE CASCADE,
    parent_external_id text CHECK (char_length(parent_external_id) BETWEEN 1 AND 500),
    external_post_id   text        NOT NULL CHECK (char_length(external_post_id) BETWEEN 1 AND 500),
    post_text          text,
    post_image_url     text,
    post_url           text,
    -- Of the person who wrote it, or for our own of the one it answers.
    contact_id         uuid        NOT NULL,
    identity_id        uuid REFERENCES identities (id) ON DELETE SET NULL,
    direction          text        NOT NULL CHECK (direction IN ('in', 'out')),
    author_name        text,
    text               text        NOT NULL,
    hidden             boolean     NOT NULL DEFAULT false,
    -- The first answer of ours in the thread.
    replied_at         timestamptz,
    commented_at       timestamptz NOT NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, external_id),
    CHECK ((thread_id IS NULL) = (parent_external_id IS NULL))
);
CREATE INDEX comments_threads ON comments (scope_id, commented_at DESC, id DESC)
    WHERE direction = 'in' AND thread_id IS NULL;
CREATE INDEX comments_waiting ON comments (scope_id, commented_at DESC, id DESC)
    WHERE direction = 'in' AND thread_id IS NULL AND NOT hidden AND replied_at IS NULL;
CREATE INDEX comments_hidden ON comments (scope_id, commented_at DESC, id DESC)
    WHERE direction = 'in' AND thread_id IS NULL AND hidden;
CREATE INDEX comments_replies ON comments (thread_id, commented_at DESC, id DESC) WHERE thread_id IS NOT NULL;
CREATE INDEX comments_contact ON comments (scope_id, contact_id, id);
CREATE INDEX comments_identity ON comments (identity_id);
