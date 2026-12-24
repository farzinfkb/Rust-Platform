-- Telegram kit state. Message texts for broadcasts are stored here; never log them.

-- Webhook dedupe: one row per update_id seen (pruned after 7 days).
CREATE TABLE updates_seen (
    update_id bigint PRIMARY KEY,
    seen_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX updates_seen_at_idx ON updates_seen (seen_at);

-- Multi-step flows per chat; survives restarts.
CREATE TABLE flow_state (
    chat_id    bigint PRIMARY KEY,
    flow       text NOT NULL CHECK (flow <> ''),
    step       text NOT NULL,
    data       jsonb NOT NULL DEFAULT '{}'::jsonb,
    expires_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX flow_state_expires_idx ON flow_state (expires_at);

-- Staff overrides of the in-code default texts.
CREATE TABLE texts (
    key        text NOT NULL CHECK (key <> ''),
    lang       text NOT NULL CHECK (lang IN ('fa', 'ar', 'en')),
    body       text NOT NULL CHECK (body <> ''),
    updated_by uuid,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (key, lang)
);

CREATE TABLE broadcasts (
    id           uuid PRIMARY KEY,
    text         text NOT NULL,
    parse_mode   text CHECK (parse_mode IN ('HTML', 'MarkdownV2')),
    reply_markup jsonb,
    status       text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'done')),
    created_by   uuid,
    created_at   timestamptz NOT NULL DEFAULT now(),
    finished_at  timestamptz
);

CREATE TABLE broadcast_recipients (
    broadcast_id uuid NOT NULL REFERENCES broadcasts (id) ON DELETE CASCADE,
    chat_id      bigint NOT NULL,
    status       text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent', 'blocked', 'failed')),
    error_code   text,
    message_id   bigint,
    attempted_at timestamptz,
    PRIMARY KEY (broadcast_id, chat_id)
);
CREATE INDEX broadcast_recipients_pending_idx
    ON broadcast_recipients (broadcast_id, chat_id) WHERE status = 'pending';
