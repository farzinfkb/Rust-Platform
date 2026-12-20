-- Baseline for new databases: the schema of migrations 0001..0014 (pg_dump of a fresh history,
-- schema-qualifiers removed: the runner sets search_path to the module schema).
-- Seeds only the module's own roles: `owner` (all permissions) and `customer` (given to every
-- new account). Apps add their default roles with `mod_auth::apply_default_roles`.
-- Never edited: a schema change is a new numbered migration (checksums lock this file once
-- released), and the equivalence test in tests/baseline.rs keeps it in step with the history.


CREATE TABLE admin_audit (
    id uuid NOT NULL,
    actor_id uuid NOT NULL,
    action text NOT NULL,
    target_kind text NOT NULL,
    target_id uuid NOT NULL,
    detail jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT admin_audit_target_kind_check CHECK ((target_kind = ANY (ARRAY['user'::text, 'staff'::text, 'role'::text])))
);

CREATE TABLE api_tokens (
    id uuid NOT NULL,
    user_id uuid NOT NULL,
    name text NOT NULL,
    token_hash bytea NOT NULL,
    prefix text NOT NULL,
    scopes text[] NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    CONSTRAINT api_tokens_check CHECK (((expires_at > created_at) AND (expires_at <= (created_at + '365 days'::interval)))),
    CONSTRAINT api_tokens_name_check CHECK (((char_length(name) >= 1) AND (char_length(name) <= 80))),
    CONSTRAINT api_tokens_prefix_check CHECK ((char_length(prefix) = 8)),
    CONSTRAINT api_tokens_scopes_check CHECK ((cardinality(scopes) > 0))
);

CREATE TABLE contact_notices (
    id uuid NOT NULL,
    user_id uuid NOT NULL,
    kind text NOT NULL,
    email text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    done_at timestamp with time zone,
    CONSTRAINT contact_notices_kind_check CHECK ((kind = ANY (ARRAY['phone'::text, 'email'::text])))
);

CREATE TABLE deletion_requests (
    id uuid NOT NULL,
    user_id uuid NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    requested_at timestamp with time zone DEFAULT now() NOT NULL,
    decided_by uuid,
    decided_at timestamp with time zone,
    reason text,
    cancelled_at timestamp with time zone,
    CONSTRAINT deletion_requests_check CHECK (((status = ANY (ARRAY['approved'::text, 'rejected'::text])) = ((decided_at IS NOT NULL) AND (decided_by IS NOT NULL) AND (reason IS NOT NULL)))),
    CONSTRAINT deletion_requests_check1 CHECK (((status = 'cancelled'::text) = (cancelled_at IS NOT NULL))),
    CONSTRAINT deletion_requests_reason_check CHECK (((reason IS NULL) OR ((char_length(reason) >= 3) AND (char_length(reason) <= 500)))),
    CONSTRAINT deletion_requests_status_check CHECK ((status = ANY (ARRAY['pending'::text, 'approved'::text, 'rejected'::text, 'cancelled'::text])))
);

CREATE TABLE google_logins (
    id uuid NOT NULL,
    state_hash bytea NOT NULL,
    browser_hash bytea NOT NULL,
    nonce_hash bytea NOT NULL,
    verifier_sealed bytea NOT NULL,
    purpose text NOT NULL,
    user_id uuid,
    next_path text,
    expires_at timestamp with time zone NOT NULL,
    consumed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT google_logins_purpose_check CHECK ((purpose = ANY (ARRAY['login'::text, 'link'::text])))
);

CREATE TABLE identities (
    id uuid NOT NULL,
    user_id uuid NOT NULL,
    kind text NOT NULL,
    value text NOT NULL,
    verified_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT identities_kind_check CHECK ((kind = ANY (ARRAY['phone'::text, 'email'::text, 'google'::text, 'telegram'::text])))
);

CREATE TABLE otp_challenges (
    id uuid NOT NULL,
    kind text NOT NULL,
    value text NOT NULL,
    code_hash bytea NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    consumed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    purpose text DEFAULT 'login'::text NOT NULL,
    CONSTRAINT otp_challenges_purpose_check CHECK ((purpose = ANY (ARRAY['login'::text, 'contact_change'::text, 'account_deletion'::text])))
);

CREATE TABLE rate_limits (
    key text NOT NULL,
    window_start timestamp with time zone NOT NULL,
    count integer NOT NULL
);

