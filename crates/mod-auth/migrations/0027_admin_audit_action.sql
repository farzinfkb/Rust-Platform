-- kit:no-transaction
-- The audit log filters by action.
CREATE INDEX CONCURRENTLY IF NOT EXISTS admin_audit_action ON admin_audit (action, created_at DESC, id DESC);
