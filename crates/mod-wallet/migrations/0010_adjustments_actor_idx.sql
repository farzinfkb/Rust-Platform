-- kit:no-transaction
-- The audit log lists the actors and pages through one actor's adjustments.
-- One statement per file, and after a failed build first run by hand:
--   DROP INDEX CONCURRENTLY IF EXISTS wallet.transactions_adjustments_actor_idx;
CREATE INDEX CONCURRENTLY IF NOT EXISTS transactions_adjustments_actor_idx
    ON transactions (actor, created_at DESC, id DESC) WHERE kind = 'adjustment';
