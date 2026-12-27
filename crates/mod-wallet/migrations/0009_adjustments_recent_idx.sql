-- kit:no-transaction
-- The audit log lists staff adjustments newest first (ports::audit::SqlSource): without this it
-- walks every movement of every customer.
-- One statement per file, and after a failed build first run by hand:
--   DROP INDEX CONCURRENTLY IF EXISTS wallet.transactions_adjustments_recent_idx;
CREATE INDEX CONCURRENTLY IF NOT EXISTS transactions_adjustments_recent_idx
    ON transactions (created_at DESC, id DESC) WHERE kind = 'adjustment';
