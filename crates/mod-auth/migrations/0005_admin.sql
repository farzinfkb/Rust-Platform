-- Admin API (decisions §37): role descriptions, built-in flag, and an audit trail of admin changes.

ALTER TABLE roles
    ADD COLUMN description text,
    -- Seeded by migrations 1..4. Built-in roles cannot be renamed or deleted; their permissions can
    -- change only by a caller who holds every permission (and never for `owner` or non-staff roles).
    ADD COLUMN built_in boolean NOT NULL DEFAULT false;

UPDATE roles SET built_in = true WHERE id IN (
    '01938000-0000-7000-8000-000000000001', -- owner
    '01938000-0000-7000-8000-000000000002', -- customer
    '01938000-0000-7000-8000-000000000003', -- support
    '01938000-0000-7000-8000-000000000004', -- hr_manager
    '01938000-0000-7000-8000-000000000005'  -- reseller
);

-- Who changed what. `detail` holds names only (role names, permission names, status words),
-- never e-mail addresses, phone numbers or other personal data; the subject is an id.
CREATE TABLE admin_audit (
    id           uuid PRIMARY KEY,
    actor_id     uuid NOT NULL,
    action       text NOT NULL,
    target_kind  text NOT NULL CHECK (target_kind IN ('user', 'staff', 'role')),
    target_id    uuid NOT NULL,
    detail       jsonb NOT NULL DEFAULT '{}',
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX admin_audit_recent ON admin_audit (created_at DESC, id DESC);
CREATE INDEX admin_audit_target ON admin_audit (target_id);
