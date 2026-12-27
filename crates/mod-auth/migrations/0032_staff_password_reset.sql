-- The one open password reset of a staff account: a newer request replaces it. Only the hash of its token.
-- reset_requested_at outlives it: a request from before that time is not answered any more.
ALTER TABLE staff_credentials
    ADD COLUMN reset_hash bytea,
    ADD COLUMN reset_expires_at timestamptz,
    ADD COLUMN reset_requested_at timestamptz,
    ADD CONSTRAINT staff_credentials_reset_check
        CHECK ((reset_hash IS NULL) = (reset_expires_at IS NULL)
               AND (reset_hash IS NULL OR reset_requested_at IS NOT NULL));
CREATE UNIQUE INDEX staff_credentials_reset ON staff_credentials (reset_hash)
    WHERE reset_hash IS NOT NULL;
