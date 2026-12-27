-- Indexes for the two scans that had none (QA audit W5).
-- health::large_entries filters on entries.created_at and orders by (created_at, id).
CREATE INDEX IF NOT EXISTS entries_created_at ON entries (created_at, id);
-- integrity::balance_chain_broken looks for a predecessor entry of the same account with a given
-- balance_after: without this it scans every entry of the account per entry (quadratic).
CREATE INDEX IF NOT EXISTS entries_account_balance ON entries (account_id, balance_after);
