-- The audit trail reads these newest first, for everyone or for one staff member.
CREATE INDEX broadcast_audit_at_idx ON broadcast_audit (created_at DESC, id DESC);
CREATE INDEX broadcast_audit_actor_idx ON broadcast_audit (actor_id, created_at DESC, id DESC);
CREATE INDEX targeted_sends_actor_idx ON targeted_sends (actor_id, created_at DESC, id DESC);

-- Append-only, like the other audit trails: no statement may rewrite or empty it.
CREATE FUNCTION broadcast_audit_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'inbox.broadcast_audit is append-only';
END $$;
CREATE TRIGGER broadcast_audit_append_only BEFORE UPDATE OR DELETE ON broadcast_audit
    FOR EACH ROW EXECUTE FUNCTION broadcast_audit_append_only();
CREATE TRIGGER broadcast_audit_no_truncate BEFORE TRUNCATE ON broadcast_audit
    FOR EACH STATEMENT EXECUTE FUNCTION broadcast_audit_append_only();

-- Users who read the broadcast, kept with every new broadcast_reads row: the staff list must not
-- count the reads of each broadcast it shows. A trigger, so that processes of the release before
-- count too; it is created before the existing reads are counted and keeps new ones out until the
-- commit, so none is missed.
ALTER TABLE broadcasts ADD COLUMN read_count bigint NOT NULL DEFAULT 0;
CREATE FUNCTION count_broadcast_reads() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Locked in one order first: two users reading everything at once would deadlock otherwise.
    PERFORM 1 FROM inbox.broadcasts WHERE id IN (SELECT broadcast_id FROM added)
      ORDER BY id FOR NO KEY UPDATE;
    UPDATE inbox.broadcasts b SET read_count = b.read_count + a.n
      FROM (SELECT broadcast_id, count(*) AS n FROM added GROUP BY broadcast_id) a
     WHERE b.id = a.broadcast_id;
    RETURN NULL;
END $$;
CREATE TRIGGER count_broadcast_reads AFTER INSERT ON broadcast_reads
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION count_broadcast_reads();
UPDATE broadcasts b SET read_count = r.n
  FROM (SELECT broadcast_id, count(*) AS n FROM broadcast_reads GROUP BY broadcast_id) r
 WHERE r.broadcast_id = b.id;

-- The next end of a visible broadcast, for waking the open streams (broadcasts_visible_idx has
-- the starts).
CREATE INDEX broadcasts_ends_idx ON broadcasts (ends_at) WHERE active AND ends_at IS NOT NULL;

-- The staff list in its order.
CREATE INDEX broadcasts_list_idx ON broadcasts (starts_at DESC, id DESC);

-- Erased accounts, so that an event handled after the erasure stores nothing for them. Ids only.
CREATE TABLE erased_users (
    user_id   uuid PRIMARY KEY,
    erased_at timestamptz NOT NULL DEFAULT now()
);

-- A user's list in its order. The included columns let the total be counted from the index alone.
CREATE INDEX notifications_user_list_idx ON notifications (user_id, created_at DESC, id DESC)
    INCLUDE (kind, read_at);
CREATE INDEX notifications_user_unread_idx ON notifications (user_id, created_at DESC, id DESC)
    INCLUDE (kind) WHERE read_at IS NULL;
DROP INDEX notifications_user_created_idx;
DROP INDEX notifications_unread_idx;
