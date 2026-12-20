-- Owner decision 2026-12-14 (decisions §45): the default `support` role may view customers
-- (`users.view`), not manage them. Only the seeded role is touched, and only if it still exists
-- and lacks the permission, so an owner who edited or deleted it keeps their change.
UPDATE roles
   SET perms = array_append(perms, 'users.view')
 WHERE id = '01938000-0000-7000-8000-000000000003'
   AND NOT ('users.view' = ANY (perms));
