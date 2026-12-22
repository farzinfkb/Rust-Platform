-- kit:no-transaction
-- Staff search: the last digits of a phone number.
CREATE INDEX CONCURRENTLY IF NOT EXISTS identities_phone_end ON identities (reverse(value) COLLATE "C")
    WHERE kind = 'phone';
