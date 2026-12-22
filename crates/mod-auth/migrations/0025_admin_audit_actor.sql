-- kit:no-transaction
-- The audit log lists who acted by stepping from one actor to the next, and filters by actor.
CREATE INDEX CONCURRENTLY IF NOT EXISTS admin_audit_actor ON admin_audit (actor_id, created_at DESC, id DESC);
