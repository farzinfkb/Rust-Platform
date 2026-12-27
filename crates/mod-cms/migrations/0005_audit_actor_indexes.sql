-- The audit log lists the actors and pages through one actor's entries
-- (ports::audit::SqlSource).
CREATE INDEX IF NOT EXISTS admin_audit_actor_id_recent_idx ON admin_audit (actor_id, created_at DESC, id DESC);
