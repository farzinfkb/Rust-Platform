-- Telegram sign-in via bot deep link (AUTH-06): the browser starts a login and gets a one-time
-- token; the user sends `/start <token>` to the bot; the webhook confirms it; the same browser
-- (proved by an HttpOnly binding cookie) picks the session up.
CREATE TABLE telegram_logins (
    id            uuid PRIMARY KEY,
    token_hash    bytea NOT NULL UNIQUE,
    browser_hash  bytea NOT NULL,
    status        text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'confirmed', 'consumed')),
    telegram_id   bigint,
    display_name  text,
    expires_at    timestamptz NOT NULL,
    confirmed_at  timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX telegram_logins_expiry ON telegram_logins (expires_at);
