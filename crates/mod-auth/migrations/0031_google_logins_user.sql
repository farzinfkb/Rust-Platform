-- kit:no-transaction
-- Erasing an account deletes its Google sign-ins; anonymous visitors create most of the rows.
CREATE INDEX CONCURRENTLY IF NOT EXISTS google_logins_user ON google_logins (user_id)
    WHERE user_id IS NOT NULL;
