-- The row trigger of 0004 does not fire on TRUNCATE (as for the ledger tables, 0006).
CREATE TRIGGER credit_changes_no_truncate BEFORE TRUNCATE ON credit_changes
    FOR EACH STATEMENT EXECUTE FUNCTION forbid_change();
