-- kit:no-transaction
-- The panel's customer list, newest first, without sorting every account.
CREATE INDEX CONCURRENTLY IF NOT EXISTS users_recent ON users (created_at DESC, id DESC);
