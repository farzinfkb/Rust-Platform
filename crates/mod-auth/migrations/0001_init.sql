-- auth schema (search_path is set to "auth" by kit-db).

CREATE TABLE users (
    id            uuid PRIMARY KEY,
    display_name  text,
    locale        text,
    status        text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'blocked', 'deleted')),
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now()
);

-- One user, many identities. `value` is normalized (E.164 phone, lower-case email, provider id).
CREATE TABLE identities (
    id           uuid PRIMARY KEY,
    user_id      uuid NOT NULL REFERENCES users(id),
    kind         text NOT NULL CHECK (kind IN ('phone', 'email', 'google', 'telegram')),
    value        text NOT NULL,
    verified_at  timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (kind, value)
);
CREATE INDEX identities_user ON identities (user_id);

CREATE TABLE otp_challenges (
    id           uuid PRIMARY KEY,
    kind         text NOT NULL,
    value        text NOT NULL,
    code_hash    bytea NOT NULL,
    attempts     int NOT NULL DEFAULT 0,
    expires_at   timestamptz NOT NULL,
    consumed_at  timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX otp_challenges_identifier ON otp_challenges (kind, value, created_at DESC);

CREATE TABLE roles (
    id         uuid PRIMARY KEY,
    name       text NOT NULL UNIQUE,
    -- Staff roles grant permissions only in sessions opened with password + TOTP.
    staff      boolean NOT NULL DEFAULT false,
    -- Every permission the API knows (owner/superuser).
    all_perms  boolean NOT NULL DEFAULT false,
    perms      text[] NOT NULL DEFAULT '{}',
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE user_roles (
    user_id  uuid NOT NULL REFERENCES users(id),
    role_id  uuid NOT NULL REFERENCES roles(id),
    PRIMARY KEY (user_id, role_id)
);

CREATE TABLE staff_credentials (
    user_id        uuid PRIMARY KEY REFERENCES users(id),
    email          text NOT NULL UNIQUE,
    password_hash  text NOT NULL,
    -- TOTP secret sealed with the server key (nonce || ciphertext).
    totp_sealed    bytea NOT NULL,
    totp_last_step bigint NOT NULL DEFAULT 0,
    failed_count   int NOT NULL DEFAULT 0,
    locked_until   timestamptz,
    updated_at     timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE staff_challenges (
    token_hash  bytea PRIMARY KEY,
    user_id     uuid NOT NULL REFERENCES users(id),
    attempts    int NOT NULL DEFAULT 0,
    expires_at  timestamptz NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE sessions (
    id            uuid PRIMARY KEY,
    token_hash    bytea NOT NULL UNIQUE,
    user_id       uuid NOT NULL REFERENCES users(id),
    kind          text NOT NULL CHECK (kind IN ('customer', 'staff')),
    user_agent    text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    last_seen_at  timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL,
    revoked_at    timestamptz
);
CREATE INDEX sessions_user ON sessions (user_id) WHERE revoked_at IS NULL;

-- Fixed-window counters for rate limits (key = purpose + subject).
CREATE TABLE rate_limits (
    key           text PRIMARY KEY,
    window_start  timestamptz NOT NULL,
    count         int NOT NULL
);

INSERT INTO roles (id, name, staff, all_perms) VALUES
    ('01938000-0000-7000-8000-000000000001', 'owner', true, true);
INSERT INTO roles (id, name, staff, perms) VALUES
    ('01938000-0000-7000-8000-000000000002', 'customer', false, '{}');
