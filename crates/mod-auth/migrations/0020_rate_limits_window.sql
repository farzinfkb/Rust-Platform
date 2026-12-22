-- kit:no-transaction
-- Housekeeping finds old counters by the start of their window.
CREATE INDEX CONCURRENTLY IF NOT EXISTS rate_limits_window ON rate_limits (window_start);
