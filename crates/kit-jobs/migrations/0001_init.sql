-- kit-jobs: durable jobs / transactional outbox.
-- Idempotent so it can be applied by a registry that registers it as schema `kit_jobs`.

CREATE SCHEMA IF NOT EXISTS kit_jobs;

CREATE TABLE IF NOT EXISTS kit_jobs.jobs (
    id            uuid PRIMARY KEY,
    queue         text        NOT NULL DEFAULT 'default',
    kind          text        NOT NULL,
    payload       jsonb       NOT NULL DEFAULT '{}'::jsonb,
    run_at        timestamptz NOT NULL DEFAULT now(),
    attempts      integer     NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    max_attempts  integer     NOT NULL DEFAULT 5 CHECK (max_attempts >= 1),
    last_error    text,
    -- queued: waiting; running: leased; done: finished; failed: last attempt failed, will retry
    -- at run_at; dead: attempts exhausted (or fatal error), needs a human.
    status        text        NOT NULL DEFAULT 'queued'
                  CHECK (status IN ('queued', 'running', 'done', 'failed', 'dead')),
    locked_until  timestamptz,
    dedupe_key    text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS jobs_dedupe_key_uq
    ON kit_jobs.jobs (dedupe_key) WHERE dedupe_key IS NOT NULL;

CREATE INDEX IF NOT EXISTS jobs_claim_idx
    ON kit_jobs.jobs (queue, run_at) WHERE status IN ('queued', 'failed');

CREATE INDEX IF NOT EXISTS jobs_lease_idx
    ON kit_jobs.jobs (locked_until) WHERE status = 'running';

CREATE INDEX IF NOT EXISTS jobs_done_idx
    ON kit_jobs.jobs (updated_at) WHERE status = 'done';

-- Finished jobs are moved here by `archive_done`; data is kept forever.
CREATE TABLE IF NOT EXISTS kit_jobs.jobs_archive (
    id            uuid PRIMARY KEY,
    queue         text        NOT NULL,
    kind          text        NOT NULL,
    payload       jsonb       NOT NULL,
    run_at        timestamptz NOT NULL,
    attempts      integer     NOT NULL,
    max_attempts  integer     NOT NULL,
    last_error    text,
    status        text        NOT NULL,
    locked_until  timestamptz,
    dedupe_key    text,
    created_at    timestamptz NOT NULL,
    updated_at    timestamptz NOT NULL,
    archived_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS jobs_archive_kind_idx ON kit_jobs.jobs_archive (kind, created_at);
