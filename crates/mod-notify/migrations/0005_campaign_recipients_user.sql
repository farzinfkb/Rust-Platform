-- kit:no-transaction
-- Erasing or exporting an account finds the campaigns it was in; the primary key starts with the campaign.
CREATE INDEX CONCURRENTLY IF NOT EXISTS campaign_recipients_user ON campaign_recipients (user_id);
