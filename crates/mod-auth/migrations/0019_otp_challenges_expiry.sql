-- kit:no-transaction
-- Housekeeping finds dead one-time codes by their expiry.
CREATE INDEX CONCURRENTLY IF NOT EXISTS otp_challenges_expiry ON otp_challenges (expires_at);
