-- kit:no-transaction
-- For the sweep (removals that did not end) and the clean-up (deleted rows with a file left behind).
CREATE INDEX CONCURRENTLY IF NOT EXISTS media_removing_idx ON media (removing_since)
    WHERE removing_since IS NOT NULL OR removing_keys IS NOT NULL;
