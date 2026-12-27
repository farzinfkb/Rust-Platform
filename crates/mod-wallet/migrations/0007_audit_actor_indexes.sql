-- The audit log lists the actors and pages through one actor's entries
-- (ports::audit::SqlSource).
CREATE INDEX IF NOT EXISTS credit_changes_actor_recent_idx ON credit_changes (actor, created_at DESC, id DESC);
