-- kit:no-transaction
-- Lifting the sign-in limits of a staff account deletes counters by the start of their key.
CREATE INDEX CONCURRENTLY IF NOT EXISTS rate_limits_prefix ON rate_limits (key COLLATE "C");
