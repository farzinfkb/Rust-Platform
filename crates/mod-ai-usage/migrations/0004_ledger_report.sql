-- kit:no-transaction
-- A report adds up two periods with their tokens, from the index alone. It takes the place of `ledger_scope`.
-- One statement per file, and after a failed build first run by hand:
--   DROP INDEX CONCURRENTLY IF EXISTS ai_usage.ledger_report;
CREATE INDEX CONCURRENTLY IF NOT EXISTS ledger_report ON ledger (scope_id, created_at)
    INCLUDE (task, counted_model, key_source, status, spent_micro_usd, input_tokens, output_tokens);
