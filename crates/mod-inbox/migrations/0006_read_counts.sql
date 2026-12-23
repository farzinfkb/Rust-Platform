-- Reads of a broadcast, counted without a row that all its readers share: the counter in `broadcasts`
-- made everybody who read the same broadcast wait for the commit of the one before. Each connection now
-- counts in a slot of its own (two meet in one only when their process ids are 1024 apart), and the
-- staff list adds the slots, at most 1024 per broadcast, to what `broadcasts.read_count` held until now.
CREATE TABLE broadcast_read_counts (
    broadcast_id uuid NOT NULL REFERENCES broadcasts (id) ON DELETE CASCADE,
    slot         integer NOT NULL,
    reads        bigint NOT NULL,
    PRIMARY KEY (broadcast_id, slot)
);

-- Still a trigger, so that processes of the release before count too. A read counted by the old
-- function while this migration runs is in `broadcasts.read_count`, so none is lost or counted twice.
CREATE OR REPLACE FUNCTION count_broadcast_reads() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- In one order: two connections that do share a slot would otherwise deadlock over several broadcasts.
    INSERT INTO inbox.broadcast_read_counts AS c (broadcast_id, slot, reads)
    SELECT broadcast_id, pg_backend_pid() % 1024, count(*) FROM added
     GROUP BY broadcast_id ORDER BY broadcast_id
    ON CONFLICT (broadcast_id, slot) DO UPDATE SET reads = c.reads + EXCLUDED.reads;
    RETURN NULL;
END $$;
