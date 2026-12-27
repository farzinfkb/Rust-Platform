-- Admin reports (decisions: "Admin reports"): ledger movements by time.
CREATE INDEX transactions_created ON transactions (created_at);
