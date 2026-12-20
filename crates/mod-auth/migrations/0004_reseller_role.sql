-- Role granted to approved resellers (by the reseller module, through `ports::users::RolePort`).
-- Not a staff role: it applies in ordinary customer sessions and only carries `reseller.access`
-- (the reseller catalog, cart import and dashboard). A role the owner already made under this
-- name is left as it is.
INSERT INTO roles (id, name, staff, perms) VALUES
    ('01938000-0000-7000-8000-000000000005', 'reseller', false, '{reseller.access}')
ON CONFLICT DO NOTHING;
