-- kit:no-transaction
-- The user list filtered by status: blocked and deleted accounts are few among many.
CREATE INDEX CONCURRENTLY IF NOT EXISTS users_not_active ON users (status, created_at DESC, id DESC)
    WHERE status <> 'active';
