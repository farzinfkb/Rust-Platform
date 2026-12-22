-- Dead jobs stay in the table until someone looks at them: counting them must not read it all.
CREATE INDEX IF NOT EXISTS jobs_dead_idx ON kit_jobs.jobs (kind) WHERE status = 'dead';

-- Claiming takes the oldest due jobs: in this order it stops after a few entries instead of sorting
-- the whole backlog. `queue` and `kind` are here so that jobs of other workers are passed over in the
-- index, without reading their rows.
CREATE INDEX IF NOT EXISTS jobs_due_idx
    ON kit_jobs.jobs (run_at, id, queue, kind) WHERE status IN ('queued', 'failed');
