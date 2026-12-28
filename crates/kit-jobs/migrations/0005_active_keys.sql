-- Keys that are free again as soon as their job has ended, and jobs that run once more. Idempotent, like the files before it.

ALTER TABLE kit_jobs.jobs
    -- Unique among the jobs that wait or run.
    ADD COLUMN IF NOT EXISTS active_key text,
    -- Set while the job runs, by an enqueue that joined it: when the attempt has ended, the job runs again from then on. The attempts before that count as `put_offs`.
    ADD COLUMN IF NOT EXISTS rerun_at timestamptz,
    -- The attempts of that run, the most that an enqueue that joined asks for. Set together with `rerun_at`.
    ADD COLUMN IF NOT EXISTS rerun_max_attempts integer;

ALTER TABLE kit_jobs.jobs_archive ADD COLUMN IF NOT EXISTS active_key text;

-- One that a failed `CREATE INDEX CONCURRENTLY` has left serves nobody.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_index
                WHERE indexrelid = to_regclass('kit_jobs.jobs_active_key_uq') AND NOT indisvalid) THEN
        DROP INDEX kit_jobs.jobs_active_key_uq;
    END IF;
END $$;
CREATE UNIQUE INDEX IF NOT EXISTS jobs_active_key_uq
    ON kit_jobs.jobs (active_key)
    WHERE active_key IS NOT NULL AND status IN ('queued', 'running', 'failed');
