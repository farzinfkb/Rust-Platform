-- kit:no-transaction
-- Housekeeping finds long dead sessions by their expiry.
CREATE INDEX CONCURRENTLY IF NOT EXISTS sessions_expiry ON sessions (expires_at);
