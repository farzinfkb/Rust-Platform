-- Staff-made contact changes (decisions §64): where the notice about the change has to go. The
-- outbox event carries only the notice id; the address (the customer's OLD e-mail, or the e-mail
-- on file after a phone change) lives here until the mail is handled, then it is erased.
CREATE TABLE contact_notices (
    id          uuid PRIMARY KEY,
    user_id     uuid NOT NULL REFERENCES users (id),
    -- What changed: phone or email.
    kind        text NOT NULL CHECK (kind IN ('phone', 'email')),
    -- Erased (NULL) once the notice is completed.
    email       text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    done_at     timestamptz
);
CREATE INDEX contact_notices_user_idx ON contact_notices (user_id, created_at DESC);
