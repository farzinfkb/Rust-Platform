-- A campaign's audience: everyone who enabled one category on one channel, in user order.
CREATE INDEX notification_preferences_enabled_idx
    ON notification_preferences (category, channel, user_id) WHERE enabled;

-- `handed_at`: set right before the message goes to the mail provider. A claim without it was
-- never sent and may be sent later; a claim with it may have been, so it is never repeated.
-- `claim_run`: the run that claimed the row. NULL on a claim means that a process of the version
-- before this migration made it. Such a process never sets `handed_at`, so its claim counts as
-- handed over.
-- `next_attempt_at`: a recipient whose server refused for now waits without holding up the rest.
-- `refused_by`: the run that marked the row failed because the provider refused the address, until that
-- run has decided whether to believe it. The next run decides for one that died.
ALTER TABLE campaign_recipients
    ADD COLUMN handed_at timestamptz,
    ADD COLUMN claim_run uuid,
    ADD COLUMN refused_by uuid,
    ADD COLUMN next_attempt_at timestamptz NOT NULL DEFAULT '-infinity';
DROP INDEX campaign_recipients_pending_idx;
CREATE INDEX campaign_recipients_pending_idx
    ON campaign_recipients (campaign_id, next_attempt_at, user_id) WHERE status = 'pending';
CREATE INDEX campaign_recipients_refused_idx
    ON campaign_recipients (campaign_id) WHERE refused_by IS NOT NULL;
CREATE INDEX campaign_recipients_unsubscribed_idx
    ON campaign_recipients (campaign_id) WHERE unsubscribed_at IS NOT NULL;

-- The one run that may send now, on all servers together. It renews the lease with every message;
-- when it dies, the lease runs out.
CREATE TABLE campaign_run (
    singleton    boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    holder       uuid,
    leased_until timestamptz NOT NULL
);

-- Trouble with the provider since it last took a message of the campaign: when it was last seen, for how
-- long in all (time in which nothing was tried does not count), the messages in a row that ended without
-- an answer, and until when the campaign waits because of those.
ALTER TABLE campaigns
    ADD COLUMN trouble_at      timestamptz,
    ADD COLUMN trouble_for     interval NOT NULL DEFAULT '0',
    ADD COLUMN uncertain_count integer NOT NULL DEFAULT 0,
    ADD COLUMN paused_until    timestamptz;

-- Counts of a closed campaign, so that a list does not count its recipients again. NULL until the
-- job has closed it.
ALTER TABLE campaigns
    ADD COLUMN total_count   bigint,
    ADD COLUMN sent_count    bigint,
    ADD COLUMN failed_count  bigint,
    ADD COLUMN skipped_count bigint;
CREATE INDEX campaigns_uncounted_idx
    ON campaigns (id) WHERE status IN ('sent', 'canceled') AND total_count IS NULL;

-- The audit trail lists the staff who acted, and the rows of one of them, newest first.
CREATE INDEX audit_actor_idx ON audit (actor_id, at DESC, id DESC);
CREATE INDEX campaign_audit_actor_idx ON campaign_audit (actor_id, at DESC, id DESC);
