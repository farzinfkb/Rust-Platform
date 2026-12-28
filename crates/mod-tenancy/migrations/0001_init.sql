-- Workspaces, who belongs to them and who is invited. User ids belong to the accounts of the app, so
-- they have no foreign key.
CREATE TABLE workspaces (
    id                   uuid PRIMARY KEY,
    name                 text        NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    status               text        NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'suspended')),
    -- Who made it. Stays when they hand it over, so that a hand-over gives no allowance back.
    created_by           uuid        NOT NULL,
    -- NULL while it has its first owner. A secret older than this was known to somebody else.
    ownership_changed_at timestamptz,
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX workspaces_created_by ON workspaces (created_by);

CREATE TABLE members (
    workspace_id   uuid        NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    user_id        uuid        NOT NULL,
    -- 'owner', 'custom' or a preset of the app.
    role           text        NOT NULL CHECK (role ~ '^[a-z][a-z0-9_]{0,31}$'),
    permissions    text[]      NOT NULL DEFAULT '{}' CHECK (role = 'custom' OR permissions = '{}'),
    last_active_at timestamptz,
    created_by     uuid,
    created_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, user_id)
);
CREATE UNIQUE INDEX members_one_owner ON members (workspace_id) WHERE role = 'owner';
CREATE INDEX members_user ON members (user_id);

CREATE TABLE invitations (
    id                  uuid PRIMARY KEY,
    workspace_id        uuid        NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    email               text        NOT NULL CHECK (length(email) BETWEEN 3 AND 254),
    role                text        NOT NULL CHECK (role ~ '^[a-z][a-z0-9_]{0,31}$'),
    permissions         text[]      NOT NULL DEFAULT '{}' CHECK (role = 'custom' OR permissions = '{}'),
    keep_previous_owner boolean     NOT NULL DEFAULT false,
    delivery            text        NOT NULL CHECK (delivery IN ('email', 'link')),
    -- SHA-256 of the token. The token itself is stored nowhere.
    token_hash          bytea       NOT NULL UNIQUE CHECK (octet_length(token_hash) = 32),
    -- Who answers for it: it works while they may give what it offers.
    invited_by          uuid        NOT NULL,
    expires_at          timestamptz NOT NULL,
    accepted_at         timestamptz,
    accepted_by         uuid,
    revoked_at          timestamptz,
    created_at          timestamptz NOT NULL DEFAULT now(),
    CHECK (role <> 'owner' OR delivery = 'email')
);
CREATE UNIQUE INDEX invitations_open ON invitations (workspace_id, email)
    WHERE accepted_at IS NULL AND revoked_at IS NULL;
-- Deleting a workspace looks for all of them, the ended ones too.
CREATE INDEX invitations_workspace ON invitations (workspace_id);
CREATE INDEX invitations_expires ON invitations (expires_at);
CREATE INDEX invitations_accepted_by ON invitations (accepted_by) WHERE accepted_by IS NOT NULL;
