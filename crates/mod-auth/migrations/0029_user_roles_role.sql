-- kit:no-transaction
-- The members of a role: every customer has a row here, and the primary key starts with the user.
CREATE INDEX CONCURRENTLY IF NOT EXISTS user_roles_role ON user_roles (role_id, user_id);
