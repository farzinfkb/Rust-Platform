-- What a job needs to go before others, to be put off, and to remember how far it got.
ALTER TABLE kit_jobs.jobs
    -- Lower runs first among the jobs that are due.
    ADD COLUMN IF NOT EXISTS priority      smallint NOT NULL DEFAULT 100,
    -- What the handler saved for its next attempt.
    ADD COLUMN IF NOT EXISTS state         jsonb,
    -- Set by the running attempt: when it ends well, the job waits until then instead of being done.
    -- '-infinity': it was handed over and cannot be put off.
    ADD COLUMN IF NOT EXISTS put_off_until timestamptz,
    -- Attempts that ended this way; they count neither towards the limit nor for the backoff.
    ADD COLUMN IF NOT EXISTS put_offs      integer NOT NULL DEFAULT 0;

ALTER TABLE kit_jobs.jobs_archive
    ADD COLUMN IF NOT EXISTS priority smallint,
    ADD COLUMN IF NOT EXISTS state    jsonb,
    ADD COLUMN IF NOT EXISTS put_offs integer;

-- The claim reads the priorities one after the other, and in each the jobs that are due, oldest first.
-- One that a failed `CREATE INDEX CONCURRENTLY` has left serves nobody.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_index
                WHERE indexrelid = to_regclass('kit_jobs.jobs_next_idx') AND NOT indisvalid) THEN
        DROP INDEX kit_jobs.jobs_next_idx;
    END IF;
END $$;
CREATE INDEX IF NOT EXISTS jobs_next_idx
    ON kit_jobs.jobs (priority, run_at, id, queue, kind) WHERE status IN ('queued', 'failed');

-- `jobs_next_idx` has replaced it. With both, every change of a job costs one more entry, and the planner may take the
-- wrong one for a claim.
DROP INDEX IF EXISTS kit_jobs.jobs_due_idx;
