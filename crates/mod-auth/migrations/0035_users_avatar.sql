-- kit:no-transaction
-- Before files are deleted, the pictures of accounts among them are looked up.
CREATE INDEX CONCURRENTLY IF NOT EXISTS users_avatar ON users (avatar_media_id)
    WHERE avatar_media_id IS NOT NULL;
