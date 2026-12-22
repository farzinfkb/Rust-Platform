-- kit:no-transaction
-- Erasure finds the codes an account asked for.
CREATE INDEX CONCURRENTLY IF NOT EXISTS otp_challenges_user ON otp_challenges (user_id)
    WHERE user_id IS NOT NULL;