CREATE TABLE roles (
    id uuid NOT NULL,
    name text NOT NULL,
    staff boolean DEFAULT false NOT NULL,
    all_perms boolean DEFAULT false NOT NULL,
    perms text[] DEFAULT '{}'::text[] NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    description text,
    built_in boolean DEFAULT false NOT NULL
);

CREATE TABLE sessions (
    id uuid NOT NULL,
    token_hash bytea NOT NULL,
    user_id uuid NOT NULL,
    kind text NOT NULL,
    user_agent text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_seen_at timestamp with time zone DEFAULT now() NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    ip_prefix text,
    CONSTRAINT sessions_kind_check CHECK ((kind = ANY (ARRAY['customer'::text, 'staff'::text])))
);

CREATE TABLE staff_challenges (
    token_hash bytea NOT NULL,
    user_id uuid NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE staff_credentials (
    user_id uuid NOT NULL,
    email text NOT NULL,
    password_hash text NOT NULL,
    totp_sealed bytea NOT NULL,
    totp_last_step bigint DEFAULT 0 NOT NULL,
    failed_count integer DEFAULT 0 NOT NULL,
    locked_until timestamp with time zone,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE telegram_logins (
    id uuid NOT NULL,
    token_hash bytea NOT NULL,
    browser_hash bytea NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    telegram_id bigint,
    display_name text,
    expires_at timestamp with time zone NOT NULL,
    confirmed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT telegram_logins_status_check CHECK ((status = ANY (ARRAY['pending'::text, 'confirmed'::text, 'consumed'::text])))
);

CREATE TABLE user_roles (
    user_id uuid NOT NULL,
    role_id uuid NOT NULL
);

CREATE TABLE users (
    id uuid NOT NULL,
    display_name text,
    locale text,
    status text DEFAULT 'active'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    deleted_at timestamp with time zone,
    avatar_media_id uuid,
    CONSTRAINT users_status_check CHECK ((status = ANY (ARRAY['active'::text, 'blocked'::text, 'deleted'::text])))
);

CREATE TABLE webauthn_challenges (
    token_hash bytea NOT NULL,
    user_id uuid NOT NULL,
    purpose text NOT NULL,
    session_id uuid,
    staff_challenge_hash bytea,
    state jsonb NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT webauthn_challenges_check CHECK ((((purpose = 'register'::text) AND (session_id IS NOT NULL) AND (staff_challenge_hash IS NULL)) OR ((purpose = 'login'::text) AND (session_id IS NULL) AND (staff_challenge_hash IS NOT NULL)))),
    CONSTRAINT webauthn_challenges_purpose_check CHECK ((purpose = ANY (ARRAY['register'::text, 'login'::text])))
);

CREATE TABLE webauthn_credentials (
    id uuid NOT NULL,
    user_id uuid NOT NULL,
    credential_id bytea NOT NULL,
    nickname text NOT NULL,
    passkey jsonb NOT NULL,
    sign_count bigint DEFAULT 0 NOT NULL,
    backup_eligible boolean NOT NULL,
    backup_state boolean NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone,
    CONSTRAINT webauthn_credentials_nickname_check CHECK (((char_length(nickname) >= 1) AND (char_length(nickname) <= 80)))
);

ALTER TABLE ONLY admin_audit
    ADD CONSTRAINT admin_audit_pkey PRIMARY KEY (id);

ALTER TABLE ONLY api_tokens
    ADD CONSTRAINT api_tokens_pkey PRIMARY KEY (id);

ALTER TABLE ONLY api_tokens
    ADD CONSTRAINT api_tokens_token_hash_key UNIQUE (token_hash);

ALTER TABLE ONLY contact_notices
    ADD CONSTRAINT contact_notices_pkey PRIMARY KEY (id);

ALTER TABLE ONLY deletion_requests
    ADD CONSTRAINT deletion_requests_pkey PRIMARY KEY (id);

ALTER TABLE ONLY google_logins
    ADD CONSTRAINT google_logins_pkey PRIMARY KEY (id);

ALTER TABLE ONLY google_logins
    ADD CONSTRAINT google_logins_state_hash_key UNIQUE (state_hash);

ALTER TABLE ONLY identities
    ADD CONSTRAINT identities_kind_value_key UNIQUE (kind, value);

ALTER TABLE ONLY identities
    ADD CONSTRAINT identities_pkey PRIMARY KEY (id);

ALTER TABLE ONLY otp_challenges
    ADD CONSTRAINT otp_challenges_pkey PRIMARY KEY (id);

ALTER TABLE ONLY rate_limits
    ADD CONSTRAINT rate_limits_pkey PRIMARY KEY (key);

ALTER TABLE ONLY roles
    ADD CONSTRAINT roles_name_key UNIQUE (name);

ALTER TABLE ONLY roles
    ADD CONSTRAINT roles_pkey PRIMARY KEY (id);

ALTER TABLE ONLY sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (id);

ALTER TABLE ONLY sessions
    ADD CONSTRAINT sessions_token_hash_key UNIQUE (token_hash);

ALTER TABLE ONLY staff_challenges
    ADD CONSTRAINT staff_challenges_pkey PRIMARY KEY (token_hash);

ALTER TABLE ONLY staff_credentials
    ADD CONSTRAINT staff_credentials_email_key UNIQUE (email);

ALTER TABLE ONLY staff_credentials
    ADD CONSTRAINT staff_credentials_pkey PRIMARY KEY (user_id);

ALTER TABLE ONLY telegram_logins
    ADD CONSTRAINT telegram_logins_pkey PRIMARY KEY (id);

ALTER TABLE ONLY telegram_logins
    ADD CONSTRAINT telegram_logins_token_hash_key UNIQUE (token_hash);

ALTER TABLE ONLY user_roles
    ADD CONSTRAINT user_roles_pkey PRIMARY KEY (user_id, role_id);

ALTER TABLE ONLY users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

ALTER TABLE ONLY webauthn_challenges
    ADD CONSTRAINT webauthn_challenges_pkey PRIMARY KEY (token_hash);

ALTER TABLE ONLY webauthn_credentials
    ADD CONSTRAINT webauthn_credentials_credential_id_key UNIQUE (credential_id);

ALTER TABLE ONLY webauthn_credentials
    ADD CONSTRAINT webauthn_credentials_pkey PRIMARY KEY (id);

CREATE INDEX admin_audit_recent ON admin_audit USING btree (created_at DESC, id DESC);

CREATE INDEX admin_audit_target ON admin_audit USING btree (target_id);

CREATE INDEX api_tokens_user ON api_tokens USING btree (user_id, created_at DESC);

CREATE INDEX contact_notices_user_idx ON contact_notices USING btree (user_id, created_at DESC);

CREATE UNIQUE INDEX deletion_requests_one_pending ON deletion_requests USING btree (user_id) WHERE (status = 'pending'::text);

CREATE INDEX deletion_requests_queue ON deletion_requests USING btree (status, requested_at, id);

CREATE INDEX deletion_requests_user ON deletion_requests USING btree (user_id, requested_at DESC);

CREATE INDEX google_logins_expiry ON google_logins USING btree (expires_at);

CREATE INDEX identities_user ON identities USING btree (user_id);

CREATE INDEX otp_challenges_identifier ON otp_challenges USING btree (kind, value, created_at DESC);

CREATE INDEX sessions_user ON sessions USING btree (user_id) WHERE (revoked_at IS NULL);

CREATE INDEX telegram_logins_expiry ON telegram_logins USING btree (expires_at);

CREATE INDEX webauthn_challenges_user ON webauthn_challenges USING btree (user_id, purpose);

CREATE INDEX webauthn_credentials_user ON webauthn_credentials USING btree (user_id);

ALTER TABLE ONLY api_tokens
    ADD CONSTRAINT api_tokens_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY contact_notices
    ADD CONSTRAINT contact_notices_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY deletion_requests
    ADD CONSTRAINT deletion_requests_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY google_logins
    ADD CONSTRAINT google_logins_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY identities
    ADD CONSTRAINT identities_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY sessions
    ADD CONSTRAINT sessions_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY staff_challenges
    ADD CONSTRAINT staff_challenges_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY staff_credentials
    ADD CONSTRAINT staff_credentials_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY user_roles
    ADD CONSTRAINT user_roles_role_id_fkey FOREIGN KEY (role_id) REFERENCES roles(id);

ALTER TABLE ONLY user_roles
    ADD CONSTRAINT user_roles_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY webauthn_challenges
    ADD CONSTRAINT webauthn_challenges_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE ONLY webauthn_credentials
    ADD CONSTRAINT webauthn_credentials_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id);


INSERT INTO roles (id, name, staff, all_perms, perms, built_in) VALUES
    ('01938000-0000-7000-8000-000000000001', 'owner', true, true, '{}', true),
    ('01938000-0000-7000-8000-000000000002', 'customer', false, false, '{}', true);
