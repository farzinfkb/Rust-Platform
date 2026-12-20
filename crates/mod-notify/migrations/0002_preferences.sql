-- Per-user notification preferences (NOT-10): explicit choices only. A missing row means the
-- default of the category and channel (computed in code), so new categories need no backfill.
-- Locked (transactional) categories are enforced in code; rows for them are never written.
CREATE TABLE notification_preferences (
    user_id    uuid NOT NULL,
    category   text NOT NULL CHECK (char_length(category) BETWEEN 1 AND 32),
    channel    text NOT NULL CHECK (channel IN ('in_app', 'email', 'sms', 'telegram')),
    enabled    boolean NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, category, channel)
);

-- One row per customer message actually claimed for delivery: `dedupe_key` is the outbox job id
-- of the event, so a retried or replayed job never sends the same message twice on a channel.
CREATE TABLE deliveries (
    dedupe_key text NOT NULL CHECK (char_length(dedupe_key) BETWEEN 1 AND 100),
    channel    text NOT NULL CHECK (channel IN ('in_app', 'email', 'sms', 'telegram')),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (dedupe_key, channel)
);
CREATE INDEX deliveries_created_idx ON deliveries (created_at);
