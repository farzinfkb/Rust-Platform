-- Managed marketing e-mail campaigns (NOT-13, decisions §100). Forward-only.
--
-- Consent is not a new table: it is the preference cell (`marketing`, `email`) of
-- `notification_preferences`, which has no default row and a default of "off", so only an
-- explicit opt-in (or the unsubscribe link switching it off again) ever writes it.

CREATE TABLE campaigns (
    id               uuid PRIMARY KEY,
    subject          text NOT NULL CHECK (char_length(subject) BETWEEN 1 AND 150),
    body             text NOT NULL CHECK (char_length(body) BETWEEN 1 AND 20000),
    format           text NOT NULL CHECK (format IN ('markdown', 'plain')),
    -- Language of the text itself.
    locale           text NOT NULL CHECK (locale IN ('fa', 'en', 'ar')),
    -- Audience narrowing: the customers' preferred language, and "paid an invoice in the last N days".
    audience_locale  text CHECK (audience_locale IS NULL OR audience_locale IN ('fa', 'en', 'ar')),
    audience_paid_days int CHECK (audience_paid_days IS NULL OR audience_paid_days BETWEEN 1 AND 730),
    status           text NOT NULL DEFAULT 'draft'
                     CHECK (status IN ('draft', 'scheduled', 'sending', 'sent', 'canceled')),
    -- Optimistic-lock counter; the ETag.
    version          int NOT NULL DEFAULT 1 CHECK (version >= 1),
    -- Idempotency-Key of the send request (a campaign is sent once).
    send_key         text CHECK (send_key IS NULL OR char_length(send_key) BETWEEN 1 AND 128),
    scheduled_at     timestamptz,
    started_at       timestamptz,
    finished_at      timestamptz,
    canceled_at      timestamptz,
    created_by       uuid NOT NULL,
    sent_by          uuid,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX campaigns_created_idx ON campaigns (created_at DESC, id DESC);
CREATE INDEX campaigns_due_idx ON campaigns (scheduled_at) WHERE status = 'scheduled';
CREATE INDEX campaigns_sending_idx ON campaigns (started_at) WHERE status = 'sending';

-- The audience frozen when the send starts: user ids only, never an address (the address is read
-- from the user directory at send time, after the consent is checked again).
CREATE TABLE campaign_recipients (
    campaign_id     uuid NOT NULL REFERENCES campaigns (id),
    user_id         uuid NOT NULL,
    status          text NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'claimed', 'sent', 'failed', 'skipped')),
    attempts        smallint NOT NULL DEFAULT 0,
    claimed_at      timestamptz,
    unsubscribed_at timestamptz,
    updated_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (campaign_id, user_id)
);
CREATE INDEX campaign_recipients_pending_idx
    ON campaign_recipients (campaign_id, user_id) WHERE status = 'pending';
CREATE INDEX campaign_recipients_claimed_idx
    ON campaign_recipients (claimed_at) WHERE status = 'claimed';

-- Staff actions and the system's state changes; `meta` carries counts and ids only.
CREATE TABLE campaign_audit (
    id          uuid PRIMARY KEY,
    campaign_id uuid NOT NULL REFERENCES campaigns (id),
    action      text NOT NULL CHECK (action IN
                ('create', 'update', 'test_sent', 'send', 'cancel', 'start', 'finish')),
    -- NULL for the system (start and finish by the job).
    actor_id    uuid,
    meta        jsonb NOT NULL DEFAULT '{}'::jsonb,
    at          timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX campaign_audit_at_idx ON campaign_audit (at DESC, id DESC);
CREATE INDEX campaign_audit_campaign_idx ON campaign_audit (campaign_id, at DESC);
