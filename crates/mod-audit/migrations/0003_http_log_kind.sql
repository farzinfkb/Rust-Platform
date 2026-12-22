-- kit:no-transaction
-- The viewer reads the calls of one kind of caller, newest first, however rare they are.
CREATE INDEX CONCURRENTLY IF NOT EXISTS http_log_kind_idx ON http_log (principal_kind, at DESC, id DESC);
