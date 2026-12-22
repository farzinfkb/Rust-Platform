-- kit:no-transaction
-- Staff search: the start of any word of an e-mail address.
CREATE INDEX CONCURRENTLY IF NOT EXISTS identities_email_words ON identities
    USING gin (search_words(value)) WHERE kind = 'email';
