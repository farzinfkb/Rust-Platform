-- Account deletion with operator approval (decisions §79, AUTH-31).
--
-- A deleted account stays in `users` as a tombstone: orders, invoices and ledger rows keep
-- pointing at the same id (decisions §7). Its name, locale, identities, sessions and roles are
-- gone; `deleted_at` says when.
ALTER TABLE users ADD COLUMN deleted_at timestamptz;

-- A code is bound to what it was asked for (migration 8): add the deletion confirmation.
ALTER TABLE otp_challenges DROP CONSTRAINT otp_challenges_purpose_check;
ALTER TABLE otp_challenges ADD CONSTRAINT otp_challenges_purpose_check
    CHECK (purpose IN ('login', 'contact_change', 'account_deletion'));

-- One row per request. The customer's note is deliberately not stored: nothing free-form from
-- the customer, so nothing personal sits in this table. `reason` is the staff member's text.
CREATE TABLE deletion_requests (
    id            uuid PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users (id),
    status        text NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'approved', 'rejected', 'cancelled')),
    requested_at  timestamptz NOT NULL DEFAULT now(),
    decided_by    uuid,
    decided_at    timestamptz,
    reason        text CHECK (reason IS NULL OR char_length(reason) BETWEEN 3 AND 500),
    cancelled_at  timestamptz,
    CHECK ((status IN ('approved', 'rejected')) = (decided_at IS NOT NULL
           AND decided_by IS NOT NULL AND reason IS NOT NULL)),
    CHECK ((status = 'cancelled') = (cancelled_at IS NOT NULL))
);
-- At most one open request per customer.
CREATE UNIQUE INDEX deletion_requests_one_pending ON deletion_requests (user_id)
    WHERE status = 'pending';
CREATE INDEX deletion_requests_queue ON deletion_requests (status, requested_at, id);
CREATE INDEX deletion_requests_user ON deletion_requests (user_id, requested_at DESC);
