-- kit:no-transaction
-- The viewer reads the calls with one status or status class, newest first, however rare they are.
CREATE INDEX CONCURRENTLY IF NOT EXISTS http_log_status_idx ON http_log (status, at DESC, id DESC);
