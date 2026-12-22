-- kit:no-transaction
-- Staff search: the first digits of a phone number.
CREATE INDEX CONCURRENTLY IF NOT EXISTS identities_phone_start ON identities (value COLLATE "C")
    WHERE kind = 'phone';
