-- Passwords of members: people without a staff account who sign in with an e-mail and a password. The address
-- is their confirmed identity, not a second copy here.
CREATE TABLE member_passwords (
    user_id       uuid PRIMARY KEY REFERENCES users (id),
    password_hash text NOT NULL,
    -- A hash of the system the account came from; the next sign-in replaces it.
    imported      boolean NOT NULL,
    -- Goes up with every new password, and not with a new hash of the same one.
    version       bigint NOT NULL DEFAULT 1,
    updated_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX member_passwords_imported ON member_passwords (user_id) WHERE imported;

-- The one open request for a new password. The token exists once its mail is made; only its hash is kept.
CREATE TABLE member_password_resets (
    user_id          uuid PRIMARY KEY REFERENCES users (id),
    requested_at     timestamptz NOT NULL,
    token_hash       bytea UNIQUE,
    -- The end of the token. A later request does not move it, only the next token does.
    token_expires_at timestamptz,
    -- The end of the request, never before that of the token.
    expires_at       timestamptz NOT NULL
);
CREATE INDEX member_password_resets_expiry ON member_password_resets (expires_at);

-- The authenticator of a member. It is asked for once it is confirmed.
CREATE TABLE member_totp (
    user_id       uuid PRIMARY KEY REFERENCES users (id),
    secret_sealed bytea NOT NULL,
    confirmed_at  timestamptz,
    last_step     bigint NOT NULL DEFAULT 0,
    created_at    timestamptz NOT NULL DEFAULT now()
);

-- Codes for somebody who has lost the authenticator, as keyed hashes. A used one is deleted.
CREATE TABLE member_backup_codes (
    user_id   uuid NOT NULL REFERENCES users (id),
    code_hash bytea NOT NULL,
    PRIMARY KEY (user_id, code_hash)
);

-- Browsers that are not asked for a code.
CREATE TABLE member_devices (
    token_hash bytea PRIMARY KEY,
    user_id    uuid NOT NULL REFERENCES users (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL
);
CREATE INDEX member_devices_user ON member_devices (user_id);
CREATE INDEX member_devices_expiry ON member_devices (expires_at);

-- Sign-ins with a right password that wait for a code.
CREATE TABLE member_challenges (
    token_hash    bytea PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users (id),
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL,
    -- The counters this attempt is still held against; the right code takes it back from them.
    throttle_keys text[] NOT NULL
);
CREATE INDEX member_challenges_user ON member_challenges (user_id);
CREATE INDEX member_challenges_expiry ON member_challenges (expires_at);
