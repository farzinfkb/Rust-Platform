-- Staff passkeys / security keys as an alternative second factor next to TOTP (decisions §99).
-- `passkey` is the library's serialized credential: the PUBLIC key, counter and flags; the
-- private key never leaves the authenticator. `sign_count`, `backup_eligible` and `backup_state`
-- repeat what the credential says so they can be listed and audited without parsing it.
CREATE TABLE webauthn_credentials (
    id               uuid PRIMARY KEY,
    user_id          uuid NOT NULL REFERENCES users(id),
    credential_id    bytea NOT NULL UNIQUE,
    nickname         text NOT NULL CHECK (char_length(nickname) BETWEEN 1 AND 80),
    passkey          jsonb NOT NULL,
    sign_count       bigint NOT NULL DEFAULT 0,
    backup_eligible  boolean NOT NULL,
    backup_state     boolean NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    last_used_at     timestamptz
);
CREATE INDEX webauthn_credentials_user ON webauthn_credentials (user_id);

-- Server-side ceremony state: single use (deleted when read), 5 minutes, bound to who may finish
-- it. A registration is bound to the signed-in session; a login to the password-step challenge.
CREATE TABLE webauthn_challenges (
    token_hash            bytea PRIMARY KEY,
    user_id               uuid NOT NULL REFERENCES users(id),
    purpose               text NOT NULL CHECK (purpose IN ('register', 'login')),
    session_id            uuid,
    staff_challenge_hash  bytea,
    state                 jsonb NOT NULL,
    expires_at            timestamptz NOT NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    CHECK ((purpose = 'register' AND session_id IS NOT NULL AND staff_challenge_hash IS NULL)
        OR (purpose = 'login' AND session_id IS NULL AND staff_challenge_hash IS NOT NULL))
);
CREATE INDEX webauthn_challenges_user ON webauthn_challenges (user_id, purpose);
