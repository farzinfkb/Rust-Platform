-- kit:no-transaction
-- The viewer reads the calls of one method, newest first, however rare they are.
CREATE INDEX CONCURRENTLY IF NOT EXISTS http_log_method_idx ON http_log (method, at DESC, id DESC);
