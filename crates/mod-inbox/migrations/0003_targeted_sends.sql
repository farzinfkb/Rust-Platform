-- Staff notifications to chosen users (NOT-04, decisions §90). One row per send: the audit
-- record (who, how many, why) and the idempotency record in one. Never any per-recipient data:
-- the recipients live only as ordinary rows of `notifications` (kind `staff_message`), and no
-- contact detail of a recipient is ever stored here.

CREATE TABLE targeted_sends (
    id              uuid PRIMARY KEY,
    actor_id        uuid NOT NULL,
    -- The caller's Idempotency-Key; unique per staff member, so keys of two people never meet.
    idem_key        text NOT NULL CHECK (char_length(idem_key) BETWEEN 1 AND 128),
    -- SHA-256 over the sorted recipient ids, title, body and reason: a replay must match.
    fingerprint     bytea NOT NULL,
    requested       integer NOT NULL CHECK (requested BETWEEN 1 AND 500),
    delivered       integer NOT NULL CHECK (delivered >= 0),
    skipped_unknown integer NOT NULL CHECK (skipped_unknown >= 0),
    skipped_deleted integer NOT NULL CHECK (skipped_deleted >= 0),
    reason          text NOT NULL CHECK (char_length(reason) BETWEEN 3 AND 500),
    created_at      timestamptz NOT NULL DEFAULT now(),
    UNIQUE (actor_id, idem_key)
);

CREATE INDEX targeted_sends_created_idx ON targeted_sends (created_at DESC);
