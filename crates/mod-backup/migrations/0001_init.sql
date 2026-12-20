-- One row per backup run. No dump content, no token, no chat id: only what the staff list shows.
CREATE TABLE runs (
    id          uuid PRIMARY KEY,
    started_at  timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    status      text NOT NULL CHECK (status IN ('running', 'ok', 'failed')),
    size_bytes  bigint,
    parts       int,
    sha256      text,
    error_code  text
);
CREATE INDEX runs_started_idx ON runs (started_at DESC, id DESC);
