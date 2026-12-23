-- Every job that ran leaves a dead entry at the front of the index the claim reads. By default these are
-- cleaned once a fifth of the table is dead, and finished jobs keep the table large: vacuum by count instead.
ALTER TABLE kit_jobs.jobs SET (
    autovacuum_vacuum_scale_factor = 0.01,
    autovacuum_vacuum_threshold = 1000
);

-- `jobs_due_idx` has replaced it.
DROP INDEX IF EXISTS kit_jobs.jobs_claim_idx;
