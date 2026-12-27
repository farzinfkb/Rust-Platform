-- Result of the last ledger integrity run (decisions: platform ops). One row, overwritten by
-- each run; the check itself only reads the ledger and never changes it.
CREATE TABLE integrity_runs (
    id      smallint PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    ran_at  timestamptz NOT NULL,
    ok      boolean NOT NULL,
    report  jsonb NOT NULL
);
