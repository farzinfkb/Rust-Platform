-- kit:no-transaction
-- Staff search: the start of any word of a name.
CREATE INDEX CONCURRENTLY IF NOT EXISTS users_name_words ON users
    USING gin (search_words(display_name));
