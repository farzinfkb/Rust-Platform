-- "Last seen" in the staff and customer lists reads every session of a user, revoked ones included,
-- which the partial index `sessions_user` cannot serve.
CREATE INDEX sessions_user_last_seen ON sessions (user_id, last_seen_at DESC);
